//! Route selection is local to a call. A prepared stream has no fallback method.
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::convert::TryFrom;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use futures::StreamExt;
use tokio::sync::{Mutex, Notify, OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;
use ya_core_model::{
    net::{
        self,
        local::{
            IrohSession, IrohStatus, PeerTicket, Route, RouteSnapshot, TransportChoice as Choice,
        },
        GsbRemotePing,
    },
    NodeId,
};
use ya_relay_client::{channels::ForwardSender, model::TransportType, Client};
use ya_service_bus::{serialization, ResponseChunk, RpcMessage};

use super::{
    codec,
    service::{self, BusSender, State},
};

type Pair = (NodeId, NodeId);
type Key = (NodeId, NodeId, TransportType);

type UdpSamples = HashMap<(Pair, bool), Instant>;

#[derive(Default, Clone)]
pub(super) struct RouteBook(Rc<RefCell<VecDeque<TrackedRoute>>>, Rc<RefCell<UdpSamples>>);
type TrackedRoute = (RouteSnapshot, Rc<Cell<usize>>);
pub(super) struct Active(Rc<Cell<usize>>);
impl Drop for Active {
    fn drop(&mut self) {
        self.0.set(self.0.get() - 1);
    }
}

impl RouteBook {
    fn record(
        &self,
        pair: Pair,
        channel: &str,
        direction: &str,
        diagnostic: bool,
        decision: Route,
    ) -> Active {
        let mut rows = self.0.borrow_mut();
        let same = rows.iter().position(|(r, _)| {
            (r.local_id, r.node_id) == pair
                && r.channel == channel
                && r.direction == direction
                && r.diagnostic == diagnostic
        });
        let count = same
            .and_then(|i| rows.remove(i))
            .map(|(_, n)| n)
            .unwrap_or_default();
        count.set(count.get() + 1);
        rows.push_front((
            RouteSnapshot {
                local_id: pair.0,
                node_id: pair.1,
                channel: channel.into(),
                direction: direction.into(),
                diagnostic,
                decided_at: chrono::Utc::now().to_rfc3339(),
                active_rpcs: 0,
                current_path: None,
                decision,
            },
            count.clone(),
        ));
        rows.truncate(512);
        Active(count)
    }

    pub fn incoming(
        &self,
        local: NodeId,
        peer: NodeId,
        channel: &str,
        transport: &str,
        path: &str,
    ) -> Active {
        self.record(
            (local, peer),
            channel,
            "incoming",
            false,
            Route {
                transport: transport.into(),
                path: path.into(),
                ..Default::default()
            },
        )
    }

    // UDP pushes can arrive in large bursts. Sample decisions once per second
    // and let the diagnostics command perform the path lookup.
    pub fn sample_udp(&self, pair: Pair, incoming: bool) -> bool {
        let now = Instant::now();
        let mut samples = self.1.borrow_mut();
        let key = (pair, incoming);
        if samples.get(&key).is_some_and(|until| *until > now) {
            return false;
        }
        if samples.len() >= 512 {
            samples.retain(|_, until| *until > now);
            if samples.len() >= 512 {
                return false;
            }
        }
        samples.insert(key, now + Duration::from_secs(1));
        true
    }

    fn clear(&self, peers: &HashSet<NodeId>) {
        self.1
            .borrow_mut()
            .retain(|((_, id), _), _| !peers.contains(id));
        self.0
            .borrow_mut()
            .retain(|(r, _)| !peers.contains(&r.node_id));
    }
}

#[derive(Default)]
struct Admission {
    fifo: Mutex<()>,
    cancelled: Cell<bool>,
    disconnect: Notify,
}

const QUEUED_BYTES: usize = 64 * 1024 * 1024;

struct ChannelQueue {
    routes: RefCell<HashMap<Pair, Rc<Admission>>>,
    bytes: Arc<Semaphore>,
}

impl ChannelQueue {
    fn new() -> Self {
        Self {
            routes: Default::default(),
            bytes: Arc::new(Semaphore::new(QUEUED_BYTES)),
        }
    }

    fn admit(
        &self,
        key: Key,
        max_routes: usize,
        size: usize,
    ) -> Result<(Rc<Admission>, OwnedSemaphorePermit)> {
        let pair = (key.0, key.1);
        let mut routes = self.routes.borrow_mut();
        if routes.len() >= max_routes && !routes.contains_key(&pair) {
            routes.retain(|_, gate| Rc::strong_count(gate) > 1);
            ensure!(routes.len() < max_routes, "too many pending routes");
        }
        let gate = routes.entry(pair).or_default();
        let charge = if key.2 == TransportType::Reliable {
            ensure!(Rc::strong_count(gate) <= 64, "route queue full");
            size
        } else {
            // Account for small datagrams and transfer requests including task overhead.
            size.max(1024)
        };
        let budget = self
            .bytes
            .clone()
            .try_acquire_many_owned(u32::try_from(charge)?)
            .context("network send queue full")?;
        Ok((gate.clone(), budget))
    }
}

struct Queues {
    reliable: ChannelQueue,
    transfer: ChannelQueue,
    udp: ChannelQueue,
}

impl Queues {
    fn new() -> Self {
        Self {
            reliable: ChannelQueue::new(),
            transfer: ChannelQueue::new(),
            udp: ChannelQueue::new(),
        }
    }

    fn channel(&self, channel: TransportType) -> &ChannelQueue {
        match channel {
            TransportType::Reliable => &self.reliable,
            TransportType::Transfer => &self.transfer,
            TransportType::Unreliable => &self.udp,
        }
    }

    fn cancel(&self, peers: &HashSet<NodeId>) {
        for queue in [&self.reliable, &self.transfer, &self.udp] {
            queue.routes.borrow_mut().retain(|(_, id), gate| {
                if peers.contains(id) {
                    gate.cancelled.set(true);
                    gate.disconnect.notify_waiters();
                    false
                } else {
                    true
                }
            });
        }
    }
}

#[derive(Clone)]
pub(super) struct Router {
    pub client: Client,
    pub state: State,
    pub book: RouteBook,
    #[cfg(feature = "iroh")]
    pub iroh: Option<super::iroh::Runtime>,
    queues: Rc<Queues>,
    max_queues: usize,
}

pub(super) struct Frame {
    pub id: String,
    pub bytes: Vec<u8>,
    pub reply: Option<BusSender>,
}

enum Prepared {
    Relay(Box<ForwardSender>),
    #[cfg(feature = "iroh")]
    Iroh(Option<Box<super::iroh::RpcStream>>),
}

pub(super) fn channel_name(channel: TransportType) -> &'static str {
    match channel {
        TransportType::Reliable => "Reliable",
        TransportType::Transfer => "Transfer",
        TransportType::Unreliable => "Unreliable",
    }
}

impl Router {
    pub fn new(
        client: Client,
        state: State,
        #[cfg(feature = "iroh")] iroh: Option<super::iroh::Runtime>,
    ) -> Self {
        let max_queues: usize = 256;
        #[cfg(feature = "iroh")]
        let max_queues = max_queues.max(
            iroh.as_ref()
                .map_or(0, super::iroh::Runtime::outbound_limit),
        );
        Self {
            client,
            max_queues,
            book: state.book.clone(),
            state,
            #[cfg(feature = "iroh")]
            iroh,
            queues: Rc::new(Queues::new()),
        }
    }

    pub async fn status(&self) -> IrohStatus {
        #[cfg(feature = "iroh")]
        if let Some(runtime) = &self.iroh {
            return runtime.status().await;
        }
        let (endpoint, source) = if cfg!(feature = "iroh") {
            ("disabled", net::local::IrohRelaySource::Disabled)
        } else {
            ("not-built", net::local::IrohRelaySource::NotBuilt)
        };
        IrohStatus {
            endpoint: endpoint.into(),
            relay_source: Some(source),
            publication: "none".into(),
            ..Default::default()
        }
    }

    pub fn sessions(&self) -> Vec<IrohSession> {
        #[cfg(feature = "iroh")]
        if let Some(runtime) = &self.iroh {
            return runtime.sessions();
        }
        vec![]
    }

    pub async fn find(&self, _peer: NodeId) -> PeerTicket {
        #[cfg(feature = "iroh")]
        if let Some(runtime) = &self.iroh {
            return runtime.find(_peer).await;
        }
        PeerTicket {
            status: "disabled".into(),
            endpoint_id: None,
            relay_urls: vec![],
        }
    }

    pub async fn routes(&self, peer: Option<NodeId>) -> Vec<RouteSnapshot> {
        let mut rows = self
            .book
            .0
            .borrow()
            .iter()
            .filter(|(r, _)| peer.is_none_or(|id| id == r.node_id))
            .map(|(r, count)| {
                let mut row = r.clone();
                row.active_rpcs = count.get();
                row
            })
            .collect::<Vec<_>>();
        let sessions = self.sessions();
        let connected: HashSet<_> = self
            .client
            .connected_nodes()
            .await
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        for row in &mut rows {
            if row.decision.transport == "iroh" {
                row.current_path = sessions
                    .iter()
                    .find(|s| {
                        !s.draining
                            && s.local_ids.contains(&row.local_id)
                            && s.remote_ids.contains(&row.node_id)
                    })
                    .map(|s| s.path.clone());
            } else if row.decision.transport == "ya-relay" && connected.contains(&row.node_id) {
                row.current_path = Some(self.relay_path(row.node_id).await.into());
            }
        }
        rows
    }

    // Only sample a node with evidence of a live route. is_p2p also returns
    // false for an unknown peer.
    async fn relay_path(&self, peer: NodeId) -> &'static str {
        if self.client.is_p2p(peer).await {
            "direct"
        } else {
            "relay"
        }
    }

    pub async fn disconnect(&self, peer: NodeId) -> Result<()> {
        ensure!(
            peer != NodeId::default() && !self.state.is_local(peer),
            "expected a remote peer"
        );
        #[cfg(feature = "iroh")]
        let peers = self
            .iroh
            .as_ref()
            .map(|r| r.disconnect(peer))
            .unwrap_or_else(|| HashSet::from([peer]));
        #[cfg(not(feature = "iroh"))]
        let peers = HashSet::from([peer]);
        self.queues.cancel(&peers);
        self.book.clear(&peers);
        self.state.cancel_requests(&peers);
        // The relay client also cancels initialization for a pending session.
        let mut result = Ok(());
        for id in peers {
            if let Err(err) = self.client.disconnect(id).await {
                result = Err(err.into());
            }
        }
        result
    }

    async fn prepare(
        &self,
        key: Key,
        choice: Choice,
        diagnostic: bool,
        frame: Option<&Frame>,
    ) -> Result<(Route, Prepared)> {
        let start = Instant::now();
        let (caller, peer, channel) = key;
        let mut route = Route::default();
        if choice != Choice::YaRelay && channel == TransportType::Reliable {
            #[cfg(feature = "iroh")]
            let reason = if let Some(runtime) = &self.iroh {
                if frame.is_some_and(|f| f.bytes.len() > super::iroh::MAX_FRAME) {
                    "oversized-request"
                } else {
                    match runtime
                        .prepare(
                            (caller, peer),
                            frame.map(|f| f.bytes.len()),
                            choice == Choice::Auto,
                        )
                        .await
                    {
                        Ok((path, reused, stream)) => {
                            route.transport = "iroh".into();
                            route.path = path.into();
                            route.reused = reused;
                            route.setup_ms = if reused {
                                0.0
                            } else {
                                start.elapsed().as_secs_f64() * 1000.0
                            };
                            return Ok((route, Prepared::Iroh(stream.map(Box::new))));
                        }
                        Err(reason) => reason,
                    }
                }
            } else {
                "disabled"
            };
            #[cfg(not(feature = "iroh"))]
            let reason = {
                let _ = (caller, frame);
                "not-built"
            };
            ensure!(choice != Choice::Iroh, "Iroh {reason}");
            metrics::counter!("net.iroh.fallback",1,"reason"=>reason);
            route.fallback_reason = Some(reason.into());
        } else if channel != TransportType::Reliable {
            route.fallback_reason = Some("channel-policy".into());
        }
        route.transport = "ya-relay".into();
        // Do not enumerate every peer on the UDP, Transfer or Reliable data path.
        route.reused = diagnostic
            && self
                .client
                .connected_nodes()
                .await
                .iter()
                .any(|(id, _)| *id == peer);
        let mut sender = self
            .state
            .forward_sink(self.client.clone(), peer, channel)
            .await?;
        if diagnostic {
            sender.connect().await?;
            route.path = self.relay_path(peer).await.into();
        } else {
            route.path = "unknown".into();
        }
        route.setup_ms = if route.reused && route.fallback_reason.is_none() {
            0.0
        } else {
            start.elapsed().as_secs_f64() * 1000.0
        };
        Ok((route, Prepared::Relay(Box::new(sender))))
    }

    // Reserve capacity synchronously, before the GSB handler spawns the send task.
    pub fn route(
        &self,
        key: Key,
        choice: Choice,
        diagnostic: bool,
        frame: Option<Frame>,
    ) -> impl std::future::Future<Output = Result<Route>> + 'static {
        let size = frame.as_ref().map_or(0, |f| f.bytes.len());
        let admitted = self
            .queues
            .channel(key.2)
            .admit(key, self.max_queues, size)
            .map(|(gate, budget)| (gate, budget, frame));
        let router = self.clone();
        async move {
            let (gate, budget, frame) = admitted?;
            router
                .send(gate, key, choice, diagnostic, frame, budget)
                .await
        }
    }

    async fn send(
        &self,
        gate: Rc<Admission>,
        key: Key,
        choice: Choice,
        diagnostic: bool,
        frame: Option<Frame>,
        _budget: OwnedSemaphorePermit,
    ) -> Result<Route> {
        let udp = key.2 == TransportType::Unreliable;
        let turn = if udp {
            None
        } else {
            Some(gate.fifo.lock().await)
        };
        ensure!(!gate.cancelled.get(), "peer disconnected");
        let (mut route, prepared) = tokio::select! {
            _ = gate.disconnect.notified() => bail!("peer disconnected"),
            result = timeout(Duration::from_secs(10), self.prepare(key, choice, diagnostic, frame.as_ref())) =>
                result.context("route timeout")??,
        };
        ensure!(!gate.cancelled.get(), "peer disconnected");
        let (local, peer, channel) = key;
        // A UDP push has no pending reply. Skip the route book entirely
        // between samples and never query is_p2p on this packet path.
        if udp && !diagnostic && frame.as_ref().is_some_and(|f| f.reply.is_none()) {
            let mut sender = match prepared {
                Prepared::Relay(sender) => sender,
                #[cfg(feature = "iroh")]
                Prepared::Iroh(_) => bail!("unexpected UDP transport"),
            };
            let packet = frame.context("missing datagram")?;
            sender
                .send(packet.bytes.into())
                .await
                .map_err(|e| anyhow::anyhow!("relay send failed: {e}"))?;
            if self.book.sample_udp((local, peer), false) {
                self.book.record(
                    (local, peer),
                    channel_name(channel),
                    "outgoing",
                    false,
                    route.clone(),
                );
            }
            return Ok(route);
        }
        let active = self.book.record(
            (local, peer),
            channel_name(channel),
            "outgoing",
            diagnostic,
            route.clone(),
        );
        metrics::counter!("net.route.selected",1,"transport"=>route.transport.clone());
        let Some(frame) = frame else {
            return Ok(route);
        };
        ensure!(
            !frame.reply.as_ref().is_some_and(BusSender::is_closed),
            "cancelled"
        );
        match prepared {
            Prepared::Relay(mut sender) => {
                if let Some(tx) = frame.reply {
                    self.state.register(&frame.id, local, peer, tx, active)?;
                }
                if let Err(e) = sender.send(frame.bytes.into()).await {
                    self.state.remove_request(&frame.id);
                    bail!("relay send failed: {e}");
                }
                if !udp && !diagnostic && !gate.cancelled.get() {
                    route.path = self.relay_path(peer).await.into();
                    // The per-route lock still protects this decision. The completed
                    // send is evidence of a live path even for a cached sender.
                    if let Some((row, _)) = self.book.0.borrow_mut().iter_mut().find(|(r, _)| {
                        (r.local_id, r.node_id) == (local, peer)
                            && r.channel == channel_name(channel)
                            && r.direction == "outgoing"
                            && !r.diagnostic
                    }) {
                        row.decision.path.clone_from(&route.path);
                    }
                }
            }
            #[cfg(feature = "iroh")]
            Prepared::Iroh(stream) => {
                let stream = *stream.context("missing request stream")?;
                // Release admission before waiting for a response. Never replay a submitted frame.
                drop(turn);
                tokio::task::spawn_local(async move {
                    let _active = active;
                    let reply = frame.reply.clone();
                    let cancelled = async {
                        match &reply {
                            Some(tx) => tx.closed().await,
                            None => std::future::pending::<()>().await,
                        }
                    };
                    let result = tokio::select! {
                        biased;
                        result=stream.submit(frame.bytes,Some(_budget),&frame.id,frame.reply)=>result,
                        _=cancelled=>return,
                    };
                    if result.is_err() {
                        metrics::counter!("net.iroh.uncertain_delivery", 1);
                        if let Some(tx) = reply {
                            service::handler_reply_service_err(
                                frame.id,
                                "Iroh stream failed after submission",
                                tx,
                            );
                        }
                    }
                });
                return Ok(route);
            }
        }
        drop(turn);
        Ok(route)
    }

    pub async fn reliable_ping(
        &self,
        node: NodeId,
        choice: Choice,
        route: &mut Route,
    ) -> Result<()> {
        let me = self.client.node_id();
        if self.state.is_local(node) {
            ensure!(
                choice == Choice::Auto,
                "cannot force a transport for local delivery"
            );
            route.transport = "local".into();
            route.path = "local".into();
            use ya_service_bus::RpcEndpoint;
            ya_service_bus::typed::service(net::DIAGNOSTIC)
                .send(GsbRemotePing {})
                .await??;
            return Ok(());
        }
        let id = service::gen_id().to_string();
        let address = format!(
            "{}{}/{}",
            net::net_service(node),
            &net::DIAGNOSTIC[net::PUBLIC_PREFIX.len()..],
            GsbRemotePing::ID
        );
        let bytes = codec::encode_request(
            me,
            address,
            id.clone(),
            serialization::to_vec(&GsbRemotePing {})?,
            false,
        )?;
        let (tx, mut rx) = service::bus_channel();
        let frame = Frame {
            id,
            bytes,
            reply: Some(tx),
        };
        *route = self
            .route(
                (me, node, TransportType::Reliable),
                choice,
                true,
                Some(frame),
            )
            .await?;
        let Some(ResponseChunk::Full(data)) = rx.next().await else {
            bail!("missing diagnostic response");
        };
        let _: GsbRemotePing = serialization::from_slice::<
            Result<GsbRemotePing, net::GenericNetError>,
        >(&codec::decode_reply(data)?)??;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn udp_and_transfer_bursts_leave_reliable_capacity_available() {
        let queues = Queues::new();
        let local = NodeId::from([1; 20]);
        let peer = NodeId::from([2; 20]);
        for channel in [TransportType::Unreliable, TransportType::Transfer] {
            let queue = queues.channel(channel);
            let held: Vec<_> = (0..128)
                .map(|_| queue.admit((local, peer, channel), 1, 100).unwrap())
                .collect();
            assert_eq!(queue.bytes.available_permits(), QUEUED_BYTES - 128 * 1024);
            drop(held);
        }
        let _full = queues
            .transfer
            .admit((local, peer, TransportType::Transfer), 1, QUEUED_BYTES)
            .unwrap();
        assert!(queues
            .transfer
            .admit((local, peer, TransportType::Transfer), 1, 1)
            .is_err());
        let key = (local, peer, TransportType::Reliable);
        let held: Vec<_> = (0..64)
            .map(|_| queues.reliable.admit(key, 1, 32).unwrap())
            .collect();
        assert!(queues.reliable.admit(key, 1, 32).is_err());
        queues.cancel(&HashSet::from([peer]));
        assert!(held[0].0.cancelled.get());
        assert!(queues.reliable.admit(key, 1, 32).is_ok());
        let book = RouteBook::default();
        assert!(book.sample_udp((local, peer), true));
        assert!(!book.sample_udp((local, peer), true));
        assert!(book.sample_udp((local, peer), false));
    }

    #[test]
    fn diagnostic_does_not_replace_normal_decision() {
        let book = RouteBook::default();
        let pair = (NodeId::from([1; 20]), NodeId::from([2; 20]));
        let first = book.record(pair, "Reliable", "outgoing", false, Route::default());
        let second = book.record(pair, "Reliable", "outgoing", false, Route::default());
        drop(book.record(pair, "Reliable", "outgoing", true, Route::default()));
        assert_eq!(book.0.borrow().len(), 2);
        assert_eq!(book.0.borrow()[1].1.get(), 2);
        drop((first, second));
        assert_eq!(book.0.borrow()[1].1.get(), 0);
    }
}
