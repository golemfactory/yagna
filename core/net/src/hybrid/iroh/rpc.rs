//! A single GSB request and its replies own both halves of a QUIC stream.
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ::iroh::endpoint::{Connection, RecvStream, SendStream};
use anyhow::{bail, ensure, Context, Result};
use futures::{stream::FuturesOrdered, SinkExt, StreamExt};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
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

pub(super) struct Session {
    pub conn: Connection,
    pub auth: Authenticated,
    pub initiated: bool,
    pub created: Instant,
    pub idle_since: Cell<Instant>,
    pub draining: Cell<bool>,
    streams: Cell<usize>,
    pub sent: Cell<u64>,
    pub received: Cell<u64>,
}

impl Session {
    pub fn new(conn: Connection, auth: Authenticated, initiated: bool) -> Rc<Self> {
        Rc::new(Self {
            conn,
            auth,
            initiated,
            created: Instant::now(),
            idle_since: Cell::new(Instant::now()),
            draining: Cell::new(false),
            streams: Cell::new(0),
            sent: Cell::new(0),
            received: Cell::new(0),
        })
    }

    pub fn active(&self) -> usize {
        self.streams.get()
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

    pub async fn open(
        self: &Rc<Self>,
        pair: Pair,
        permit: OwnedSemaphorePermit,
    ) -> Result<RpcStream> {
        ensure!(
            !self.draining.get() && self.auth.allows(pair.0, pair.1),
            "session retiring"
        );
        let (tx, rx) = self.conn.open_bi().await?;
        ensure!(
            !self.draining.get() && self.auth.allows(pair.0, pair.1),
            "session retiring"
        );
        Ok(RpcStream::new(self.clone(), tx, rx, permit, Some(pair)))
    }
}

pub(crate) struct RpcStream {
    session: Rc<Session>,
    tx: SendStream,
    rx: RecvStream,
    _permit: OwnedSemaphorePermit,
    finished: bool,
    outgoing: Option<Pair>,
}

impl Drop for RpcStream {
    fn drop(&mut self) {
        self.session.streams.set(self.session.active() - 1);
        if self.session.active() == 0 {
            self.session.idle_since.set(Instant::now());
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
        permit: OwnedSemaphorePermit,
        outgoing: Option<Pair>,
    ) -> Self {
        session.streams.set(session.active() + 1);
        Self {
            session,
            tx,
            rx,
            _permit: permit,
            finished: false,
            outgoing,
        }
    }

    async fn read(&mut self) -> Result<GsbMessage> {
        let mut header = [0; 4];
        self.rx.read_exact(&mut header).await?;
        let len = frame_length(header)?;
        let mut data = vec![0; 4 + len];
        data[..4].copy_from_slice(&header);
        timeout(READ_TIMEOUT, self.rx.read_exact(&mut data[4..])).await??;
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
        data: &[u8],
        id: &str,
        mut replies: Option<BusSender>,
    ) -> Result<()> {
        let pair = self.outgoing.context("not an outgoing stream")?;
        ensure!(self.session.auth.allows(pair.0, pair.1), "stale delegation");
        self.write(data).await?;
        self.tx.finish()?;
        if let Some(tx) = replies.as_mut() {
            loop {
                let GsbMessage::CallReply(reply) = timeout(IDLE_TIMEOUT, self.read()).await??
                else {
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
                timeout(IDLE_TIMEOUT, tx.send(chunk)).await??;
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

    async fn request(mut self) -> Result<(Self, CallRequest)> {
        let GsbMessage::CallRequest(request) = self.read().await? else {
            bail!("expected request")
        };
        self.fin().await?;
        Ok((self, request))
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
        let active = book.incoming(local, remote, "Reliable", "iroh", session.path());
        let Some(address) = state.get_public_service(&request.address) else {
            return;
        };
        let id = request.request_id;
        if request.no_reply {
            let push = bus::push(&address, &request.caller, &request.data);
            tokio::task::spawn_local(async move {
                let _active = active;
                if !matches!(timeout(IDLE_TIMEOUT, push).await, Ok(Ok(_)))
                    || self.finish_reply().is_err()
                {
                    metrics::counter!("net.iroh.reply_failed", 1);
                }
            });
            return;
        }
        // Start the local call in admission order. Its replies run independently.
        let mut responses = bus::call_stream(&address, &request.caller, &request.data);
        tokio::task::spawn_local(async move {
            let _active = active;
            let send = async {
                loop {
                    let reply = match responses.next().await {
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
                    let full = matches!(&reply,GsbMessage::CallReply(r) if r.reply_type==CallReplyType::Full as i32);
                    self.write(&codec::encode_message(reply)?).await?;
                    if full {
                        break;
                    }
                }
                self.finish_reply()
            };
            tokio::select! {
                _=session.conn.closed()=>{},
                result=timeout(IDLE_TIMEOUT,send)=> if !matches!(result,Ok(Ok(()))) {metrics::counter!("net.iroh.reply_failed",1);}
            }
        });
    }
}

pub(super) async fn serve(
    session: Rc<Session>,
    state: State,
    book: RouteBook,
    capacity: Arc<Semaphore>,
) {
    let mut reads = FuturesOrdered::new();
    loop {
        tokio::select! {
            accepted=session.conn.accept_bi(),if reads.len()<super::STREAMS as usize=>{
                let Ok((tx,rx))=accepted else{break;};
                if session.draining.get() || !session.auth.valid() {drop((tx,rx));continue;}
                let Ok(permit)=capacity.clone().try_acquire_owned() else{drop((tx,rx));continue;};
                let stream=RpcStream::new(session.clone(),tx,rx,permit,None);
                reads.push_back(timeout(READ_TIMEOUT,stream.request()));
            }
            next=reads.next(),if !reads.is_empty()=>{
                if let Some(Ok(Ok((stream,request))))=next {
                    stream.dispatch(&state,request,&book);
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
    use ::iroh::{endpoint::presets, Endpoint, EndpointAddr, RelayMode};
    use futures::channel::mpsc;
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

    async fn ping(session: &Rc<Session>, capacity: &Arc<Semaphore>, pair: Pair, id: &str) {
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
        let (tx, mut rx) = mpsc::channel(1);
        let permit = capacity.clone().acquire_owned().await.unwrap();
        session
            .open(pair, permit)
            .await
            .unwrap()
            .submit(&data, id, Some(tx))
            .await
            .unwrap();
        let Some(ResponseChunk::Full(reply)) = rx.next().await else {
            panic!("missing GSB reply");
        };
        let response: Result<GsbRemotePing, net::GenericNetError> =
            serialization::from_slice(&reply).unwrap();
        assert_eq!(response.unwrap(), GsbRemotePing {});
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
                sessions.push(right);
                dial.close(0u32.into(), b"test");
            }
            assert!(!sessions[0].allows(target, caller));
            assert!(!sessions[1].valid());
            assert!(sessions[2].valid());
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
            let from = Session::new(outbound, left, true);
            let to = Session::new(inbound, right, false);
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
            let capacity = Arc::new(Semaphore::new(4));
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
                    ids.iter().map(net::net_service).collect(),
                );
                tokio::task::spawn_local(serve(
                    session.clone(),
                    state.clone(),
                    state.book.clone(),
                    capacity.clone(),
                ))
            };
            let workers = [respond(&from), respond(&to)];
            futures::join!(ping(&from, &capacity, (caller, target), "slow"), async {
                started.notified().await;
                assert_eq!(from.snapshot().active_streams, 1);
                // The only inbound slot is over the watermark. It cannot
                // rotate while the slow request holds it.
                pool.sweep(&config, to.created + config.min_idle);
                assert!(pool.get((target, caller)).is_some());
                ping(&from, &capacity, (a_id, b_id), "fast").await;
                ping(&to, &capacity, (target, a_id), "reverse").await;
                assert_eq!(from.snapshot().active_streams, 1);
                // Sustained saturation and age retire sessions without cutting
                // off the active request in either direction.
                pool.sweep(&config, to.created + config.min_idle + config.sweep);
                caller_pool.sweep(&config, from.created + config.lifetime);
                assert!(from.draining.get());
                assert!(caller_pool.get((caller, target)).is_none());
                assert!(to.draining.get());
                assert!(pool.get((target, caller)).is_none());
                assert!(inbound_budget.reserve().is_err());
                release.notify_one();
            });
            assert_eq!(from.snapshot().active_streams, 0);
            assert_eq!(to.snapshot().active_streams, 0);
            assert_eq!(from.snapshot().sent_bytes, to.snapshot().received_bytes);
            assert_eq!(to.snapshot().sent_bytes, from.snapshot().received_bytes);
            assert_eq!(capacity.available_permits(), 4);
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
            for worker in workers {
                worker.abort();
            }
            futures::join!(client.close(), server.close());
        })
        .await
        .expect("GSB calls blocked each other");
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
