//! A single GSB request and its replies own both halves of a QUIC stream.
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ::iroh::endpoint::{Connection, RecvStream, SendStream};
use anyhow::{bail, ensure, Context, Result};
use futures::{stream::FuturesOrdered, StreamExt};
use prost::Message;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;
use ya_core_model::{net::local::IrohSession, NodeId};
use ya_sb_proto::{codec::GsbMessage, CallReplyCode, CallReplyType, CallRequest};
use ya_service_bus::{untyped as bus, ResponseChunk};

use super::super::{
    codec,
    service::{BusSender, State},
    transport::RouteBook,
};
use super::{auth::Authenticated, pool::Pair};

pub(crate) const MAX_FRAME: usize = 4 * 1024 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(10);
const IDLE_TIMEOUT: Duration = Duration::from_secs(300);

const CONNECTION_BYTES: usize = 8 * 1024 * 1024;
pub(super) const BUFFER_BYTES: usize = 64 * 1024 * 1024;
type Reservation = (OwnedSemaphorePermit, OwnedSemaphorePermit);

#[derive(Clone)]
pub(super) struct Buffers {
    rx: Arc<Semaphore>,
    tx: Arc<Semaphore>,
}

impl Buffers {
    pub fn new(bytes: usize) -> Self {
        Self {
            rx: Arc::new(Semaphore::new(bytes)),
            tx: Arc::new(Semaphore::new(bytes)),
        }
    }
}

// A saturated connection must wait for its own quota before competing for
// shared capacity. Cancellation releases both reservations.
async fn reserve(
    local: &Arc<Semaphore>,
    global: &Arc<Semaphore>,
    bytes: usize,
) -> Result<Reservation> {
    ensure!(bytes <= MAX_FRAME, "oversized frame");
    let local = local.clone().acquire_many_owned(bytes as u32).await?;
    let global = global.clone().acquire_many_owned(bytes as u32).await?;
    Ok((local, global))
}

pub(super) struct Session {
    global: Buffers,
    local: Buffers,
    pub conn: Connection,
    pub auth: Authenticated,
    pub initiated: bool,
    pub created: Instant,
    pub idle_since: Cell<Instant>,
    pub draining: Cell<bool>,
    streams: Cell<usize>,
    retire: Notify,
    idle: Notify,
    next_stream: Cell<u64>,
    remote_end: Cell<Option<u64>>,
    drain_started: Cell<Option<Instant>>,
    drained: Cell<bool>,
    pub sent: Cell<u64>,
    pub received: Cell<u64>,
}

impl Session {
    pub fn new(
        conn: Connection,
        auth: Authenticated,
        initiated: bool,
        global: Buffers,
    ) -> Rc<Self> {
        Rc::new(Self {
            global,
            local: Buffers::new(CONNECTION_BYTES),
            conn,
            auth,
            initiated,
            created: Instant::now(),
            idle_since: Cell::new(Instant::now()),
            draining: Cell::new(false),
            streams: Cell::new(0),
            retire: Notify::new(),
            idle: Notify::new(),
            next_stream: Cell::new(u64::from(initiated)),
            remote_end: Cell::new(None),
            drain_started: Cell::new(None),
            drained: Cell::new(false),
            sent: Cell::new(0),
            received: Cell::new(0),
        })
    }

    pub fn active(&self) -> usize {
        self.streams.get()
    }

    pub fn drain(&self) {
        if !self.draining.replace(true) {
            self.drain_started.set(Some(Instant::now()));
            self.retire.notify_one();
        }
    }

    pub fn can_close(&self, now: Instant) -> bool {
        self.active() == 0
            && (self.drained.get()
                || self.conn.close_reason().is_some()
                || self.drain_started.get().is_some_and(|start| {
                    now.saturating_duration_since(start.max(self.idle_since.get()))
                        >= 2 * READ_TIMEOUT
                }))
    }

    // One unidirectional control stream in each direction. The cutoff is the
    // first unused bidirectional stream index, including any reserved RPCs.
    // FIN acknowledges delivery of the last replies to our own calls.
    async fn goaway(&self) -> Result<()> {
        let receive = async {
            let mut rx = self.conn.accept_uni().await?;
            let mut header = [0; 9];
            timeout(READ_TIMEOUT, rx.read_exact(&mut header)).await??;
            ensure!(header[0] == 1, "expected GOAWAY");
            let mut end = [0; 8];
            end.copy_from_slice(&header[1..]);
            self.remote_end.set(Some(u64::from_be_bytes(end)));
            self.drain();
            Ok::<_, anyhow::Error>(rx)
        };
        let send = async {
            self.retire.notified().await;
            let mut tx = self.conn.open_uni().await?;
            let mut header = [1; 9];
            header[1..].copy_from_slice(&self.next_stream.get().to_be_bytes());
            tx.write_all(&header).await?;
            Ok::<_, anyhow::Error>(tx)
        };
        tokio::pin!(receive, send);
        let (mut tx, mut rx) = tokio::select! {
            tx = &mut send => (tx?, timeout(READ_TIMEOUT, receive).await??),
            rx = &mut receive => {
                let rx = rx?;
                (timeout(READ_TIMEOUT, send).await??, rx)
            }
        };
        while self.active() != 0 {
            self.idle.notified().await;
        }
        tx.finish()?;
        ensure!(rx.read(&mut [0]).await?.is_none(), "trailing GOAWAY data");
        // Closing QUIC before the last FIN is acknowledged can strand the peer.
        ensure!(tx.stopped().await?.is_none(), "GOAWAY stopped");
        while self.active() != 0 {
            self.idle.notified().await;
        }
        self.drained.set(true);
        Ok(())
    }

    fn accepts(&self, rx: &RecvStream) -> bool {
        self.auth.valid()
            && self
                .remote_end
                .get()
                .is_none_or(|end| rx.id().index() < end)
    }

    pub fn path(&self) -> &'static str {
        for p in self.conn.paths().iter().filter(|p| p.is_selected()) {
            if p.is_relay() {
                return "relay";
            }
            if p.is_ip() {
                return "direct";
            }
        }
        "unknown"
    }

    pub fn snapshot(&self) -> IrohSession {
        IrohSession {
            local_id: self.auth.local.stamp.default,
            node_id: self.auth.remote.stamp.default,
            default_id: self.auth.remote.stamp.default,
            local_ids: self.auth.local.ids.clone(),
            remote_ids: self
                .auth
                .remote
                .ids
                .iter()
                .copied()
                .filter(|id| self.auth.allows(self.auth.local.stamp.default, *id))
                .collect(),
            endpoint_id: self.conn.remote_id().to_string(),
            direction: if self.initiated {
                "outbound"
            } else {
                "inbound"
            }
            .into(),
            draining: self.draining.get(),
            path: self.path().into(),
            age_ms: self.created.elapsed().as_millis() as u64,
            active_streams: self.active(),
            sent_bytes: self.sent.get(),
            received_bytes: self.received.get(),
            rtt_ms: self
                .conn
                .paths()
                .iter()
                .find(|p| p.is_selected())
                .map(|p| p.rtt().as_secs_f64() * 1000.0),
        }
    }

    pub async fn open(self: &Rc<Self>, pair: Pair, bytes: usize) -> Result<RpcStream> {
        ensure!(
            !self.draining.get() && self.auth.allows(pair.0, pair.1),
            "session retiring"
        );
        let permit = reserve(&self.local.tx, &self.global.tx, bytes).await?;
        let (tx, rx) = self.conn.open_bi().await?;
        ensure!(
            !self.draining.get() && self.auth.allows(pair.0, pair.1),
            "session retiring"
        );
        self.next_stream
            .set(self.next_stream.get().max(tx.id().index() + 1));
        Ok(RpcStream::new(
            self.clone(),
            tx,
            rx,
            Some(permit),
            Some(pair),
        ))
    }
}

pub(crate) struct RpcStream {
    session: Rc<Session>,
    tx: SendStream,
    rx: RecvStream,
    permit: Option<Reservation>,
    finished: bool,
    outgoing: Option<Pair>,
}

impl Drop for RpcStream {
    fn drop(&mut self) {
        self.session.streams.set(self.session.active() - 1);
        if self.session.active() == 0 {
            self.session.idle_since.set(Instant::now());
            self.session.idle.notify_one();
        }
        if !self.finished {
            let _ = self.tx.reset(1u32.into());
            let _ = self.rx.stop(1u32.into());
        }
    }
}

fn frame_length(header: [u8; 4]) -> Result<usize> {
    let len = u32::from_be_bytes(header) as usize;
    ensure!((1..=MAX_FRAME - 4).contains(&len), "invalid GSB frame size");
    Ok(len)
}

// Check the protobuf envelope size before allocating a second copy of the
// payload. The RPC has already run, so a large reply must terminate explicitly.
fn bounded_reply(reply: GsbMessage) -> Result<(GsbMessage, usize, bool)> {
    let mut packet = ya_sb_proto::Packet {
        packet: Some(reply),
    };
    let oversized = packet.encoded_len() > MAX_FRAME - 4;
    let Some(GsbMessage::CallReply(response)) = packet.packet.as_mut() else {
        bail!("expected a GSB reply")
    };
    if oversized {
        response.data = b"Iroh reply exceeds the 4 MiB frame limit".to_vec();
        response.code = CallReplyCode::ServiceFailure as i32;
        response.reply_type = CallReplyType::Full as i32;
    }
    let full = response.reply_type == CallReplyType::Full as i32;
    let size = packet.encoded_len() + 4;
    ensure!(size <= MAX_FRAME, "oversized error reply");
    Ok((packet.packet.unwrap(), size, full))
}

fn destination(request: &CallRequest) -> Result<Pair> {
    let remote = request.caller.parse::<NodeId>()?;
    ensure!(request.caller == remote.to_string(), "caller mismatch");
    let (to, service) = request
        .address
        .strip_prefix("/net/")
        .and_then(|path| path.split_once('/'))
        .context("wrong Reliable destination")?;
    let local = to.parse::<NodeId>()?;
    ensure!(
        to == local.to_string() && !service.is_empty(),
        "wrong Reliable destination"
    );
    ensure!(
        !request.request_id.is_empty() && request.request_id.len() <= 128,
        "invalid request id"
    );
    Ok((local, remote))
}

impl RpcStream {
    fn new(
        session: Rc<Session>,
        tx: SendStream,
        rx: RecvStream,
        permit: Option<Reservation>,
        outgoing: Option<Pair>,
    ) -> Self {
        session.streams.set(session.active() + 1);
        Self {
            session,
            tx,
            rx,
            permit,
            finished: false,
            outgoing,
        }
    }

    // Never charge a global buffer for an incomplete length prefix. Inbound
    // calls reserve in stream order so a later request cannot hold the bytes
    // the head of FuturesOrdered still needs.
    async fn header(&mut self, wait: Duration) -> Result<[u8; 4]> {
        let mut header = [0; 4];
        timeout(wait, self.rx.read_exact(&mut header)).await??;
        let size = 4 + frame_length(header)?;
        self.permit = Some(reserve(&self.session.local.rx, &self.session.global.rx, size).await?);
        Ok(header)
    }

    async fn body(&mut self, header: [u8; 4]) -> Result<GsbMessage> {
        let mut data = vec![0; 4 + frame_length(header)?];
        data[..4].copy_from_slice(&header);
        let mut rest = &mut data[4..];
        while !rest.is_empty() {
            let n = timeout(READ_TIMEOUT, self.rx.read(rest))
                .await??
                .context("truncated GSB frame")?;
            ensure!(n > 0, "empty GSB read");
            rest = &mut rest[n..];
        }
        self.session
            .received
            .set(self.session.received.get() + data.len() as u64);
        codec::decode_message(&data)?.context("missing packet")
    }

    async fn fin(&mut self) -> Result<()> {
        ensure!(
            timeout(READ_TIMEOUT, self.rx.read(&mut [0]))
                .await??
                .is_none(),
            "trailing data"
        );
        Ok(())
    }

    async fn write(&mut self, frame: &[u8]) -> Result<()> {
        ensure!(frame.len() <= MAX_FRAME, "oversized frame");
        timeout(IDLE_TIMEOUT, self.tx.write_all(frame)).await??;
        self.session
            .sent
            .set(self.session.sent.get() + frame.len() as u64);
        Ok(())
    }

    // Only the owning stream can deliver replies. No entry in the relay request map.
    pub async fn submit(
        mut self,
        data: Vec<u8>,
        budget: Option<OwnedSemaphorePermit>,
        id: &str,
        replies: Option<BusSender>,
    ) -> Result<()> {
        let pair = self.outgoing.context("not an outgoing stream")?;
        ensure!(self.session.auth.allows(pair.0, pair.1), "stale delegation");
        self.write(&data).await?;
        self.tx.finish()?;
        drop((data, budget, self.permit.take()));
        if let Some(tx) = replies {
            loop {
                // A slow local sink waits here without occupying RX or TX bytes.
                let delivery = timeout(IDLE_TIMEOUT, tx.reserve()).await??;
                let header = self.header(IDLE_TIMEOUT).await?;
                let GsbMessage::CallReply(reply) = self.body(header).await? else {
                    bail!("unexpected packet")
                };
                ensure!(reply.request_id == id, "unexpected reply id");
                let full = reply.reply_type == CallReplyType::Full as i32;
                ensure!(
                    full || reply.reply_type == CallReplyType::Partial as i32,
                    "invalid reply type"
                );
                let ok = reply.code == CallReplyCode::CallReplyOk as i32;
                ensure!(
                    ok || (full
                        && [
                            CallReplyCode::CallReplyBadRequest as i32,
                            CallReplyCode::ServiceFailure as i32
                        ]
                        .contains(&reply.code)),
                    "invalid reply code"
                );
                if full {
                    self.fin().await?;
                }
                let data = if ok {
                    reply.data
                } else {
                    codec::encode_reply(reply)?
                };
                let chunk = if full {
                    ResponseChunk::Full(data)
                } else {
                    ResponseChunk::Part(data)
                };
                // A full reply and its FIN have already arrived. Cancellation
                // of the local receiver must not reset a completed QUIC stream.
                self.finished = full;
                delivery.send(chunk);
                self.permit.take();
                if full {
                    break;
                }
            }
        } else {
            self.fin().await?;
        }
        self.finished = true;
        Ok(())
    }

    async fn request(mut self, header: [u8; 4]) -> Result<(Self, CallRequest)> {
        let GsbMessage::CallRequest(request) = self.body(header).await? else {
            bail!("expected request")
        };
        self.fin().await?;
        Ok((self, request))
    }

    async fn send_reply(&mut self, reply: GsbMessage) -> Result<bool> {
        let (reply, bytes, full) = bounded_reply(reply)?;
        let _credit = reserve(&self.session.local.tx, &self.session.global.tx, bytes).await?;
        self.write(&codec::encode_message(reply)?).await?;
        Ok(full)
    }

    fn finish_reply(&mut self) -> Result<()> {
        self.tx.finish()?;
        self.finished = true;
        Ok(())
    }

    fn dispatch(mut self, state: &State, request: CallRequest, book: &RouteBook) {
        let session = self.session.clone();
        let Ok((local, remote)) = destination(&request) else {
            return;
        };
        if session.conn.close_reason().is_some() || !session.auth.allows(local, remote) {
            return;
        }
        self.permit.take();
        let active = book.incoming(local, remote, "Reliable", "iroh", session.path());
        let id = request.request_id;
        let Some(address) = state.get_public_service(&request.address) else {
            if !request.no_reply {
                let error = codec::reply_err(&id, format!("Unknown address: {}", request.address));
                tokio::task::spawn_local(async move {
                    let _active = active;
                    if self.send_reply(error).await.is_ok() {
                        let _ = self.finish_reply();
                    }
                });
            }
            return;
        };
        if request.no_reply {
            let push = bus::push(&address, &request.caller, &request.data);
            tokio::task::spawn_local(async move {
                let _active = active;
                tokio::select! {
                    _ = self.tx.stopped() => {},
                    result = timeout(READ_TIMEOUT, push) => {
                        if !matches!(result, Ok(Ok(_))) || self.finish_reply().is_err() {
                            metrics::counter!("net.iroh.reply_failed", 1);
                        }
                    }
                }
            });
            return;
        }
        // Start the local call in admission order. Its replies run independently.
        let mut responses = bus::call_stream(&address, &request.caller, &request.data);
        tokio::task::spawn_local(async move {
            let _active = active;
            let stopped = self.tx.stopped();
            let send = async {
                loop {
                    let reply = match timeout(IDLE_TIMEOUT, responses.next()).await? {
                        Some(Ok(ResponseChunk::Part(bytes))) => {
                            codec::reply_ok(&id, ResponseChunk::Part(bytes))
                        }
                        Some(Ok(ResponseChunk::Full(bytes))) => match codec::decode_reply(bytes) {
                            Ok(data) => codec::reply_ok(&id, ResponseChunk::Full(data)),
                            Err(e) => codec::reply_err(&id, e),
                        },
                        Some(Err(e)) => codec::reply_err(&id, e),
                        None => codec::reply_eos(&id),
                    };
                    if self.send_reply(reply).await? {
                        break;
                    }
                }
                self.finish_reply()
            };
            tokio::select! {
                _ = stopped => {},
                result = send => if result.is_err() { metrics::counter!("net.iroh.reply_failed", 1); }
            }
        });
    }
}

pub(super) async fn serve(session: Rc<Session>, state: State, book: RouteBook) {
    let mut reads = FuturesOrdered::new();
    let goaway = session.goaway();
    tokio::pin!(goaway);
    let mut goaway_active = true;
    loop {
        // Keep one pending accept across completed reads. Cancelling it after
        // accept_bi would reset an already submitted request waiting for space.
        let admitted = Cell::new(false);
        let accept = async {
            let (tx, rx) = session.conn.accept_bi().await?;
            // A stream beyond an announced cutoff must not restart the idle timer.
            if !session.accepts(&rx) {
                return Ok(None);
            }
            // Count an accepted stream as active even before it gets a permit.
            let mut stream = RpcStream::new(session.clone(), tx, rx, None, None);
            admitted.set(true);
            let Ok(header) = stream.header(READ_TIMEOUT).await else {
                return Ok(None);
            };
            Ok::<_, anyhow::Error>(Some((stream, header)))
        };
        tokio::pin!(accept);
        loop {
            tokio::select! {
                _ = session.conn.closed() => return,
                result = &mut goaway, if goaway_active => {
                    goaway_active = false;
                    if let Err(err) = result {
                        // Returning from serve would close every in-flight RPC.
                        // Leave the connection to the pool's idle sweep instead.
                        session.drain();
                        metrics::counter!("net.iroh.goaway_failed", 1);
                        log::debug!("Iroh GOAWAY failed: {err}");
                    } else {
                        return;
                    }
                }
                accepted = &mut accept, if reads.len() < super::STREAMS as usize
                    && (goaway_active || admitted.get()) => {
                    let Ok(stream) = accepted else { return };
                    let Some((stream,header)) = stream else { break };
                    // Credentials or the peer's cutoff may have changed while waiting.
                    if session.accepts(&stream.rx) {
                        reads.push_back(stream.request(header));
                    }
                    break;
                }
                next = reads.next(), if !reads.is_empty() => {
                    if let Some(Ok((stream, request))) = next {
                        stream.dispatch(&state, request, &book);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hybrid::iroh::{
        auth,
        delegation::{now, History, Local, Party},
        pool::{Budget, Pool, Settings},
    };
    use crate::hybrid::service::bus_channel;
    use ::iroh::{endpoint::presets, Endpoint, EndpointAddr, RelayMode};
    use tokio::sync::Notify;
    use ya_core_model::net::{self, GsbRemotePing};
    use ya_relay_client::crypto::FallbackCryptoProvider;
    use ya_service_bus::{serialization, typed, RpcMessage};

    fn test_identity(seed: u8) -> (FallbackCryptoProvider, NodeId) {
        let mut provider = FallbackCryptoProvider::default();
        let key = ethsign::SecretKey::from_raw(&[seed; 32]).unwrap();
        let alias = NodeId::from(*key.public().address());
        provider.add(key);
        (provider, alias)
    }

    async fn loopback() -> Endpoint {
        Endpoint::builder(presets::Minimal)
            .clear_ip_transports()
            .bind_addr("127.0.0.1:0")
            .unwrap()
            .relay_mode(RelayMode::Disabled)
            .alpns(vec![auth::ALPN.to_vec()])
            .bind()
            .await
            .unwrap()
    }

    async fn ping(session: &Rc<Session>, pair: Pair, id: &str) {
        let stream = session.open(pair, MAX_FRAME).await.unwrap();
        ping_on(stream, pair, id).await;
    }

    async fn ping_on(stream: RpcStream, pair: Pair, id: &str) {
        let address = format!(
            "{}/iroh-test/{id}/{}",
            net::net_service(pair.1),
            GsbRemotePing::ID
        );
        let data = codec::encode_request(
            pair.0,
            address,
            id.into(),
            serialization::to_vec(&GsbRemotePing {}).unwrap(),
            false,
        )
        .unwrap();
        let (tx, mut rx) = bus_channel();
        stream.submit(data, None, id, Some(tx)).await.unwrap();
        let Some(ResponseChunk::Full(reply)) = rx.next().await else {
            panic!("missing GSB reply");
        };
        let response: Result<GsbRemotePing, net::GenericNetError> =
            serialization::from_slice(&reply).unwrap();
        assert_eq!(response.unwrap(), GsbRemotePing {});
    }

    async fn unknown_service_returns_bad_request(session: &Rc<Session>, pair: Pair) {
        let data = codec::encode_request(
            pair.0,
            format!("/net/{}/missing", pair.1),
            "missing".into(),
            Vec::new(),
            false,
        )
        .unwrap();
        let (tx, mut rx) = bus_channel();
        session
            .open(pair, data.len())
            .await
            .unwrap()
            .submit(data, None, "missing", Some(tx))
            .await
            .unwrap();
        let Some(ResponseChunk::Full(reply)) = rx.next().await else {
            panic!("missing error reply")
        };
        assert!(matches!(
            codec::decode_reply(reply),
            Err(ya_service_bus::Error::GsbBadRequest(_))
        ));
    }

    #[actix_web::test]
    async fn cold_alias_requires_proof_before_sending_client_identities() {
        timeout(Duration::from_secs(10), async {
            let (client, server) = futures::join!(loopback(), loopback());
            let addr = EndpointAddr::new(server.id()).with_ip_addr(server.bound_sockets()[0]);
            let (dial, accept) = futures::join!(client.connect(addr, auth::ALPN), async {
                server.accept().await.unwrap().await.unwrap()
            });
            let dial = dial.unwrap();
            let (a, caller) = test_identity(5);
            let (b, wrong) = test_identity(6);
            let target = NodeId::from([9; 20]);
            let local = Local::issue(&a, client.id(), &[a.default_node_id(), caller], now())
                .await
                .unwrap();
            let remote = Local::issue(&b, server.id(), &[b.default_node_id(), wrong], now())
                .await
                .unwrap();
            let history = History::default();
            let public = Party::verify_default(server.id(), &remote.publication(), now()).unwrap();
            let stamp = history.remember(public, now()).unwrap().stamp;
            let (result, ()) = futures::join!(
                auth::authenticate(
                    &dial,
                    &local,
                    &history,
                    Some((caller, target, stamp)),
                    |_| true,
                    |_| panic!("unexpected admission")
                ),
                async {
                    let (mut tx, mut rx) = accept.accept_bi().await.unwrap();
                    let mut header = [0; 3];
                    rx.read_exact(&mut header).await.unwrap();
                    assert_eq!(header, [1, 0, 0]);
                    tx.write_all(&[2, 0, 0]).await.unwrap();
                    rx.read_exact(&mut header).await.unwrap();
                    assert_eq!(header, [5, 0, 20]);
                    let mut requested = [0; 20];
                    rx.read_exact(&mut requested).await.unwrap();
                    assert_eq!(requested, target.into_array());
                    let proof = remote.target_proof(wrong).unwrap();
                    tx.write_all(&[6, 0, proof.len() as u8]).await.unwrap();
                    tx.write_all(&proof).await.unwrap();
                    assert!(!matches!(rx.read(&mut header).await, Ok(Some(_))));
                }
            );
            assert!(result.is_err());
            assert!(!history.known(stamp, wrong, now()));
            futures::join!(client.close(), server.close());
        })
        .await
        .expect("unverified alias stalled login");
    }

    async fn failed_goaway_preserves_admitted_call(
        from: &Rc<Session>,
        to: &Rc<Session>,
        pair: Pair,
    ) {
        let state = State::new(to.auth.local.ids.iter().copied(), Default::default());
        let worker = tokio::task::spawn_local(serve(to.clone(), state.clone(), state.book.clone()));
        let (mut prefix, _rx) = from.conn.open_bi().await.unwrap();
        prefix.write_all(&[0]).await.unwrap();
        while to.active() == 0 {
            tokio::task::yield_now().await;
        }
        assert_eq!(to.global.rx.available_permits(), BUFFER_BYTES);
        assert_eq!(to.local.rx.available_permits(), CONNECTION_BYTES);
        prefix.reset(1u32.into()).unwrap();
        while to.active() != 0 {
            tokio::task::yield_now().await;
        }
        let held = to
            .global
            .rx
            .clone()
            .acquire_many_owned(BUFFER_BYTES as u32)
            .await
            .unwrap();
        futures::join!(unknown_service_returns_bad_request(from, pair), async {
            // Hold the only request between QUIC admission and frame allocation.
            while to.active() == 0 {
                tokio::task::yield_now().await;
            }
            // A truncated header exercises the control failure path without
            // waiting ten seconds for the equivalent missing-header timeout.
            let mut control = from.conn.open_uni().await.unwrap();
            control.write_all(&[1]).await.unwrap();
            control.finish().unwrap();
            while !to.draining.get() {
                assert!(!worker.is_finished());
                tokio::task::yield_now().await;
            }
            assert!(!to.drained.get());
            assert!(!to.can_close(Instant::now() + 3 * READ_TIMEOUT));
            drop(held);
        });
        assert_eq!(to.active(), 0);
        let idle = to.idle_since.get();
        assert!(!to.can_close(idle + READ_TIMEOUT));
        assert!(to.can_close(idle + 2 * READ_TIMEOUT));
        worker.abort();
    }

    #[actix_web::test]
    async fn cached_hello_supplements_aliases_then_reuses_and_renews_them() {
        timeout(Duration::from_secs(15), async {
            let (client, server) = futures::join!(loopback(), loopback());
            let (a, caller) = test_identity(3);
            let (b, target) = test_identity(4);
            let at = now() - 10;
            let ids = [a.default_node_id(), caller];
            let first = Local::issue(&a, client.id(), &ids, at).await.unwrap();
            let renewed = Local::issue(&a, client.id(), &ids, at + 1).await.unwrap();
            let acceptor = Local::issue(&b, server.id(), &[b.default_node_id(), target], at)
                .await
                .unwrap();
            let (outgoing, incoming) = (History::default(), History::default());
            for (endpoint, local, cache) in [
                (client.id(), &first, &incoming),
                (server.id(), &acceptor, &outgoing),
            ] {
                let proof = Party::verify_default(endpoint, &local.publication(), now()).unwrap();
                cache.remember(proof, now()).unwrap();
            }
            assert!(!incoming.known(first.party.stamp, caller, now()));
            let mut sessions = Vec::new();
            let mut pool = Pool::default();
            let slots = Arc::new(Semaphore::new(3));
            let mut connections = Vec::new();
            for local in [&first, &first, &renewed] {
                let addr = EndpointAddr::new(server.id()).with_ip_addr(server.bound_sockets()[0]);
                let (dial, accept) = futures::join!(client.connect(addr, auth::ALPN), async {
                    server.accept().await.unwrap().await.unwrap()
                });
                let dial = dial.unwrap();
                let (left, right) = futures::join!(
                    auth::authenticate(
                        &dial,
                        local,
                        &outgoing,
                        Some((caller, target, acceptor.party.stamp)),
                        |_| true,
                        |_| panic!("unexpected admission")
                    ),
                    auth::authenticate(&accept, &acceptor, &incoming, None, |_| true, |_| Ok(())),
                );
                let (left, right) = (left.unwrap(), right.unwrap());
                assert!(left.allows(caller, target));
                assert!(right.allows(target, caller));
                assert!(incoming.known(local.party.stamp, caller, now()));
                let session = Session::new(accept, right, false, Buffers::new(BUFFER_BYTES));
                let selected = pool.install(
                    session.clone(),
                    slots.clone().try_acquire_owned().unwrap(),
                    None,
                );
                assert!(Rc::ptr_eq(&session, &selected));
                assert!(Rc::ptr_eq(&pool.get((target, caller)).unwrap(), &session));
                sessions.push(session);
                connections.push(Session::new(dial, left, true, Buffers::new(BUFFER_BYTES)));
            }
            assert!(sessions[0].draining.get());
            assert!(sessions[0].conn.close_reason().is_none());
            assert!(!sessions[0].auth.allows(target, caller));
            assert!(!sessions[1].auth.valid());
            assert!(sessions[2].auth.valid());
            pool.remove(sessions[0].conn.stable_id());
            assert!(Rc::ptr_eq(
                &pool.get((target, caller)).unwrap(),
                &sessions[2]
            ));
            // Below the high water mark a single outbound session still ages out.
            let config = Settings::read(|_| None);
            let mut quiet = Pool::default();
            let first = &connections[0];
            quiet.insert(
                first.clone(),
                slots.clone().try_acquire_owned().unwrap(),
                None,
            );
            let expiry = first.idle_since.get() + config.max_idle;
            quiet.sweep(&config, expiry - Duration::from_secs(1));
            assert!(!first.draining.get());
            quiet.sweep(&config, expiry);
            assert!(first.draining.get());
            failed_goaway_preserves_admitted_call(&connections[2], &sessions[2], (caller, target))
                .await;
            pool.close_all();
            drop(connections);
            futures::join!(client.close(), server.close());
        })
        .await
        .expect("cached handshake did not finish");
    }

    // Only the test endpoints use loopback. No external relay or discovery is needed.
    #[actix_web::test]
    async fn authenticated_aliases_share_independent_gsb_streams() {
        timeout(Duration::from_secs(15), async {
            let (client, server) = futures::join!(loopback(), loopback());
            let addr = EndpointAddr::new(server.id()).with_ip_addr(server.bound_sockets()[0]);
            let (outbound, inbound) = futures::join!(client.connect(addr, auth::ALPN), async {
                server.accept().await.unwrap().await.unwrap()
            });
            let outbound = outbound.unwrap();
            let (a, caller) = test_identity(1);
            let (b, target) = test_identity(2);
            let a_id = a.default_node_id();
            let b_id = b.default_node_id();
            let local_a = Local::issue(&a, client.id(), &[caller, a_id], now())
                .await
                .unwrap();
            let local_b = Local::issue(&b, server.id(), &[b_id, target], now())
                .await
                .unwrap();
            drop((a, b));
            let (left_cache, right_cache) = (History::default(), History::default());
            let published =
                Party::verify_default(server.id(), &local_b.publication(), now()).unwrap();
            let stamp = left_cache.remember(published, now()).unwrap().stamp;
            let config = Settings::read(|key| {
                (key == "YA_NET_IROH_INBOUND_MAX_CONNECTIONS").then(|| "1".into())
            });
            let inbound_budget = Budget::new(config.inbound);
            let outbound_budget = Budget::new(config.outbound);
            let mut pool = Pool::default();
            let mut lease = None;
            let (left, right) = futures::join!(
                auth::authenticate(
                    &outbound,
                    &local_a,
                    &left_cache,
                    Some((caller, target, stamp)),
                    |id| id == caller || id == a_id,
                    |_| panic!("unexpected admission")
                ),
                auth::authenticate(
                    &inbound,
                    &local_b,
                    &right_cache,
                    None,
                    |id| id == target || id == b_id,
                    |id| {
                        lease = pool.reserve_peer(id, client.id(), config.per_peer);
                        ensure!(lease.is_some());
                        Ok(())
                    }
                ),
            );
            let (left, right) = (left.unwrap(), right.unwrap());
            assert_eq!(left.local, right.remote);
            assert_eq!(right.local, left.remote);
            assert!(right.allows(target, caller));
            assert!(left.allows(a_id, b_id));
            assert!(!right.allows(target, NodeId::from([9; 20])));
            assert!(!right.allows(NodeId::from([8; 20]), caller));
            let from = Session::new(outbound, left, true, Buffers::new(BUFFER_BYTES));
            let to = Session::new(inbound, right, false, Buffers::new(BUFFER_BYTES));
            pool.insert(to.clone(), inbound_budget.reserve().unwrap(), lease);
            let mut caller_pool = Pool::default();
            caller_pool.insert(from.clone(), outbound_budget.reserve().unwrap(), None);
            assert!(pool.reserve_peer(a_id, client.id(), 1).is_none());
            for pair in [
                (target, caller),
                (b_id, caller),
                (target, a_id),
                (b_id, a_id),
            ] {
                assert!(Rc::ptr_eq(&pool.get(pair).unwrap(), &to));
            }
            assert_eq!(pool.iter().count(), 1);
            // Slow handlers do not hold frame bytes while waiting for a reply.
            let capacity = from.global.tx.clone();
            let reads = to.global.rx.clone();
            let started = Rc::new(Notify::new());
            let release = Rc::new(Notify::new());
            let signal = started.clone();
            let wait = release.clone();
            let _slow = typed::bind_with_caller(
                "/public/iroh-test/slow",
                move |id, ping: GsbRemotePing| {
                    assert_eq!(id, caller.to_string());
                    signal.notify_one();
                    let wait = wait.clone();
                    async move {
                        wait.notified().await;
                        Ok(ping)
                    }
                },
            );
            let cancelled = Rc::new(Notify::new());
            let called = cancelled.clone();
            let _cancel = typed::bind_with_caller(
                "/public/iroh-test/cancel",
                move |_, ping: GsbRemotePing| {
                    called.notify_one();
                    async move {
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        Ok(ping)
                    }
                },
            );
            let _fast = typed::bind_with_caller(
                "/public/iroh-test/fast",
                move |id, ping: GsbRemotePing| async move {
                    assert_eq!(id, a_id.to_string());
                    Ok(ping)
                },
            );
            let _reverse = typed::bind_with_caller(
                "/public/iroh-test/reverse",
                move |id, ping: GsbRemotePing| async move {
                    assert_eq!(id, target.to_string());
                    Ok(ping)
                },
            );
            let respond = |session: &Rc<Session>| {
                let ids = &session.auth.local.ids;
                let state = State::new(
                    ids.iter().copied(),
                    ids.iter()
                        .copied()
                        .filter(|id| *id != caller)
                        .map(net::net_service)
                        .collect(),
                );
                tokio::task::spawn_local(serve(session.clone(), state.clone(), state.book.clone()))
            };
            let workers = [respond(&from), respond(&to)];
            unknown_service_returns_bad_request(&to, (target, caller)).await;
            tokio::select! {
                _ = ping(&from, (caller, target), "cancel") => panic!("unexpected reply"),
                _ = cancelled.notified() => {}
            }
            // STOP_SENDING cancels the response pump long before the idle timeout.
            while to.active() != 0 {
                tokio::task::yield_now().await;
            }
            assert_eq!(from.active(), 0);
            futures::join!(ping(&from, (caller, target), "slow"), async {
                started.notified().await;
                assert_eq!(from.snapshot().active_streams, 1);
                // The only inbound slot is over the watermark. It cannot
                // rotate while the slow request holds it.
                pool.sweep(&config, to.created + config.min_idle);
                assert!(pool.get((target, caller)).is_some());
                assert_eq!(capacity.available_permits(), BUFFER_BYTES);
                let held = reads
                    .clone()
                    .acquire_many_owned(BUFFER_BYTES as u32)
                    .await
                    .unwrap();
                let fast = ping(&from, (a_id, b_id), "fast");
                futures::pin_mut!(fast);
                assert!(timeout(Duration::from_millis(50), &mut fast).await.is_err());
                drop(held);
                fast.await;
                ping(&to, (target, a_id), "reverse").await;
                assert_eq!(from.snapshot().active_streams, 1);
                // Active calls survive the idle limit. Age and pressure can
                // retire both ends without cutting off an admitted call.
                let expiry = from.created + config.lifetime;
                caller_pool.sweep(&config, expiry - Duration::from_secs(1));
                assert!(caller_pool.get((caller, target)).is_some());
                let reserved = from.open((a_id, b_id), MAX_FRAME).await.unwrap();
                pool.sweep(&config, to.created + config.min_idle + config.sweep);
                assert!(to.draining.get());
                caller_pool.sweep(&config, expiry);
                assert!(from.draining.get());
                assert!(from.conn.close_reason().is_none());
                while from.remote_end.get().is_none() || to.remote_end.get().is_none() {
                    tokio::task::yield_now().await;
                }
                // A request reserved before GOAWAY may arrive after it.
                ping_on(reserved, (a_id, b_id), "fast").await;
                assert!(from.open((caller, target), MAX_FRAME).await.is_err());
                assert!(caller_pool.get((caller, target)).is_none());
                assert!(pool.get((target, caller)).is_none());
                assert!(inbound_budget.reserve().is_err());
                release.notify_one();
            });
            assert_eq!(from.snapshot().active_streams, 0);
            assert_eq!(to.snapshot().active_streams, 0);
            assert_eq!(from.snapshot().sent_bytes, to.snapshot().received_bytes);
            assert_eq!(to.snapshot().sent_bytes, from.snapshot().received_bytes);
            assert_eq!(capacity.available_permits(), BUFFER_BYTES);
            assert_eq!(reads.available_permits(), BUFFER_BYTES);
            for worker in workers {
                worker.await.unwrap();
            }
            assert!(from.drained.get() && to.drained.get());
            pool.sweep(
                &config,
                Instant::now() + config.lifetime + Duration::from_secs(2),
            );
            assert!(pool.iter().next().is_none());
            caller_pool.sweep(
                &config,
                Instant::now() + config.lifetime + Duration::from_secs(2),
            );
            assert!(caller_pool.iter().next().is_none());
            assert!(inbound_budget.reserve().is_ok());
            assert!(pool.reserve_peer(a_id, client.id(), 1).is_some());
            futures::join!(client.close(), server.close());
        })
        .await
        .expect("GSB calls blocked each other");
    }

    #[test]
    fn oversized_reply_is_a_terminal_gsb_error_even_if_only_framing_exceeds_the_limit() {
        for len in [MAX_FRAME - 4, MAX_FRAME + 1] {
            let reply = codec::reply_ok("id", ResponseChunk::Part(vec![0; len]));
            let (reply, size, full) = bounded_reply(reply).unwrap();
            assert!(full && size < 128);
            let GsbMessage::CallReply(error) = reply else {
                panic!("expected reply")
            };
            assert_eq!(error.code, CallReplyCode::ServiceFailure as i32);
            assert_eq!(error.request_id, "id");
            assert_eq!(codec::encode_reply(error).unwrap().len(), size);
        }
    }

    #[actix_web::test]
    async fn per_connection_byte_pressure_does_not_consume_global_or_tx_capacity() {
        let local = Buffers::new(CONNECTION_BYTES);
        let other = Buffers::new(CONNECTION_BYTES);
        let global = Buffers::new(BUFFER_BYTES);
        let a = reserve(&local.rx, &global.rx, MAX_FRAME).await.unwrap();
        let b = reserve(&local.rx, &global.rx, MAX_FRAME).await.unwrap();
        let waiting = reserve(&local.rx, &global.rx, 1);
        futures::pin_mut!(waiting);
        assert!(futures::poll!(&mut waiting).is_pending());
        assert_eq!(
            global.rx.available_permits(),
            BUFFER_BYTES - CONNECTION_BYTES
        );
        assert_eq!(global.tx.available_permits(), BUFFER_BYTES);
        let _small = reserve(&other.rx, &global.rx, 100).await.unwrap();
        assert_eq!(other.rx.available_permits(), CONNECTION_BYTES - 100);
        drop((a, b));
        drop(waiting.await.unwrap());
        assert_eq!(local.rx.available_permits(), CONNECTION_BYTES);
    }

    #[test]
    fn rejects_wrong_caller_target_channel_and_frame_size() {
        let local = NodeId::from([1; 20]);
        let remote = NodeId::from([2; 20]);
        let mut req = CallRequest {
            caller: remote.to_string(),
            address: format!("/net/{local}/service"),
            request_id: "1".into(),
            ..Default::default()
        };
        assert_eq!(destination(&req).unwrap(), (local, remote));
        req.caller = "not-an-id".into();
        assert!(destination(&req).is_err());
        req.caller = remote.to_string();
        req.address = format!("/net/{local}/");
        assert!(destination(&req).is_err());
        req.address = format!("/udp/net/{local}/service");
        assert!(destination(&req).is_err());
        assert!(frame_length([0; 4]).is_err());
        assert!(frame_length(u32::MAX.to_be_bytes()).is_err());
        assert_eq!(frame_length(42u32.to_be_bytes()).unwrap(), 42);
    }
}
