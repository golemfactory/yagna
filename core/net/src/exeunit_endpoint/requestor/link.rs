//! The calls of a linked activity (`ya_data_channel::exeunit`).
//!
//! * [`forward`] sends an allowlisted call of the activity on the link's
//!   connection, the one to the endpoint the provider vouched for, when the
//!   path rule holds ([`path_allows`]). Without a usable
//!   connection the call goes the old way, through the provider's yagna,
//!   at once.
//! * A call falls back to the old way only when the ExeUnit cannot have
//!   dispatched it ([`exchange`]); after that an error goes to the caller,
//!   so `Exec` never runs twice.
//! * Replies come to the net's handler as the relay client hands them on
//!   (`hybrid::codec::reply_chunk`), so a caller gets the same results on
//!   both paths.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::channel::mpsc as bus_mpsc;
use futures::future::LocalBoxFuture;
use futures::{SinkExt, StreamExt};
use metrics::counter;
use tokio::runtime::Handle;
use tokio::sync::{mpsc, watch};

use ya_core_model::NodeId;
use ya_data_channel::codes;
use ya_data_channel::endpoint::{is_closed, path_of, PathKind};
use ya_data_channel::exeunit::{CallAddress, MAX_REQUEST_FRAME};
use ya_data_channel::iroh::endpoint::{
    Connection, ReadError, ReadExactError, RecvStream, SendStream, VarInt, WriteError,
};
use ya_sb_proto::codec::GsbMessage;
use ya_sb_proto::CallReplyCode;
use ya_service_bus::ResponseChunk;

use super::super::LinkCounters;
use crate::hybrid::codec;

/// Replies of a call as the net's local bus handler takes them.
pub(super) type BusSender = bus_mpsc::Sender<ResponseChunk>;
pub(crate) type BusReceiver = bus_mpsc::Receiver<ResponseChunk>;

/// Reply chunks of a direct call waiting for the net thread.
const REPLY_QUEUE: usize = 16;
/// Largest reply frame read from an ExeUnit.
const MAX_REPLY_FRAME: usize = 64 * 1024 * 1024;

/// The activity of `address` if it is an allowlisted call to `to`'s
/// ExeUnit; such calls may go to the ExeUnit's endpoint.
pub(super) fn call_activity(address: &str, to: NodeId) -> Option<String> {
    CallAddress::parse(address)
        .filter(|a| a.provider == to)
        .map(|a| a.activity_id.to_string())
}

/// The path rule (0.19's D9, against this net): the link is used if its
/// path is direct, or if this net's session to the provider is not direct
/// either (it goes through the relay server). A relayed link next to a
/// direct session to the provider would add a relay hop instead of removing
/// the provider's yagna from the way.
pub(super) fn path_allows(link: PathKind, provider_p2p: bool) -> bool {
    link == PathKind::Direct || !provider_p2p
}

/// The link to the ExeUnit of one activity: the connection we keep to the
/// endpoint the provider vouched for.
pub(super) struct Link {
    pub(super) activity_id: String,
    pub(super) agreement_id: String,
    pub(super) requestor: NodeId,
    pub(super) provider: NodeId,
    /// Only a connection to the vouched endpoint is set here.
    conn: watch::Sender<Option<Connection>>,
    stop: watch::Sender<bool>,
}

impl Link {
    pub(super) fn new(
        activity_id: String,
        agreement_id: String,
        requestor: NodeId,
        provider: NodeId,
    ) -> Arc<Self> {
        Arc::new(Link {
            activity_id,
            agreement_id,
            requestor,
            provider,
            conn: watch::channel(None).0,
            stop: watch::channel(false).0,
        })
    }

    pub(super) fn set_conn(&self, conn: Option<Connection>) {
        self.conn.send_replace(conn);
    }

    /// The connection a call may go on now.
    fn usable(&self) -> Option<Connection> {
        self.conn.borrow().clone().filter(|c| !is_closed(c))
    }

    /// Waits up to `within` for a connection; `false` if there is none by
    /// then, or the link ended.
    pub(super) async fn connected(&self, within: Duration) -> bool {
        let mut conn = self.conn.subscribe();
        let connected = async {
            tokio::select! {
                _ = self.stopped() => false,
                c = conn.wait_for(|c| c.is_some()) => c.is_ok(),
            }
        };
        tokio::time::timeout(within, connected)
            .await
            .unwrap_or(false)
    }

    /// Stops the link's dialing and closes its connection.
    pub(super) fn stop(&self) {
        self.stop.send_replace(true);
        if let Some(conn) = self.conn.send_replace(None) {
            conn.close(codes::CANCELLED, b"link dropped");
        }
    }

    pub(super) async fn stopped(&self) {
        let mut rx = self.stop.subscribe();
        let _ = rx.wait_for(|stopped| *stopped).await;
    }

    pub(super) fn is_stopped(&self) -> bool {
        *self.stop.borrow()
    }
}

/// The links, by activity. Shared by the net thread and the links'
/// runtime.
#[derive(Default)]
pub(super) struct Links {
    links: Mutex<HashMap<String, Arc<Link>>>,
}

impl Links {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<Link>>> {
        self.links.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Adds a link, unless there are `max` already; one of the same
    /// activity before it is stopped.
    pub(super) fn insert(&self, link: Arc<Link>, max: usize) -> bool {
        let mut links = self.lock();
        if links.len() >= max && !links.contains_key(&link.activity_id) {
            return false;
        }
        if let Some(old) = links.insert(link.activity_id.clone(), link) {
            old.stop();
        }
        true
    }

    pub(super) fn get(&self, activity_id: &str) -> Option<Arc<Link>> {
        self.lock().get(activity_id).cloned()
    }

    /// Stops and drops the link of an activity.
    pub(super) fn revoke(&self, activity_id: &str) -> bool {
        let link = self.lock().remove(activity_id);
        link.map(|link| link.stop()).is_some()
    }

    /// Drops `link` if it is still the activity's link.
    pub(super) fn remove_link(&self, link: &Arc<Link>) {
        let mut links = self.lock();
        if links
            .get(&link.activity_id)
            .is_some_and(|l| Arc::ptr_eq(l, link))
        {
            links.remove(&link.activity_id);
        }
    }

    pub(super) fn len(&self) -> usize {
        self.lock().len()
    }

    /// Links whose connection calls may go on now.
    pub(super) fn connected(&self) -> usize {
        self.lock()
            .values()
            .filter(|l| l.usable().is_some())
            .count()
    }

    /// Stops and drops every link.
    pub(super) fn stop_all(&self) {
        for (_, link) in self.lock().drain() {
            link.stop();
        }
    }
}

/// What happened to the calls of linked activities, and to the links. Each
/// count also goes to the metrics.
#[derive(Default, Debug)]
pub(super) struct Counters {
    link: AtomicU64,
    old_path: AtomicU64,
    fallback: AtomicU64,
    failed: AtomicU64,
    redials: AtomicU64,
    refreshed: AtomicU64,
}

impl Counters {
    pub(super) fn snapshot(&self) -> LinkCounters {
        let n = |c: &AtomicU64| c.load(Ordering::Relaxed);
        LinkCounters {
            link_calls: n(&self.link),
            old_path_calls: n(&self.old_path),
            fallbacks: n(&self.fallback),
            failed_calls: n(&self.failed),
            redials: n(&self.redials),
            refreshed_offers: n(&self.refreshed),
            ..Default::default()
        }
    }

    fn link(&self) {
        self.link.fetch_add(1, Ordering::Relaxed);
        counter!("net.exeunit-link.calls.link", 1);
    }

    fn old_path(&self) {
        self.old_path.fetch_add(1, Ordering::Relaxed);
        counter!("net.exeunit-link.calls.old-path", 1);
    }

    fn fallback(&self) {
        self.fallback.fetch_add(1, Ordering::Relaxed);
        counter!("net.exeunit-link.calls.fallback", 1);
    }

    fn failed(&self) {
        self.failed.fetch_add(1, Ordering::Relaxed);
        counter!("net.exeunit-link.calls.failed", 1);
    }

    pub(super) fn redial(&self) {
        self.redials.fetch_add(1, Ordering::Relaxed);
        counter!("net.exeunit-link.redials", 1);
    }

    pub(super) fn refreshed(&self) {
        self.refreshed.fetch_add(1, Ordering::Relaxed);
        counter!("net.exeunit-link.offers.refreshed", 1);
    }
}

impl std::fmt::Display for Counters {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let c = self.snapshot();
        write!(
            f,
            "on links {}, old path {}, fallback {}, failed {}",
            c.link_calls, c.old_path_calls, c.fallbacks, c.failed_calls
        )
    }
}

/// Whether `request` (a frame with its length prefix) is above what an
/// ExeUnit endpoint reads.
pub(super) fn too_large(request: &[u8]) -> bool {
    request.len().saturating_sub(4) > MAX_REQUEST_FRAME
}

fn request_id() -> String {
    rand::random::<u64>().to_string()
}

/// A call of a linked activity (on the net thread): on the link's
/// connection if there is one to use, else, or if the ExeUnit cannot have
/// dispatched it, the old way (`old_path`) with the same message.
#[allow(clippy::too_many_arguments)]
pub(super) fn forward<P, O>(
    rt: Handle,
    counters: Arc<Counters>,
    link: Arc<Link>,
    address: String,
    msg: &[u8],
    is_p2p: P,
    old_path: O,
) -> BusReceiver
where
    P: FnOnce() -> LocalBoxFuture<'static, bool> + 'static,
    O: FnOnce() -> BusReceiver + 'static,
{
    let request_id = request_id();
    // A request the ExeUnit would refuse unread is not sent there at all.
    let request = codec::encode_request(
        link.requestor,
        address,
        request_id.clone(),
        msg.to_vec(),
        false,
    )
    .ok()
    .filter(|r| !too_large(r));
    let (Some(request), Some(conn)) = (request, link.usable()) else {
        counters.old_path();
        return old_path();
    };
    let (tx, rx) = bus_mpsc::channel(1);
    tokio::task::spawn_local(async move {
        let path = path_of(&conn);
        if path != PathKind::Direct && !path_allows(path, is_p2p().await) {
            log::trace!(
                "Net: ExeUnit of {} not used, its path is {path:?} and the provider's is direct",
                link.activity_id
            );
            counters.old_path();
            pipe(old_path(), tx).await;
            return;
        }
        let (link_tx, link_rx) = mpsc::channel(REPLY_QUEUE);
        let open = async move {
            conn.open_bi()
                .await
                .map(|(send, recv)| QuicCall {
                    send,
                    recv,
                    done: false,
                })
                .map_err(|e| e.to_string())
        };
        let direct = rt.spawn(direct(open, request, link_tx));
        let direct = async move {
            direct
                .await
                .unwrap_or_else(|e| Err(Direct::Failed(format!("link task: {e}"))))
        };
        let count = |path: &Path| match path {
            Path::Direct | Path::Abandoned => counters.link(),
            Path::Fallback(why) => {
                log::debug!(
                    "Net: call of activity {} sent to the provider: {why}",
                    link.activity_id
                );
                counters.fallback();
            }
            Path::Failed => counters.failed(),
        };
        call_via(direct, link_rx, tx, &request_id, old_path, count).await;
    });
    rx
}

/// Passes the replies of the old path on.
async fn pipe(mut from: BusReceiver, mut to: BusSender) {
    while let Some(chunk) = from.next().await {
        if to.send(chunk).await.is_err() {
            break;
        }
    }
}

/// Where a call went.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Path {
    Direct,
    /// The ExeUnit cannot have dispatched it; sent to the provider.
    Fallback(String),
    /// Failed after the request was written; the caller got the error.
    Failed,
    /// The caller went away.
    Abandoned,
}

/// Why a direct call ended without its last reply.
#[derive(Debug)]
pub(super) enum Direct {
    /// The request cannot have reached the ExeUnit: send it to the
    /// provider.
    NotSent(String),
    /// It may have: the error goes to the caller.
    Failed(String),
    /// The caller went away.
    Abandoned,
}

/// The error a caller gets for a call cut off after it was sent, as the
/// net hands on a failure of the old path.
fn error_chunk(request_id: &str, e: &str) -> ResponseChunk {
    let reply = codec::encode_error(request_id, e, CallReplyCode::ServiceFailure as i32)
        .unwrap_or_default();
    ResponseChunk::Full(reply)
}

/// Runs a direct call (`direct`, whose replies come on `link_replies`), on
/// the net thread, and falls back to `old_path` where D8 allows. `count`
/// gets where the call went before the caller can see its end (its last
/// reply, its error, or any reply of the old path), so that counters are
/// never behind what a caller has seen.
pub(super) async fn call_via<D, O, C>(
    direct: D,
    mut link_replies: mpsc::Receiver<ResponseChunk>,
    mut replies: BusSender,
    request_id: &str,
    old_path: O,
    count: C,
) -> Path
where
    D: Future<Output = Result<(), Direct>>,
    O: FnOnce() -> BusReceiver,
    C: FnOnce(&Path),
{
    let mut to_caller = replies.clone();
    // Passes the replies on, all but the last, which waits until the call
    // is counted. Ends when the caller has gone away, and drops
    // `link_replies`: `direct` sees that and ends the call.
    let pass_on = async move {
        let mut last = None;
        while let Some(chunk) = link_replies.recv().await {
            if matches!(chunk, ResponseChunk::Full(_)) {
                last = Some(chunk);
            } else if to_caller.send(chunk).await.is_err() {
                break;
            }
        }
        last
    };
    let (last, result) = futures::join!(pass_on, direct);
    let path = match &result {
        Ok(()) => Path::Direct,
        Err(Direct::Abandoned) => Path::Abandoned,
        Err(Direct::NotSent(why)) => Path::Fallback(why.clone()),
        Err(Direct::Failed(_)) => Path::Failed,
    };
    count(&path);
    match result {
        Ok(()) => {
            if let Some(last) = last {
                let _ = replies.send(last).await;
            }
        }
        Err(Direct::Abandoned) => {}
        Err(Direct::NotSent(_)) => pipe(old_path(), replies).await,
        Err(Direct::Failed(e)) => {
            let _ = replies.send(error_chunk(request_id, &e)).await;
        }
    }
    path
}

/// A direct call, on the links' runtime: sends `request` on a stream from
/// `open` and passes the replies on. A caller that goes away ends it
/// (dropping the stream resets it).
pub(super) async fn direct<S, O>(
    open: O,
    request: Vec<u8>,
    replies: mpsc::Sender<ResponseChunk>,
) -> Result<(), Direct>
where
    S: CallStream,
    O: Future<Output = Result<S, String>>,
{
    tokio::select! {
        _ = replies.closed() => Err(Direct::Abandoned),
        result = exchange(open, &request, &replies) => result,
    }
}

/// An error of a call stream, with the peer's code if it reset or stopped
/// the stream.
#[derive(Debug)]
pub(super) enum StreamError {
    Reset(VarInt),
    Other(String),
}

impl std::fmt::Display for StreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StreamError::Reset(code) => write!(f, "stream reset with code {code}"),
            StreamError::Other(e) => f.write_str(e),
        }
    }
}

/// A call stream on the ExeUnit's connection (a fake one in tests).
pub(super) trait CallStream {
    async fn write_all(&mut self, buf: &[u8]) -> Result<(), StreamError>;
    fn finish(&mut self) -> Result<(), StreamError>;
    /// One GSB frame, prefix included; `None` if the stream ended cleanly.
    async fn read_frame(&mut self) -> Result<Option<Vec<u8>>, StreamError>;
    /// The call is over: closing the stream must not reset it.
    fn done(&mut self);
}

fn reply_error(e: impl std::fmt::Display) -> Direct {
    Direct::Failed(format!("Net: error receiving reply from the ExeUnit: {e}"))
}

/// After the whole request was handed to QUIC, only a refusal before any
/// reply says the ExeUnit did not dispatch it (`ya_data_channel::exeunit`).
fn after_write(e: StreamError, replied: bool) -> Direct {
    match e {
        StreamError::Reset(code)
            if !replied && (code == codes::NOT_ADMITTED || code == codes::BUSY) =>
        {
            Direct::NotSent(format!("refused by the ExeUnit (code {code})"))
        }
        e => reply_error(e),
    }
}

/// Sends `request` on a stream from `open` and passes the replies on.
pub(super) async fn exchange<S, O>(
    open: O,
    request: &[u8],
    replies: &mpsc::Sender<ResponseChunk>,
) -> Result<(), Direct>
where
    S: CallStream,
    O: Future<Output = Result<S, String>>,
{
    let mut stream = open
        .await
        .map_err(|e| Direct::NotSent(format!("opening a stream: {e}")))?;
    // Not all of it was taken: the ExeUnit cannot have a whole frame.
    stream
        .write_all(request)
        .await
        .map_err(|e| Direct::NotSent(format!("sending the request: {e}")))?;
    stream.finish().map_err(|e| after_write(e, false))?;
    let mut replied = false;
    loop {
        let reply = match stream.read_frame().await {
            Ok(Some(frame)) => match codec::decode_message(&frame) {
                Ok(Some(GsbMessage::CallReply(reply))) => reply,
                Ok(_) => return Err(reply_error("unexpected message")),
                Err(e) => return Err(reply_error(e)),
            },
            Ok(None) => return Err(reply_error("stream ended before the reply")),
            Err(e) => return Err(after_write(e, replied)),
        };
        replied = true;
        let (chunk, last) = codec::reply_chunk(reply).map_err(reply_error)?;
        if last {
            stream.done();
        }
        if replies.send(chunk).await.is_err() || last {
            return Ok(());
        }
    }
}

/// The two halves of a call stream on the ExeUnit's connection. Dropped
/// before the last reply, it resets the stream.
struct QuicCall {
    send: SendStream,
    recv: RecvStream,
    done: bool,
}

impl Drop for QuicCall {
    fn drop(&mut self) {
        if !self.done {
            let _ = self.send.reset(codes::CANCELLED);
            let _ = self.recv.stop(codes::CANCELLED);
        }
    }
}

fn read_error(e: ReadError) -> StreamError {
    match e {
        ReadError::Reset(code) => StreamError::Reset(code),
        e => StreamError::Other(e.to_string()),
    }
}

impl CallStream for QuicCall {
    async fn write_all(&mut self, buf: &[u8]) -> Result<(), StreamError> {
        self.send.write_all(buf).await.map_err(|e| match e {
            WriteError::Stopped(code) => StreamError::Reset(code),
            e => StreamError::Other(e.to_string()),
        })
    }

    fn finish(&mut self) -> Result<(), StreamError> {
        self.send
            .finish()
            .map_err(|e| StreamError::Other(e.to_string()))
    }

    async fn read_frame(&mut self) -> Result<Option<Vec<u8>>, StreamError> {
        let mut header = [0u8; 4];
        match self.recv.read_exact(&mut header).await {
            Ok(()) => {}
            Err(ReadExactError::FinishedEarly(0)) => return Ok(None),
            Err(ReadExactError::FinishedEarly(_)) => {
                return Err(StreamError::Other("stream ended in a frame".into()))
            }
            Err(ReadExactError::ReadError(e)) => return Err(read_error(e)),
        }
        let len = u32::from_be_bytes(header) as usize;
        if len > MAX_REPLY_FRAME {
            return Err(StreamError::Other(format!("reply of {len} B")));
        }
        let total = 4 + len;
        let mut frame = Vec::with_capacity(total.min(64 * 1024));
        frame.extend_from_slice(&header);
        while frame.len() < total {
            match self.recv.read_chunk(total - frame.len()).await {
                Ok(Some(chunk)) => frame.extend_from_slice(&chunk),
                Ok(None) => return Err(StreamError::Other("stream ended in a frame".into())),
                Err(e) => return Err(read_error(e)),
            }
        }
        Ok(Some(frame))
    }

    fn done(&mut self) {
        self.done = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicUsize;
    use ya_data_channel::gsb;

    #[test]
    fn calls_of_exeunits() {
        let p: NodeId = "0x95369fc6fd02afeca110b9c32a21fb8ad899ee0a"
            .parse()
            .unwrap();
        let other: NodeId = "0x1111111111111111111111111111111111111111"
            .parse()
            .unwrap();
        for m in ["Exec", "GetRunningCommand"] {
            assert_eq!(
                call_activity(&format!("/net/{p}/exeunit/a1/{m}"), p).as_deref(),
                Some("a1")
            );
        }
        for m in ["GetExecBatchResults", "StreamExecBatchResults"] {
            assert_eq!(
                call_activity(&format!("/transfer/net/{p}/exeunit/a1/{m}"), p).as_deref(),
                Some("a1")
            );
        }
        for address in [
            // Calls that keep the provider's yagna.
            format!("/net/{p}/exeunit/a1/GetState"),
            format!("/net/{p}/exeunit/a1/GsbHttpCallMessage"),
            format!("/net/{p}/exeunit/a1/CallEncryptedService"),
            format!("/net/{p}/activity/CreateActivity"),
            format!("/udp/net/{p}/exeunit/a1/Exec"),
            // Another node in the address than the one called.
            format!("/net/{other}/exeunit/a1/Exec"),
        ] {
            assert_eq!(call_activity(&address, p), None, "{address}");
        }
    }

    /// The ExeUnit decodes with `ya_data_channel::gsb` what the link
    /// encodes with the hybrid codec, and the reverse.
    #[test]
    fn codecs_agree() {
        let request = |no_reply| {
            let a = codec::encode_request(
                NodeId::from([1u8; 20]),
                "/net/x/exeunit/a/Exec".into(),
                "7".into(),
                vec![1, 2, 3],
                no_reply,
            )
            .unwrap();
            let b = gsb::encode_request(
                NodeId::from([1u8; 20]),
                "/net/x/exeunit/a/Exec".into(),
                "7".into(),
                vec![1, 2, 3],
                no_reply,
            )
            .unwrap();
            (a, b)
        };
        for no_reply in [false, true] {
            let (a, b) = request(no_reply);
            assert_eq!(a, b);
        }
        let replies = [
            (
                codec::reply_ok("7", ResponseChunk::Part(vec![1])),
                gsb::reply_ok("7", ResponseChunk::Part(vec![1])),
            ),
            (
                codec::reply_ok("7", ResponseChunk::Full(vec![2])),
                gsb::reply_ok("7", ResponseChunk::Full(vec![2])),
            ),
            (codec::reply_err("7", "no"), gsb::reply_err("7", "no")),
            (codec::reply_eos("7"), gsb::reply_eos("7")),
        ];
        for (a, b) in replies {
            let (a, b) = (
                codec::encode_message(a).unwrap(),
                gsb::encode_message(b).unwrap(),
            );
            assert_eq!(a, b);
            assert!(matches!(
                (codec::decode_message(&b), gsb::decode_message(&a)),
                (
                    Ok(Some(GsbMessage::CallReply(_))),
                    Ok(Some(GsbMessage::CallReply(_)))
                )
            ));
        }
    }

    #[test]
    fn requests_above_the_endpoint_limit() {
        let frame = |len: usize| vec![0u8; 4 + len];
        assert!(!too_large(&frame(0)));
        assert!(!too_large(&frame(MAX_REQUEST_FRAME)));
        assert!(too_large(&frame(MAX_REQUEST_FRAME + 1)));
        assert!(!too_large(&[]));
    }

    #[test]
    fn path_rule() {
        use PathKind::*;
        for provider_p2p in [false, true] {
            assert!(path_allows(Direct, provider_p2p));
        }
        // The net's session to the provider goes through the relay server.
        assert!(path_allows(Relay, false));
        assert!(path_allows(Unknown, false));
        // It is direct.
        assert!(!path_allows(Relay, true));
        assert!(!path_allows(Unknown, true));
    }

    /// What a read of the fake stream gives.
    type Read = Result<Option<Vec<u8>>, fn() -> StreamError>;

    /// What the fake ExeUnit does with a stream.
    #[derive(Clone)]
    enum Script {
        /// Writing fails with this error; nothing reaches the ExeUnit.
        WriteFails(fn() -> StreamError),
        /// The ExeUnit resets the stream before dispatching: reading fails.
        Refuses(fn() -> StreamError),
        /// The ExeUnit dispatches, then the stream gives these.
        Dispatched(Vec<Read>),
        /// `finish` fails after the request was taken.
        FinishFails,
    }

    #[derive(Default)]
    struct World {
        exeunit: AtomicUsize,
        provider: AtomicUsize,
    }

    struct Fake {
        script: Script,
        reads: VecDeque<Read>,
        world: Arc<World>,
    }

    impl CallStream for Fake {
        async fn write_all(&mut self, _: &[u8]) -> Result<(), StreamError> {
            match &self.script {
                Script::WriteFails(e) => Err(e()),
                Script::Refuses(e) => {
                    self.reads.push_back(Err(*e));
                    Ok(())
                }
                Script::Dispatched(reads) => {
                    self.world.exeunit.fetch_add(1, Ordering::SeqCst);
                    self.reads.extend(reads.iter().cloned());
                    Ok(())
                }
                Script::FinishFails => {
                    self.world.exeunit.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            }
        }

        fn finish(&mut self) -> Result<(), StreamError> {
            match self.script {
                Script::FinishFails => Err(StreamError::Other("closed stream".into())),
                _ => Ok(()),
            }
        }

        async fn read_frame(&mut self) -> Result<Option<Vec<u8>>, StreamError> {
            match self.reads.pop_front() {
                Some(Ok(frame)) => Ok(frame),
                Some(Err(e)) => Err(e()),
                None => futures::future::pending().await,
            }
        }

        fn done(&mut self) {}
    }

    fn frame(msg: GsbMessage) -> Read {
        Ok(Some(gsb::encode_message(msg).unwrap()))
    }

    fn lost() -> StreamError {
        StreamError::Other("connection lost".into())
    }

    fn fake(
        world: &Arc<World>,
        script: Option<Script>,
    ) -> impl Future<Output = Result<Fake, String>> {
        let world = world.clone();
        async move {
            match script {
                Some(script) => Ok(Fake {
                    script,
                    reads: VecDeque::new(),
                    world,
                }),
                None => Err("no connection".to_string()),
            }
        }
    }

    /// The old path: the provider's yagna answers "old".
    fn provider(world: &Arc<World>) -> impl FnOnce() -> BusReceiver {
        let world = world.clone();
        move || {
            world.provider.fetch_add(1, Ordering::SeqCst);
            let (mut tx, rx) = bus_mpsc::channel(1);
            tx.try_send(ResponseChunk::Full(b"old".to_vec())).unwrap();
            rx
        }
    }

    /// Runs one call: `script` is `None` when opening fails. Returns where
    /// it went and what the caller got.
    /// The call is counted once, as it went, and before the caller has
    /// seen its end.
    async fn run(world: &Arc<World>, script: Option<Script>) -> (Path, Vec<ResponseChunk>) {
        let (link_tx, link_rx) = mpsc::channel(REPLY_QUEUE);
        let direct = direct(fake(world, script), b"request".to_vec(), link_tx);
        let (tx, rx) = bus_mpsc::channel(16);
        let rx = RefCell::new(rx);
        let got = RefCell::new(Vec::new());
        let take = || {
            while let Ok(Some(chunk)) = rx.borrow_mut().try_next() {
                got.borrow_mut().push(chunk);
            }
        };
        let counted = RefCell::new(Vec::new());
        let count = |path: &Path| {
            take();
            let seen = show(&got.borrow());
            let ended = got
                .borrow()
                .iter()
                .any(|c| matches!(c, ResponseChunk::Full(_)));
            assert!(!ended, "{:?} counted after the caller got {:?}", path, seen);
            counted.borrow_mut().push(format!("{path:?}"));
        };
        let path = call_via(direct, link_rx, tx, "1", provider(world), count).await;
        take();
        assert_eq!(counted.into_inner(), vec![format!("{path:?}")]);
        (path, got.into_inner())
    }

    /// What the net's handler makes of a chunk.
    fn show(got: &[ResponseChunk]) -> Vec<String> {
        got.iter()
            .map(|chunk| match chunk {
                ResponseChunk::Part(d) => format!("part {d:?}"),
                ResponseChunk::Full(d) => match codec::decode_reply(d.clone()) {
                    Ok(d) => format!("full {d:?}"),
                    Err(e) => format!("error {e}"),
                },
            })
            .collect()
    }

    fn is_old(got: &[ResponseChunk]) -> bool {
        matches!(got, [ResponseChunk::Full(d)] if d == b"old")
    }

    /// A call goes to the provider only when the ExeUnit cannot have
    /// dispatched it, and runs at most once.
    #[tokio::test]
    async fn fallback_decision_table() {
        let full = |d: &[u8]| frame(gsb::reply_ok("1", ResponseChunk::Full(d.to_vec())));
        let part = |d: &[u8]| frame(gsb::reply_ok("1", ResponseChunk::Part(d.to_vec())));
        let not_admitted: fn() -> StreamError = || StreamError::Reset(codes::NOT_ADMITTED);
        let busy: fn() -> StreamError = || StreamError::Reset(codes::BUSY);
        let timed_out: fn() -> StreamError = || StreamError::Reset(codes::TIMED_OUT);

        // (case, script, falls back)
        let cases: Vec<(&str, Option<Script>, bool)> = vec![
            ("no stream", None, true),
            ("write failed", Some(Script::WriteFails(lost)), true),
            (
                "write stopped",
                Some(Script::WriteFails(not_admitted)),
                true,
            ),
            (
                "refused NOT_ADMITTED",
                Some(Script::Refuses(not_admitted)),
                true,
            ),
            ("refused BUSY", Some(Script::Refuses(busy)), true),
            ("reset otherwise", Some(Script::Refuses(timed_out)), false),
            ("finish failed", Some(Script::FinishFails), false),
            (
                "lost after dispatch",
                Some(Script::Dispatched(vec![Err(lost)])),
                false,
            ),
            (
                "timed out after dispatch",
                Some(Script::Dispatched(vec![Err(timed_out)])),
                false,
            ),
            (
                "ended without reply",
                Some(Script::Dispatched(vec![Ok(None)])),
                false,
            ),
            (
                "refusal code after a reply",
                Some(Script::Dispatched(vec![part(b"1"), Err(busy)])),
                false,
            ),
            (
                "answered",
                Some(Script::Dispatched(vec![part(b"1"), full(b"2")])),
                false,
            ),
        ];
        for (case, script, falls_back) in cases {
            let world = Arc::new(World::default());
            let (path, got) = run(&world, script).await;
            let (e, p) = (
                world.exeunit.load(Ordering::SeqCst),
                world.provider.load(Ordering::SeqCst),
            );
            assert!(e + p <= 1, "{}: ran {} + {} times", case, e, p);
            if falls_back {
                assert!(matches!(path, Path::Fallback(_)), "{}: {:?}", case, path);
                assert_eq!((e, p), (0, 1), "{case}");
                assert!(is_old(&got), "{}: {:?}", case, show(&got));
                continue;
            }
            assert_eq!(p, 0, "{case}: sent to the provider");
            match case {
                "answered" => {
                    assert_eq!(path, Path::Direct);
                    assert_eq!(show(&got), ["part [49]", "full [50]"]);
                }
                "refusal code after a reply" => {
                    assert_eq!(path, Path::Failed, "{case}");
                    let shown = show(&got);
                    assert_eq!(shown[0], "part [49]");
                    assert!(shown[1].starts_with("error"), "{}: {:?}", case, shown);
                }
                _ => {
                    assert_eq!(path, Path::Failed, "{case}");
                    let shown = show(&got);
                    assert!(
                        matches!(&shown[..], [e] if e.starts_with("error")),
                        "{}: {:?}",
                        case,
                        shown
                    );
                }
            }
        }
    }

    /// A caller that went away ends the direct call at its next reply,
    /// without a fallback.
    #[tokio::test]
    async fn abandoned_call() {
        let world = Arc::new(World::default());
        let part = frame(gsb::reply_ok("1", ResponseChunk::Part(vec![1])));
        let script = Script::Dispatched(vec![part]);
        let (link_tx, link_rx) = mpsc::channel(REPLY_QUEUE);
        let direct = direct(fake(&world, Some(script)), b"request".to_vec(), link_tx);
        let (tx, rx) = bus_mpsc::channel(1);
        drop(rx);
        let counted = std::cell::Cell::new(0);
        let count = |path: &Path| {
            assert_eq!(path, &Path::Abandoned);
            counted.set(counted.get() + 1);
        };
        let path = call_via(direct, link_rx, tx, "1", provider(&world), count).await;
        assert_eq!(path, Path::Abandoned);
        assert_eq!(counted.get(), 1);
        assert_eq!(world.exeunit.load(Ordering::SeqCst), 1);
        assert_eq!(world.provider.load(Ordering::SeqCst), 0);
    }

    /// The error a caller gets for a call cut off on the link is the one
    /// it gets for a failure on the old path.
    #[test]
    fn errors_as_on_the_old_path() {
        let ResponseChunk::Full(data) = error_chunk("1", "lost") else {
            panic!("not a full reply");
        };
        match codec::decode_reply(data) {
            Err(ya_service_bus::Error::GsbFailure(e)) => assert_eq!(e, "lost"),
            other => panic!("{:?}", other),
        }
    }
}
