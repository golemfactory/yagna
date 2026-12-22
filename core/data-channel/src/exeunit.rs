//! The ExeUnit's own endpoint for the requestor's calls.
//!
//! The requestor's yagna sends the calls of [`CALLS`] for an activity
//! straight to the endpoint of its ExeUnit: the same GSB `CallRequest`
//! frames it would send to the provider's yagna ([`crate::gsb`]), one QUIC
//! stream per call, on a connection of the [`ALPN`]. Only the requestor
//! endpoint the provider's yagna admitted gets a connection
//! ([`crate::endpoint`]). [`CallServer`] checks each stream and hands the
//! call to the ExeUnit's actix thread, where [`dispatch_local`] runs it on
//! the local bus only. Everything else stays on the provider's yagna.
//!
//! A stream reset with [`codes::NOT_ADMITTED`] or [`codes::BUSY`] was not
//! dispatched, whenever it comes: the requestor then sends the same request
//! to the provider's yagna. No other code promises that.

use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use futures::{FutureExt, StreamExt};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;

use iroh::endpoint::{RecvStream, SendStream, VarInt};
use ya_client_model::NodeId;
use ya_sb_proto::codec::GsbMessage;
use ya_sb_proto::CallRequest;
use ya_service_bus::{Error, ResponseChunk};

use crate::codes;
use crate::gsb::{self, Reply};

/// Protocol version of the link, in the versions of `RegisterEndpoint`,
/// the `Create` answer, `ConnectEndpoint` and its offer. 1 and 2 were
/// development versions; 3 is the link on plain iroh with tickets.
pub const CALLS_VERSION: u16 = 3;

/// ALPN of the link's connections.
pub const ALPN: &[u8] = b"yagna/exeunit-link/3";

/// The calls the requestor sends to the ExeUnit's endpoint. Anything else
/// for `/public/exeunit/<A>` (`proxy-http`, SGX calls) keeps the provider's
/// yagna.
pub const CALLS: [&str; 4] = [
    "Exec",
    "GetExecBatchResults",
    "StreamExecBatchResults",
    "GetRunningCommand",
];

/// Largest GSB frame of any kind; a stream that starts with a larger
/// length is not a GSB stream.
const MAX_GSB_FRAME: usize = 64 * 1024 * 1024;
/// Largest request frame an endpoint reads (the default of
/// [`Limits::max_frame`]). The requestor sends larger requests to the
/// provider's yagna without trying the endpoint.
pub const MAX_REQUEST_FRAME: usize = 8 * 1024 * 1024;
/// Reply chunks waiting for the stream.
const REPLY_QUEUE: usize = 16;
/// A finished reply is kept this long, at most, until the peer read it.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

/// Bounds of the requests one endpoint takes at once.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Requests from reading to their last reply.
    pub requests: usize,
    /// Bytes of request frames, from reading until the handler has taken
    /// the message.
    pub body_budget: usize,
    /// A request frame above this is refused before it is read; it then
    /// goes through the provider's yagna.
    pub max_frame: usize,
    /// A request that makes no progress for this long is reset.
    pub read_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            requests: 32,
            body_budget: 64 * 1024 * 1024,
            max_frame: MAX_REQUEST_FRAME,
            read_timeout: Duration::from_secs(10),
        }
    }
}

/// An allowed call address, `[/transfer]/net/<P>/exeunit/<A>/<M>` with `M`
/// in [`CALLS`].
#[derive(Debug, PartialEq, Eq)]
pub struct CallAddress<'a> {
    pub provider: NodeId,
    pub activity_id: &'a str,
    pub method: &'a str,
}

impl<'a> CallAddress<'a> {
    pub fn parse(address: &'a str) -> Option<Self> {
        let rest = address.strip_prefix("/transfer").unwrap_or(address);
        let (provider, rest) = rest.strip_prefix("/net/")?.split_once('/')?;
        let (activity_id, method) = rest.strip_prefix("exeunit/")?.split_once('/')?;
        if activity_id.is_empty() || !CALLS.contains(&method) {
            return None;
        }
        Some(CallAddress {
            provider: provider.parse().ok()?,
            activity_id,
            method,
        })
    }

    /// Where the ExeUnit binds the call, as the provider's yagna maps it.
    pub fn local(&self) -> String {
        format!("/public/exeunit/{}/{}", self.activity_id, self.method)
    }
}

/// The calls one endpoint serves: from the agreement's requestor, for the
/// agreement's provider and one activity.
#[derive(Clone, Debug)]
pub struct CallScope {
    pub requestor: NodeId,
    pub provider: NodeId,
    pub activity_id: String,
}

impl CallScope {
    /// The local address of `request`, if it is an allowed call of the
    /// requestor in this scope. The stream came on a connection of the
    /// admitted requestor endpoint, which the provider's yagna took from the
    /// agreement's requestor: the request must name that requestor.
    pub fn check(&self, request: &CallRequest) -> Result<String, String> {
        match request.caller.parse::<NodeId>() {
            Ok(claimed) if claimed == self.requestor => {}
            _ => {
                return Err(format!(
                    "caller {} is not the requestor {}",
                    request.caller, self.requestor
                ))
            }
        }
        if request.no_reply {
            return Err("a push, not a call".into());
        }
        match CallAddress::parse(&request.address) {
            Some(a) if a.provider == self.provider && a.activity_id == self.activity_id => {
                Ok(a.local())
            }
            _ => Err(format!("{} is not served here", request.address)),
        }
    }
}

/// Held from reading a request until the handler took it.
pub struct BodyPermit(#[allow(dead_code)] OwnedSemaphorePermit);

/// A call for the ExeUnit's actix thread ([`dispatch_local`]).
pub struct Dispatch {
    /// `/public/exeunit/<A>/<M>`.
    pub address: String,
    /// The requestor, as yagna writes node IDs.
    pub caller: String,
    pub body: Vec<u8>,
    pub replies: mpsc::Sender<Reply>,
    pub permit: BodyPermit,
}

/// Streams of an endpoint so far.
#[derive(Debug, Default)]
pub struct CallStats {
    /// Calls handed to the actix thread.
    pub dispatched: AtomicU64,
    /// Streams refused before dispatch (the requestor falls back).
    pub refused: AtomicU64,
    /// Streams that broke or timed out before dispatch.
    pub failed: AtomicU64,
}

impl CallStats {
    fn add(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

impl std::fmt::Display for CallStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let n = |c: &AtomicU64| c.load(Ordering::Relaxed);
        write!(
            f,
            "dispatched {}, refused {}, failed {}",
            n(&self.dispatched),
            n(&self.refused),
            n(&self.failed)
        )
    }
}

/// How a call stream ended, so its owner closes it accordingly.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Reset both halves with this code; nothing was dispatched.
    Refused(VarInt),
    /// The last reply was written: finish the stream.
    Answered,
    /// The stream broke after dispatch.
    Broken,
}

/// The stream gate of an ExeUnit's endpoint; with the connection gate of
/// [`crate::endpoint`] it is the endpoint's security boundary. A stream is
/// served only if it holds one allowed call of this provider and activity
/// and names the requestor as its caller.
pub struct CallServer {
    scope: CallScope,
    limits: Limits,
    requests: Arc<Semaphore>,
    budget: Arc<Semaphore>,
    dispatch: mpsc::Sender<Dispatch>,
    stats: Arc<CallStats>,
}

impl CallServer {
    /// The server and the receiver of its calls, for [`dispatch_local`].
    pub fn new(scope: CallScope, limits: Limits) -> (Arc<Self>, mpsc::Receiver<Dispatch>) {
        // Never full: a call holds one of `limits.requests` slots.
        let (dispatch, rx) = mpsc::channel(limits.requests.max(1));
        let server = CallServer {
            requests: Arc::new(Semaphore::new(limits.requests)),
            budget: Arc::new(Semaphore::new(limits.body_budget.min(u32::MAX as usize))),
            scope,
            limits,
            dispatch,
            stats: Default::default(),
        };
        (Arc::new(server), rx)
    }

    pub fn scope(&self) -> &CallScope {
        &self.scope
    }

    pub fn stats(&self) -> Arc<CallStats> {
        self.stats.clone()
    }

    /// Serves one stream of an admitted connection, then closes it.
    pub async fn serve_stream(self: Arc<Self>, mut send: SendStream, mut recv: RecvStream) {
        // The requestor stopped reading (it resets a call its own caller
        // abandoned), or the connection is gone.
        let gone = send.stopped().map(|_| ());
        match self.serve_call_until(&mut recv, &mut send, gone).await {
            Outcome::Refused(code) => {
                let _ = send.reset(code);
                let _ = recv.stop(code);
            }
            Outcome::Answered => {
                let _ = send.finish();
                let _ = timeout(DRAIN_TIMEOUT, send.stopped()).await;
            }
            Outcome::Broken => {
                let _ = send.reset(codes::CANCELLED);
            }
        }
    }

    fn refuse(&self, code: VarInt, why: &str) -> Outcome {
        log::debug!("ExeUnit endpoint: stream refused: {why}");
        CallStats::add(&self.stats.refused);
        Outcome::Refused(code)
    }

    fn fail(&self, code: VarInt, why: &str) -> Outcome {
        log::debug!("ExeUnit endpoint: stream failed: {why}");
        CallStats::add(&self.stats.failed);
        Outcome::Refused(code)
    }

    /// Reads one call from `recv`, dispatches it and writes its replies to
    /// `send`.
    pub async fn serve_call<R, W>(&self, recv: &mut R, send: &mut W) -> Outcome
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        self.serve_call_until(recv, send, std::future::pending())
            .await
    }

    /// [`CallServer::serve_call`] that also ends when `gone` does: the
    /// caller no longer reads the replies. Without it a call whose handler
    /// is silent (the output stream of a finished batch) would keep its
    /// request slot until the handler ends, which may be never.
    pub async fn serve_call_until<R, W, G>(&self, recv: &mut R, send: &mut W, gone: G) -> Outcome
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
        G: Future<Output = ()>,
    {
        let Ok(_slot) = self.requests.clone().try_acquire_owned() else {
            return self.refuse(codes::BUSY, "too many requests");
        };
        let read_timeout = self.limits.read_timeout;

        let mut prefix = [0u8; 4];
        match timeout(read_timeout, recv.read_exact(&mut prefix)).await {
            Err(_) => return self.fail(codes::TIMED_OUT, "no request in time"),
            Ok(Err(e)) => return self.fail(codes::PROTOCOL, &e.to_string()),
            Ok(Ok(_)) => {}
        }
        let len = u32::from_be_bytes(prefix) as usize;
        if len == 0 || len > MAX_GSB_FRAME {
            // Not a GSB frame: no other kind of stream is served here.
            return self.refuse(codes::NOT_ADMITTED, "not a call");
        }
        if len > self.limits.max_frame {
            return self.refuse(codes::BUSY, &format!("request of {len} B"));
        }
        let Ok(permit) = self.budget.clone().try_acquire_many_owned(len as u32) else {
            return self.refuse(codes::BUSY, "request budget used up");
        };

        let mut frame = vec![0u8; 4 + len];
        frame[..4].copy_from_slice(&prefix);
        let mut at = 4;
        while at < frame.len() {
            match timeout(read_timeout, recv.read(&mut frame[at..])).await {
                Err(_) => return self.fail(codes::TIMED_OUT, "request stalled"),
                Ok(Ok(0)) => return self.fail(codes::PROTOCOL, "request truncated"),
                Ok(Ok(n)) => at += n,
                Ok(Err(e)) => return self.fail(codes::PROTOCOL, &e.to_string()),
            }
        }
        let request = match gsb::decode_message(&frame) {
            Ok(Some(GsbMessage::CallRequest(request))) => request,
            _ => return self.refuse(codes::NOT_ADMITTED, "not a call request"),
        };
        drop(frame);
        let address = match self.scope.check(&request) {
            Ok(address) => address,
            Err(e) => return self.refuse(codes::NOT_ADMITTED, &e),
        };

        let (replies, mut rx) = mpsc::channel(REPLY_QUEUE);
        let call = Dispatch {
            address,
            caller: self.scope.requestor.to_string(),
            body: request.data,
            replies,
            permit: BodyPermit(permit),
        };
        if self.dispatch.send(call).await.is_err() {
            return self.refuse(codes::BUSY, "ExeUnit stopping");
        }
        CallStats::add(&self.stats.dispatched);

        let request_id = request.request_id;
        tokio::pin!(gone);
        loop {
            let item = tokio::select! {
                item = rx.recv() => item,
                _ = &mut gone => {
                    // Dropping `rx` ends the local call.
                    log::debug!("ExeUnit endpoint: the requestor abandoned its call");
                    return Outcome::Broken;
                }
            };
            let item =
                item.unwrap_or_else(|| Err(Error::GsbFailure("call ended without a reply".into())));
            let (message, last) = match item {
                Ok(chunk) => {
                    let last = chunk.is_full();
                    (gsb::reply_ok(&request_id, chunk), last)
                }
                Err(e) => (gsb::reply_err(&request_id, e), true),
            };
            let written = match gsb::encode_message(message) {
                Ok(frame) => send.write_all(&frame).await.map_err(|e| e.to_string()),
                Err(e) => Err(e.to_string()),
            };
            if let Err(e) = written {
                // The caller went away; dropping `rx` ends the local call.
                log::debug!("ExeUnit endpoint: reply not sent: {e}");
                return Outcome::Broken;
            }
            if last {
                return Outcome::Answered;
            }
        }
    }
}

/// Runs the calls of a [`CallServer`] on the local bus of this thread (the
/// ExeUnit's actix thread, where its handlers are bound). Local slots only:
/// a call to an address without one fails with `NoEndpoint` and never goes
/// to the router. Ends when the server is gone.
pub async fn dispatch_local(mut rx: mpsc::Receiver<Dispatch>) {
    while let Some(call) = rx.recv().await {
        tokio::task::spawn_local(dispatch_one(call));
    }
}

async fn dispatch_one(call: Dispatch) {
    use ya_service_bus::connection::{CallRequestHandler, LocalRouterHandler};

    let Dispatch {
        address,
        caller,
        body,
        replies,
        permit,
    } = call;
    log::trace!("ExeUnit endpoint: call {address} from {caller}");
    let mut chunks =
        LocalRouterHandler::default().do_call(String::new(), caller, address, body, false);
    // The first poll hands the message to the handler's slot.
    let first = futures::poll!(chunks.next());
    drop(permit);
    let mut pending = match first {
        Poll::Ready(item) => Some(item),
        Poll::Pending => None,
    };
    loop {
        let item = match pending.take() {
            Some(item) => item,
            None => tokio::select! {
                // The requestor went away: drop the local call.
                _ = replies.closed() => return,
                item = chunks.next() => item,
            },
        };
        let item = match item {
            Some(item) => item,
            // A streaming handler's replies are all partial.
            None => {
                let _ = replies.send(Ok(ResponseChunk::Full(Vec::new()))).await;
                return;
            }
        };
        let last = !matches!(item, Ok(ResponseChunk::Part(_)));
        if replies.send(item).await.is_err() || last {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{duplex, DuplexStream};

    fn node(b: u8) -> NodeId {
        NodeId::from([b; 20])
    }

    const R: u8 = 1;
    const P: u8 = 2;

    fn scope() -> CallScope {
        CallScope {
            requestor: node(R),
            provider: node(P),
            activity_id: "act".into(),
        }
    }

    fn request(caller: impl ToString, address: &str, data: Vec<u8>, no_reply: bool) -> Vec<u8> {
        gsb::encode_request(caller, address.into(), "9".into(), data, no_reply).unwrap()
    }

    fn call(method: &str) -> Vec<u8> {
        request(
            node(R),
            &format!("/net/{}/exeunit/act/{method}", node(P)),
            b"body".to_vec(),
            false,
        )
    }

    #[test]
    fn call_addresses() {
        let p = node(P);
        for (address, method) in [
            (format!("/net/{p}/exeunit/act/Exec"), "Exec"),
            (
                format!("/transfer/net/{p}/exeunit/act/GetExecBatchResults"),
                "GetExecBatchResults",
            ),
            (
                format!("/transfer/net/{p}/exeunit/act/StreamExecBatchResults"),
                "StreamExecBatchResults",
            ),
            (
                format!("/net/{p}/exeunit/act/GetRunningCommand"),
                "GetRunningCommand",
            ),
        ] {
            let a = CallAddress::parse(&address).unwrap();
            assert_eq!((a.provider, a.activity_id, a.method), (p, "act", method));
            assert_eq!(a.local(), format!("/public/exeunit/act/{method}"));
        }
        for address in [
            // Not allowlisted: these keep the provider's yagna.
            format!("/net/{p}/exeunit/act/GetState"),
            format!("/net/{p}/exeunit/act/GetUsage"),
            format!("/net/{p}/exeunit/act/CallEncryptedService"),
            format!("/net/{p}/exeunit/act/GsbHttpCallMessage"),
            format!("/net/{p}/exeunit/act/Exec/x"),
            // Other services, channels and shapes.
            format!("/net/{p}/activity/Exec"),
            format!("/udp/net/{p}/exeunit/act/Exec"),
            format!("/net/{p}/exeunit//Exec"),
            format!("/net/{p}/exeunit/act"),
            "/public/exeunit/act/Exec".to_string(),
            "/net/0x1234/exeunit/act/Exec".to_string(),
        ] {
            assert_eq!(CallAddress::parse(&address), None, "{address}");
        }
    }

    #[test]
    fn scope_checks() {
        let s = scope();
        let check = |frame: Vec<u8>| match gsb::decode_message(&frame) {
            Ok(Some(GsbMessage::CallRequest(r))) => s.check(&r),
            _ => unreachable!(),
        };
        let p = node(P);
        assert_eq!(check(call("Exec")).unwrap(), "/public/exeunit/act/Exec");
        // A request that names someone else as its caller, or no node.
        for caller in [node(9).to_string(), String::new(), "R".into()] {
            let frame = request(caller, &format!("/net/{p}/exeunit/act/Exec"), vec![], false);
            assert!(check(frame).is_err());
        }
        // Another activity or provider, a push, a call not allowed.
        for frame in [
            request(
                node(R),
                &format!("/net/{p}/exeunit/other/Exec"),
                vec![],
                false,
            ),
            request(
                node(R),
                &format!("/net/{}/exeunit/act/Exec", node(9)),
                vec![],
                false,
            ),
            request(node(R), &format!("/net/{p}/exeunit/act/Exec"), vec![], true),
            request(
                node(R),
                &format!("/net/{p}/exeunit/act/GetState"),
                vec![],
                false,
            ),
        ] {
            assert!(check(frame).is_err());
        }
    }

    /// A server whose calls are answered by `answer` (or not at all).
    fn server(limits: Limits) -> (Arc<CallServer>, mpsc::Receiver<Dispatch>) {
        CallServer::new(scope(), limits)
    }

    /// Runs one stream with `request`; the replies are read back as GSB
    /// replies.
    async fn run(server: Arc<CallServer>, request: Vec<u8>) -> (Outcome, Vec<(Reply, bool)>) {
        let (mut client, server_side) = duplex(1 << 20);
        let (mut recv, mut send) = tokio::io::split(server_side);
        client.write_all(&request).await.unwrap();
        let outcome = server.serve_call(&mut recv, &mut send).await;
        // Both halves: the client then reads to the end.
        drop((recv, send));
        (outcome, read_replies(&mut client).await)
    }

    async fn read_replies(client: &mut DuplexStream) -> Vec<(Reply, bool)> {
        let mut buf = Vec::new();
        let _ = client.read_to_end(&mut buf).await;
        let mut replies = Vec::new();
        let mut at = 0;
        while let Ok(Some(GsbMessage::CallReply(r))) = gsb::decode_message(&buf[at..]) {
            at += 4 + u32::from_be_bytes(buf[at..at + 4].try_into().unwrap()) as usize;
            replies.push(gsb::reply_item(r));
        }
        replies
    }

    #[tokio::test]
    async fn dispatches_and_answers() {
        let (server, mut calls) = server(Limits::default());
        let answer = tokio::spawn(async move {
            let call = calls.recv().await.unwrap();
            assert_eq!(call.address, "/public/exeunit/act/StreamExecBatchResults");
            assert_eq!(call.caller, node(R).to_string());
            assert_eq!(call.body, b"body");
            call.replies
                .send(Ok(ResponseChunk::Part(vec![1])))
                .await
                .unwrap();
            call.replies
                .send(Ok(ResponseChunk::Full(vec![2])))
                .await
                .unwrap();
        });
        let (outcome, replies) = run(server.clone(), call("StreamExecBatchResults")).await;
        answer.await.unwrap();
        assert_eq!(outcome, Outcome::Answered);
        assert!(matches!(&replies[0], (Ok(ResponseChunk::Part(d)), false) if d == &[1]));
        assert!(matches!(&replies[1], (Ok(ResponseChunk::Full(d)), true) if d == &[2]));
        assert_eq!(server.stats().dispatched.load(Ordering::Relaxed), 1);

        // An error of the call ends it, as on the provider's yagna.
        let (server, mut calls) = CallServer::new(scope(), Limits::default());
        tokio::spawn(async move {
            let call = calls.recv().await.unwrap();
            let _ = call
                .replies
                .send(Err(Error::NoEndpoint("/public/exeunit/act/Exec".into())))
                .await;
        });
        let (outcome, replies) = run(server, call("Exec")).await;
        assert_eq!(outcome, Outcome::Answered);
        assert!(matches!(
            &replies[..],
            [(Err(Error::GsbBadRequest(_)), true)]
        ));
    }

    #[tokio::test]
    async fn refusals_are_not_dispatched() {
        let p = node(P);
        let cases = [
            // Names another caller.
            request(
                node(9),
                &format!("/net/{p}/exeunit/act/Exec"),
                vec![],
                false,
            ),
            // Another activity, a call not allowed, a push.
            request(node(R), &format!("/net/{p}/exeunit/b/Exec"), vec![], false),
            request(
                node(R),
                &format!("/net/{p}/exeunit/act/GetUsage"),
                vec![],
                false,
            ),
            request(node(R), &format!("/net/{p}/exeunit/act/Exec"), vec![], true),
            // Not GSB (the preamble of the file streams of version 1), a
            // broadcast.
            vec![0xD7, b'G', b'D', 0x01],
            gsb::encode_message(GsbMessage::BroadcastRequest(
                ya_sb_proto::BroadcastRequest {
                    caller: node(R).to_string(),
                    topic: "t".into(),
                    data: vec![],
                },
            ))
            .unwrap(),
        ];
        for frame in cases {
            let (server, mut calls) = server(Limits::default());
            let (outcome, replies) = run(server.clone(), frame).await;
            assert_eq!(outcome, Outcome::Refused(codes::NOT_ADMITTED));
            assert!(replies.is_empty());
            assert!(calls.try_recv().is_err(), "dispatched");
            assert_eq!(server.stats().refused.load(Ordering::Relaxed), 1);
        }
    }

    #[tokio::test]
    async fn oversized_request_refused_before_its_body() {
        let limits = Limits {
            max_frame: 1000,
            ..Default::default()
        };
        let (server, mut calls) = server(limits);
        // Only the length: the refusal does not wait for the body.
        let (outcome, _) = run(server, 1001u32.to_be_bytes().to_vec()).await;
        assert_eq!(outcome, Outcome::Refused(codes::BUSY));
        assert!(calls.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_request_times_out() {
        let (server, mut calls) = server(Limits::default());
        let mut frame = call("Exec");
        frame.truncate(frame.len() - 1);
        let (mut client, server_side) = duplex(1 << 16);
        let (mut recv, mut send) = tokio::io::split(server_side);
        client.write_all(&frame).await.unwrap();
        let started = tokio::time::Instant::now();
        let outcome = server.serve_call(&mut recv, &mut send).await;
        assert_eq!(outcome, Outcome::Refused(codes::TIMED_OUT));
        assert_eq!(started.elapsed(), Duration::from_secs(10));
        assert!(calls.try_recv().is_err());
        // Nothing at all.
        let (_client, server_side) = duplex(1 << 16);
        let (mut recv, mut send) = tokio::io::split(server_side);
        let outcome = server.serve_call(&mut recv, &mut send).await;
        assert_eq!(outcome, Outcome::Refused(codes::TIMED_OUT));
        assert_eq!(server.stats().failed.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn concurrency_and_budget() {
        let limits = Limits {
            requests: 2,
            body_budget: 2 * call("Exec").len() + 10,
            ..Default::default()
        };
        let (server, mut calls) = server(limits);
        // Two calls in flight, their handlers silent.
        let mut clients = Vec::new();
        let mut running = Vec::new();
        for _ in 0..2 {
            let (mut client, server_side) = duplex(1 << 16);
            client.write_all(&call("Exec")).await.unwrap();
            clients.push(client);
            let server = server.clone();
            running.push(tokio::spawn(async move {
                let (mut recv, mut send) = tokio::io::split(server_side);
                server.serve_call(&mut recv, &mut send).await
            }));
        }
        let first = calls.recv().await.unwrap();
        let second = calls.recv().await.unwrap();
        // A third stream: no slot.
        let (outcome, _) = run(server.clone(), call("Exec")).await;
        assert_eq!(outcome, Outcome::Refused(codes::BUSY));

        // The first call's handler took its message (permit released), and
        // the call ended: a slot is free, and the budget has room for one.
        drop(first.permit);
        first
            .replies
            .send(Ok(ResponseChunk::Full(vec![])))
            .await
            .unwrap();
        assert_eq!(running.remove(0).await.unwrap(), Outcome::Answered);
        // The second call still holds its body: a request larger than the
        // rest of the budget is refused, a small one is taken.
        let big = request(
            node(R),
            &format!("/net/{}/exeunit/act/Exec", node(P)),
            vec![0; call("Exec").len() + 20],
            false,
        );
        let (outcome, _) = run(server.clone(), big).await;
        assert_eq!(outcome, Outcome::Refused(codes::BUSY));
        let answer = tokio::spawn(async move {
            let call = calls.recv().await.unwrap();
            call.replies
                .send(Ok(ResponseChunk::Full(vec![])))
                .await
                .unwrap();
            calls
        });
        let (outcome, _) = run(server.clone(), call("Exec")).await;
        assert_eq!(outcome, Outcome::Answered);
        let _calls = answer.await.unwrap();
        drop(second);
        assert_eq!(server.stats().dispatched.load(Ordering::Relaxed), 3);
        assert_eq!(server.stats().refused.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn replies_to_a_caller_that_left() {
        let (server, mut calls) = server(Limits::default());
        let (mut client, server_side) = duplex(1 << 16);
        client
            .write_all(&call("StreamExecBatchResults"))
            .await
            .unwrap();
        let task = tokio::spawn(async move {
            let (mut recv, mut send) = tokio::io::split(server_side);
            server.serve_call(&mut recv, &mut send).await
        });
        let call = calls.recv().await.unwrap();
        drop(client);
        // The writer fails, which closes the replies: the handler's stream
        // is dropped.
        let _ = call
            .replies
            .send(Ok(ResponseChunk::Part(vec![0; 1024])))
            .await;
        assert_eq!(task.await.unwrap(), Outcome::Broken);
        call.replies.closed().await;
    }

    /// A caller that stops reading while the handler is silent frees its
    /// slot at once, and the handler's stream is dropped.
    #[tokio::test]
    async fn abandoned_silent_call_frees_its_slot() {
        let limits = Limits {
            requests: 1,
            ..Default::default()
        };
        let (server, mut calls) = server(limits);
        let (mut client, server_side) = duplex(1 << 16);
        client
            .write_all(&call("StreamExecBatchResults"))
            .await
            .unwrap();
        let (gone_tx, gone_rx) = tokio::sync::oneshot::channel::<()>();
        let serving = server.clone();
        let task = tokio::spawn(async move {
            let (mut recv, mut send) = tokio::io::split(server_side);
            let gone = async {
                let _ = gone_rx.await;
            };
            serving.serve_call_until(&mut recv, &mut send, gone).await
        });
        // Dispatched; the handler says nothing and the client stays open.
        let silent = calls.recv().await.unwrap();
        // The only slot is taken.
        let (outcome, _) = run(server.clone(), call("Exec")).await;
        assert_eq!(outcome, Outcome::Refused(codes::BUSY));

        gone_tx.send(()).unwrap();
        assert_eq!(task.await.unwrap(), Outcome::Broken);
        silent.replies.closed().await;

        // The slot is free again.
        let answer = tokio::spawn(async move {
            let call = calls.recv().await.unwrap();
            let _ = call.replies.send(Ok(ResponseChunk::Full(vec![1]))).await;
        });
        let (outcome, _) = run(server, call("Exec")).await;
        assert_eq!(outcome, Outcome::Answered);
        answer.await.unwrap();
        drop(client);
    }
}
