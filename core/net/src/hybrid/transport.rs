//! Route selection is local to a call. A prepared stream has no fallback method.
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use futures::{channel::mpsc, StreamExt};
use tokio::sync::Mutex;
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

#[derive(Default, Clone)]
pub(super) struct RouteBook(Rc<RefCell<VecDeque<TrackedRoute>>>);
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

    fn clear(&self, peers: &HashSet<NodeId>) {
        self.0
            .borrow_mut()
            .retain(|(r, _)| !peers.contains(&r.node_id));
    }
}

#[derive(Default)]
struct Admission {
    fifo: Mutex<()>,
    cancelled: Cell<bool>,
}

#[derive(Clone)]
pub(super) struct Router {
    pub client: Client,
    pub state: State,
    pub book: RouteBook,
    #[cfg(feature = "iroh")]
    pub iroh: Option<super::iroh::Runtime>,
    queues: Rc<RefCell<HashMap<Key, Rc<Admission>>>>,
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

fn channel_name(channel: TransportType) -> &'static str {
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
        Self {
            client,
            book: state.book.clone(),
            state,
            #[cfg(feature = "iroh")]
            iroh,
            queues: Default::default(),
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
        let connected = self.client.connected_nodes().await;
        for row in &mut rows {
            if row.decision.transport == "iroh" {
                row.current_path = sessions
                    .iter()
                    .find(|s| s.local_id == row.local_id && s.node_id == row.node_id)
                    .map(|s| s.path.clone());
            } else if row.decision.transport == "ya-relay"
                && connected.iter().any(|(id, _)| *id == row.node_id)
            {
                row.current_path = Some(self.relay_path(row.node_id).await.into());
            }
        }
        rows
    }

    async fn relay_path(&self, peer: NodeId) -> &'static str {
        if self.client.is_p2p(peer).await {
            "direct"
        } else if self
            .client
            .connected_nodes()
            .await
            .iter()
            .any(|(id, _)| *id == peer)
        {
            "relay"
        } else {
            "unknown"
        }
    }

    pub async fn disconnect(&self, peer: NodeId) -> Result<()> {
        #[cfg(feature = "iroh")]
        let peers = self
            .iroh
            .as_ref()
            .map(|r| r.disconnect(peer))
            .unwrap_or_else(|| HashSet::from([peer]));
        #[cfg(not(feature = "iroh"))]
        let peers = HashSet::from([peer]);
        self.queues.borrow_mut().retain(|(_, id, _), gate| {
            if peers.contains(id) {
                gate.cancelled.set(true);
                false
            } else {
                true
            }
        });
        self.book.clear(&peers);
        self.state.cancel_requests(&peers);
        let connected = self.client.connected_nodes().await;
        for id in peers {
            if connected.iter().any(|(node, _)| *node == id) {
                self.client.disconnect(id).await?;
            }
        }
        Ok(())
    }

    fn queue(&self, key: Key) -> Result<Rc<Admission>> {
        let mut queues = self.queues.borrow_mut();
        queues.retain(|_, g| Rc::strong_count(g) > 1);
        ensure!(
            queues.len() < 256 || queues.contains_key(&key),
            "too many pending routes"
        );
        let gate = queues.entry(key).or_default();
        ensure!(Rc::strong_count(gate) <= 64, "route queue full");
        Ok(gate.clone())
    }

    async fn prepare(
        &self,
        key: Key,
        choice: Choice,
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
                    match runtime.prepare((caller, peer), frame.is_some()).await {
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
                let _ = caller;
                "not-built"
            };
            ensure!(choice != Choice::Iroh, "Iroh {reason}");
            metrics::counter!("net.iroh.fallback",1,"reason"=>reason);
            route.fallback_reason = Some(reason.into());
        } else if channel != TransportType::Reliable {
            route.fallback_reason = Some("channel-policy".into());
        }
        route.transport = "ya-relay".into();
        route.reused = self
            .client
            .connected_nodes()
            .await
            .iter()
            .any(|(id, _)| *id == peer);
        let mut sender = self
            .state
            .forward_sink(self.client.clone(), peer, channel)
            .await?;
        if frame.is_none() {
            sender.connect().await?;
        }
        route.path = self.relay_path(peer).await.into();
        route.setup_ms = if route.reused && route.fallback_reason.is_none() {
            0.0
        } else {
            start.elapsed().as_secs_f64() * 1000.0
        };
        Ok((route, Prepared::Relay(Box::new(sender))))
    }

    pub async fn route(
        &self,
        key: Key,
        choice: Choice,
        diagnostic: bool,
        frame: Option<Frame>,
    ) -> Result<Route> {
        let gate = self.queue(key)?;
        let turn = gate.fifo.lock().await;
        ensure!(!gate.cancelled.get(), "peer disconnected");
        let (route, prepared) = timeout(
            Duration::from_secs(10),
            self.prepare(key, choice, frame.as_ref()),
        )
        .await
        .context("route timeout")??;
        ensure!(!gate.cancelled.get(), "peer disconnected");
        let (local, peer, channel) = key;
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
                        if let Some(tx) = &reply {
                            while !tx.is_closed() {
                                tokio::time::sleep(Duration::from_millis(100)).await;
                            }
                        } else {
                            std::future::pending::<()>().await;
                        }
                    };
                    let result = tokio::select! {
                        result=stream.submit(&frame.bytes,&frame.id,frame.reply)=>result,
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
        let (tx, mut rx) = mpsc::channel(1);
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
