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
use ya_core_model::{
    net::{self, local::IrohSession},
    NodeId,
};
use ya_sb_proto::{codec::GsbMessage, CallReplyCode, CallReplyType, CallRequest};
use ya_service_bus::{untyped as bus, ResponseChunk};

use super::super::{
    codec,
    service::{BusSender, State},
    transport::RouteBook,
};
use super::auth::Party;

pub(crate) const MAX_FRAME: usize = 4 * 1024 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(10);
const IDLE_TIMEOUT: Duration = Duration::from_secs(300);

pub(crate) struct Session {
    pub conn: Connection,
    pub local: Party,
    pub remote: Party,
    pub initiated: bool,
    pub created: Instant,
    pub outgoing: Cell<usize>,
    pub incoming: Cell<usize>,
    pub sent: Cell<u64>,
    pub received: Cell<u64>,
}

impl Session {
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
            local_id: self.local.acting,
            node_id: self.remote.acting,
            default_id: self.remote.default,
            endpoint_id: self.conn.remote_id().to_string(),
            path: self.path().into(),
            age_ms: self.created.elapsed().as_millis() as u64,
            active_streams: self.outgoing.get() + self.incoming.get(),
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

    pub async fn open(self: &Rc<Self>, permit: OwnedSemaphorePermit) -> Result<RpcStream> {
        let (tx, rx) = self.conn.open_bi().await?;
        Ok(RpcStream::new(self.clone(), tx, rx, permit, true))
    }
}

pub(crate) struct RpcStream {
    session: Rc<Session>,
    tx: SendStream,
    rx: RecvStream,
    _permit: OwnedSemaphorePermit,
    outbound: bool,
    finished: bool,
}

impl Drop for RpcStream {
    fn drop(&mut self) {
        let count = self.counter();
        count.set(count.get() - 1);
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

fn destination(request: &CallRequest, local: NodeId, remote: NodeId) -> Result<()> {
    ensure!(request.caller == remote.to_string(), "caller mismatch");
    let prefix = format!("{}/", net::net_service(local));
    ensure!(
        request.address.starts_with(&prefix) && request.address.len() > prefix.len(),
        "wrong Reliable destination"
    );
    ensure!(
        !request.request_id.is_empty() && request.request_id.len() <= 128,
        "invalid request id"
    );
    Ok(())
}

impl RpcStream {
    fn new(
        session: Rc<Session>,
        tx: SendStream,
        rx: RecvStream,
        permit: OwnedSemaphorePermit,
        outbound: bool,
    ) -> Self {
        let this = Self {
            session,
            tx,
            rx,
            _permit: permit,
            outbound,
            finished: false,
        };
        this.counter().set(this.counter().get() + 1);
        this
    }

    fn counter(&self) -> &Cell<usize> {
        if self.outbound {
            &self.session.outgoing
        } else {
            &self.session.incoming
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
        destination(
            &request,
            self.session.local.acting,
            self.session.remote.acting,
        )?;
        Ok((self, request))
    }

    fn dispatch(mut self, state: &State, request: CallRequest, book: &RouteBook) {
        let session = self.session.clone();
        if session.conn.close_reason().is_some() {
            return;
        }
        let active = book.incoming(
            session.local.acting,
            session.remote.acting,
            "Reliable",
            "iroh",
            session.path(),
        );
        let Some(address) = state.get_public_service(&request.address) else {
            return;
        };
        let id = request.request_id;
        if request.no_reply {
            let push = bus::push(&address, &request.caller, &request.data);
            tokio::task::spawn_local(async move {
                let _active = active;
                if matches!(timeout(IDLE_TIMEOUT, push).await, Ok(Ok(_))) {
                    self.finished = self.tx.finish().is_ok();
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
                self.tx.finish()?;
                self.finished = true;
                anyhow::Ok(())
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
                let Ok(permit)=capacity.clone().try_acquire_owned() else{drop((tx,rx));continue;};
                let stream=RpcStream::new(session.clone(),tx,rx,permit,false);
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
        destination(&req, local, remote).unwrap();
        assert!(destination(&req, local, local).is_err());
        assert!(destination(&req, remote, remote).is_err());
        req.address = format!("/udp/net/{local}/service");
        assert!(destination(&req, local, remote).is_err());
        assert!(frame_length([0; 4]).is_err());
        assert!(frame_length(u32::MAX.to_be_bytes()).is_err());
        assert_eq!(frame_length(42u32.to_be_bytes()).unwrap(), 42);
    }
}
