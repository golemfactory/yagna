use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::rc::Rc;
use std::time::{Duration, Instant};

use ::iroh::{
    endpoint::{presets, Connection, IncomingAddr, QuicTransportConfig},
    Endpoint, EndpointAddr, EndpointId, RelayMap, RelayMode, Watcher,
};
use anyhow::{ensure, Result};
use tokio::sync::{watch, Mutex, OwnedSemaphorePermit};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use ya_core_model::{
    identity,
    net::local::{IrohSession, IrohStatus, PeerTicket},
    NodeId,
};
use ya_relay_client::Client;
use ya_service_bus::{typed, RpcEndpoint};

use super::super::{crypto::IdentityCryptoProvider, service::State, transport::RouteBook};
use super::{
    auth,
    delegation::{now, Local, Stamp},
    pool::{Budget, Pair, Pool, Settings},
    rpc::{self, Session},
    tickets, RelayDiscovery, LOOKUP_TIMEOUT,
};

const HANDSHAKE: Duration = Duration::from_secs(5);
// Reserve time for relay fallback within short application deadlines.
const AUTO_SETUP: Duration = Duration::from_secs(2);

#[derive(Default)]
struct Pending {
    active: HashSet<EndpointId>,
    cooldown: HashMap<EndpointId, Instant>,
}

impl Pending {
    fn start(&mut self, peer: EndpointId, now: Instant) -> bool {
        self.cooldown.retain(|_, until| *until > now);
        !self.cooldown.contains_key(&peer) && self.active.insert(peer)
    }

    fn finish(&mut self, peer: EndpointId, failed: bool, limit: usize) {
        self.active.remove(&peer);
        if !failed {
            return;
        }
        if self.cooldown.len() >= limit {
            if let Some((&oldest, _)) = self.cooldown.iter().min_by_key(|(_, until)| **until) {
                self.cooldown.remove(&oldest);
            }
        }
        self.cooldown.insert(peer, Instant::now() + HANDSHAKE);
    }
}

struct DialFailure {
    retry: Instant,
    attempts: u32,
    reason: &'static str,
}

#[derive(Default)]
struct Failures(HashMap<NodeId, DialFailure>);

impl Failures {
    fn check(&self, id: NodeId) -> Result<(), &'static str> {
        if let Some(f) = self.0.get(&id).filter(|f| f.retry > Instant::now()) {
            metrics::counter!("net.iroh.backoff", 1);
            return Err(f.reason);
        }
        Ok(())
    }

    fn record(&mut self, peer: NodeId, reason: &'static str, limit: usize) {
        let now = Instant::now();
        let attempts = self
            .0
            .get(&peer)
            .filter(|f| now.saturating_duration_since(f.retry) < Duration::from_secs(60))
            .map_or(1, |f| (f.attempts + 1).min(5));
        if self.0.len() >= limit && !self.0.contains_key(&peer) {
            // Evict the earliest retry, always preferring an expired entry.
            if let Some((&oldest, _)) = self.0.iter().min_by_key(|(_, f)| f.retry) {
                self.0.remove(&oldest);
            }
        }
        let wait = Duration::from_secs(1 << attempts)
            + Duration::from_millis(rand::random::<u64>() % 1000);
        self.0.insert(
            peer,
            DialFailure {
                retry: now + wait,
                attempts,
                reason,
            },
        );
    }
}

type DialGate = Rc<Mutex<Option<&'static str>>>;

#[derive(Clone)]
pub(crate) struct Runtime(Rc<Inner>);

struct Inner {
    client: Client,
    server: SocketAddr,
    crypto: IdentityCryptoProvider,
    state: State,
    book: RouteBook,
    relays: RelayDiscovery,
    status: RefCell<IrohStatus>,
    ack: RefCell<Option<(String, Instant)>>,
    retry: Cell<Option<Instant>>,
    endpoint: RefCell<Option<Endpoint>>,
    ids: RefCell<HashSet<NodeId>>,
    local: RefCell<Option<Rc<Local>>>,
    generation: Cell<u64>,
    changed: watch::Sender<u64>,
    stopped: Cell<bool>,
    worker: RefCell<Option<JoinHandle<()>>>,
    lookup: tickets::Cache,
    sessions: RefCell<Pool>,
    failed: RefCell<Failures>,
    disconnected: RefCell<HashMap<NodeId, Instant>>,
    pending: RefCell<Pending>,
    dialing: RefCell<HashMap<EndpointId, DialGate>>,
    settings: Settings,
    inbound: Budget,
    outbound: Budget,
    buffers: rpc::Buffers,
}

impl Runtime {
    pub fn new(
        client: Client,
        server: SocketAddr,
        crypto: IdentityCryptoProvider,
        state: State,
        book: RouteBook,
        relays: RelayDiscovery,
    ) -> Self {
        let settings = Settings::from_env();
        Self(Rc::new(Inner {
            client,
            server,
            crypto,
            state,
            book,
            relays,
            status: RefCell::new(IrohStatus {
                endpoint: "starting".into(),
                publication: "none".into(),
                ..Default::default()
            }),
            ack: Default::default(),
            retry: Default::default(),
            endpoint: Default::default(),
            ids: Default::default(),
            local: Default::default(),
            generation: Cell::new(0),
            changed: watch::channel(0).0,
            stopped: Cell::new(false),
            worker: Default::default(),
            lookup: tickets::Cache::new(settings.outbound.max),
            sessions: Default::default(),
            failed: Default::default(),
            disconnected: Default::default(),
            pending: Default::default(),
            dialing: Default::default(),
            inbound: Budget::new(settings.inbound),
            outbound: Budget::new(settings.outbound),
            settings,
            buffers: rpc::Buffers::new(rpc::BUFFER_BYTES),
        }))
    }

    pub fn start(&self, subscribed: bool) {
        if !subscribed {
            self.degraded("identity-events");
            return;
        }
        let this = self.clone();
        let task = tokio::task::spawn_local(async move {
            this.run().await;
        });
        self.0.worker.replace(Some(task));
    }

    fn degraded(&self, reason: &str) {
        let mut status = self.0.status.borrow_mut();
        status.endpoint = "degraded".into();
        status.last_error = Some(reason.into());
    }

    pub fn identity_changed(&self) {
        self.0.ids.borrow_mut().clear();
        self.invalidate();
        self.0.changed.send_modify(|g| *g += 1);
    }

    fn invalidate(&self) {
        let inner = &self.0;
        inner.generation.set(inner.generation.get() + 1);
        inner.lookup.clear();
        inner.local.take();
        inner.failed.take();
        inner.pending.take();
        inner.retry.set(None);
        inner.dialing.borrow_mut().clear();
        inner.ack.take();
        inner.sessions.borrow_mut().close_all();
    }

    pub async fn shutdown(&self) {
        self.0.stopped.set(true);
        self.identity_changed();
        let task = self.0.worker.take();
        if let Some(mut task) = task {
            if timeout(Duration::from_secs(12), &mut task).await.is_err() {
                task.abort();
            }
        }
    }

    async fn relay_session(&self) -> Option<String> {
        self.0
            .client
            .sessions()
            .await
            .into_iter()
            .find(|s| s.remote == self.0.server)
            .map(|s| s.id.to_string())
    }

    pub fn outbound_limit(&self) -> usize {
        self.0.settings.outbound.max
    }

    pub async fn status(&self) -> IrohStatus {
        let current = self.relay_session().await;
        let mut status = self.0.status.borrow().clone();
        let pool = self.0.relays.status();
        status.relay_source = Some(pool.relay_source);
        status.relay_urls = pool.relay_urls;
        if status.publication == "acknowledged" {
            if let Some((_, time)) = self
                .0
                .ack
                .borrow()
                .as_ref()
                .filter(|(id, _)| Some(id) == current.as_ref())
            {
                status.acknowledgement_age_ms = Some(time.elapsed().as_millis() as u64);
            } else {
                status.publication = "pending".into();
                status.acknowledged_at = None;
            }
        }
        status.retry_after_ms = self
            .0
            .retry
            .get()
            .map(|t| t.saturating_duration_since(Instant::now()).as_millis() as u64);
        let mut inbound = self.0.inbound.status();
        let mut outbound = self.0.outbound.status();
        status.active_streams = 0;
        for session in self.0.sessions.borrow().iter() {
            if session.conn.close_reason().is_some() {
                continue;
            }
            let side = if session.initiated {
                &mut outbound
            } else {
                &mut inbound
            };
            side.connections += 1;
            side.draining += usize::from(session.draining.get());
            status.active_streams += session.active();
        }
        status.connections = inbound.connections + outbound.connections;
        status.inbound = Some(inbound);
        status.outbound = Some(outbound);
        status
    }

    pub fn sessions(&self) -> Vec<IrohSession> {
        let mut rows: Vec<_> = self
            .0
            .sessions
            .borrow()
            .iter()
            .filter(|s| s.conn.close_reason().is_none())
            .map(|s| s.snapshot())
            .collect();
        rows.sort_by(|a, b| {
            (
                a.node_id.into_array(),
                &a.endpoint_id,
                &a.direction,
                a.draining,
                a.age_ms,
            )
                .cmp(&(
                    b.node_id.into_array(),
                    &b.endpoint_id,
                    &b.direction,
                    b.draining,
                    b.age_ms,
                ))
        });
        rows
    }

    pub async fn find(&self, peer: NodeId) -> PeerTicket {
        let hint = self
            .0
            .lookup
            .lookup(&self.0.client, &self.0.relays, peer)
            .await;
        tickets::describe(hint)
    }

    async fn refresh_ids(&self) -> Result<()> {
        let ids = typed::service(identity::BUS_ID)
            .send(identity::List {})
            .await??;
        let unlocked: HashSet<_> = ids
            .iter()
            .filter(|i| !i.deleted && !i.is_locked)
            .map(|i| i.node_id)
            .collect();
        ensure!(
            unlocked.contains(&self.0.client.node_id()),
            "locked default"
        );
        self.0
            .state
            .update_ids(ids.into_iter().filter(|i| !i.deleted).map(|i| i.node_id));
        self.0.ids.replace(unlocked);
        Ok(())
    }

    async fn issue(&self, endpoint: EndpointId) -> Result<()> {
        let ids = self.0.ids.borrow().iter().copied().collect::<Vec<_>>();
        let generation = self.0.generation.get();
        let local = timeout(
            HANDSHAKE,
            Local::issue(&self.0.crypto, endpoint, &ids, now()),
        )
        .await??;
        ensure!(
            self.allowed(generation, local.party.stamp.default),
            "identity changed"
        );
        self.0.local.replace(Some(Rc::new(local)));
        Ok(())
    }

    async fn run(&self) {
        let inner = &self.0;
        let mut pools = inner.relays.0.clone();
        let mut changed = inner.changed.subscribe();
        let mut delay = 1;
        while !inner.stopped.get() {
            let map = pools.borrow_and_update().map.clone();
            changed.borrow_and_update();
            let online = async {
                if map.is_empty() {
                    return std::future::pending::<()>().await;
                }
                if !matches!(
                    timeout(LOOKUP_TIMEOUT, self.refresh_ids()).await,
                    Ok(Ok(()))
                ) {
                    self.degraded("identity-unavailable");
                    return;
                }
                let config = QuicTransportConfig::builder()
                    .max_concurrent_bidi_streams(1u32.into())
                    .max_concurrent_uni_streams(1u32.into())
                    .datagram_receive_buffer_size(None)
                    .datagram_send_buffer_size(0)
                    .stream_receive_window((1024u32 * 1024).into())
                    .receive_window((4u32 * 1024 * 1024).into())
                    .send_window(4 * 1024 * 1024)
                    .build();
                let bind = Endpoint::builder(presets::Minimal)
                    .clear_ip_transports()
                    .keylog(false)
                    .transport_config(config)
                    .relay_mode(RelayMode::Custom(map.clone()))
                    .alpns(vec![auth::ALPN.to_vec()])
                    .bind();
                let Ok(Ok(ep)) = timeout(Duration::from_secs(10), bind).await else {
                    self.degraded("bind");
                    return;
                };
                // The supervisor owns cleanup even if issuing credentials fails
                // or an identity event cancels the issue future.
                inner.endpoint.replace(Some(ep.clone()));
                if self.issue(ep.id()).await.is_err() {
                    self.degraded("delegation");
                    return;
                }
                {
                    let mut status = inner.status.borrow_mut();
                    status.endpoint_id = Some(ep.id().to_string());
                    status.endpoint = "starting".into();
                    status.last_error = None;
                }
                delay = 1;
                // Start accepting before the first registration can be acknowledged.
                tokio::select! {
                    _=self.listen(&ep)=>{},
                    _=self.maintain_pool()=>{},
                    _=self.publish_loop(&ep,&map)=>{},
                }
                self.degraded("endpoint-closed");
            };
            let retry = tokio::select! {
                _=changed.changed()=>false,
                Ok(())=pools.changed()=>false,
                _=online=>true,
            };
            self.invalidate();
            let endpoint = inner.endpoint.take();
            if let Some(ep) = endpoint {
                self.withdraw().await;
                let _ = timeout(LOOKUP_TIMEOUT, ep.close()).await;
                inner.status.borrow_mut().endpoint_id = None;
            }
            if retry && !inner.stopped.get() {
                let wait = Duration::from_millis(delay * 1000 + rand::random::<u64>() % 1000);
                inner.retry.set(Some(Instant::now() + wait));
                tokio::select! {_=sleep(wait)=>{},_=changed.changed()=>{},Ok(())=pools.changed()=>{}}
                inner.retry.set(None);
                delay = (delay * 2).min(60);
            }
        }
    }

    async fn withdraw(&self) {
        self.0.ack.take();
        self.0.retry.set(None);
        let current = self.0.client.local_alternative_addresses();
        let size = current.len();
        let retained = tickets::update(current, None);
        let result = if retained.len() != size {
            match timeout(
                LOOKUP_TIMEOUT,
                self.0.client.set_alternative_addresses(retained),
            )
            .await
            {
                Ok(Ok(true)) => "withdrawn",
                Ok(Ok(false)) => "unsupported",
                _ => "failed",
            }
        } else {
            "none"
        };
        let mut status = self.0.status.borrow_mut();
        status.acknowledged_at = None;
        status.advertised_relays.clear();
        status.publication = result.into();
    }

    async fn register(&self, addr: &EndpointAddr, ticket: Vec<u8>, proof: Vec<u8>) -> Duration {
        let before = self.relay_session().await;
        self.0.ack.take();
        {
            let mut s = self.0.status.borrow_mut();
            s.endpoint = "ready".into();
            s.advertised_relays = addr.relay_urls().map(ToString::to_string).collect();
            s.publication = "pending".into();
            s.acknowledged_at = None;
        }
        let result = timeout(
            LOOKUP_TIMEOUT,
            self.0.client.set_alternative_addresses(tickets::update(
                self.0.client.local_alternative_addresses(),
                Some((ticket, proof)),
            )),
        )
        .await;
        let after = self.relay_session().await;
        let mut status = self.0.status.borrow_mut();
        status.last_error = None;
        status.publication = match (result, after) {
            (Ok(Ok(true)), Some(id)) if before.as_ref() == Some(&id) => {
                self.0.ack.replace(Some((id, Instant::now())));
                status.acknowledged_at = Some(chrono::Utc::now().to_rfc3339());
                metrics::counter!("net.iroh.publication_ack", 1);
                "acknowledged"
            }
            (Ok(Ok(true)), _) => "pending",
            (Ok(Ok(false)), _) => "unsupported",
            _ => {
                status.last_error = Some("publication".into());
                metrics::counter!("net.iroh.publication_error", 1);
                "failed"
            }
        }
        .into();
        Duration::from_secs(
            if matches!(status.publication.as_str(), "unsupported" | "acknowledged") {
                120 + rand::random::<u64>() % 30
            } else {
                5
            },
        )
    }

    async fn publish_loop(&self, ep: &Endpoint, map: &RelayMap) {
        let mut watcher = ep.watch_addr();
        let mut previous = None;
        let mut next = Instant::now();
        let mut last_attempt = None;
        let mut offline = Instant::now();
        let mut maintenance = Instant::now();
        loop {
            if Instant::now() >= maintenance {
                self.0.lookup.history.expire(now());
                let renew = self
                    .0
                    .local
                    .borrow()
                    .as_ref()
                    .is_some_and(|l| l.renew(now()));
                if renew && self.issue(ep.id()).await.is_err() {
                    metrics::counter!("net.iroh.delegation_renewal_failed", 1);
                }
                maintenance = Instant::now() + Duration::from_secs(60);
            }
            let Some(local) = self.0.local.borrow().clone() else {
                return;
            };
            if !local.party.stamp.valid(now()) {
                return;
            }
            let addr = watcher.get();
            let desired = tickets::approved(&addr, map)
                .and_then(|a| tickets::publication(&a, map).map(|b| (a, b, local.publication())));
            let current = self.relay_session().await;
            let lost = self
                .0
                .ack
                .borrow()
                .as_ref()
                .is_some_and(|(id, _)| Some(id) != current.as_ref());
            if lost {
                self.0.ack.take();
                next = Instant::now();
            }
            if desired != previous || Instant::now() >= next {
                if let Some((addr, bytes, proof)) = &desired {
                    if let Some(at) = last_attempt {
                        tokio::time::sleep_until(at).await;
                        if watcher.update() {
                            continue;
                        }
                    }
                    last_attempt = Some(tokio::time::Instant::now() + Duration::from_secs(1));
                    next = Instant::now() + self.register(addr, bytes.clone(), proof.clone()).await;
                    self.0
                        .retry
                        .set(self.0.ack.borrow().is_none().then_some(next));
                    offline = Instant::now();
                } else {
                    if previous.is_some() || self.0.status.borrow().publication == "failed" {
                        self.withdraw().await;
                    }
                    if offline.elapsed() > Duration::from_secs(10) {
                        self.degraded("no-home-relay");
                    } else {
                        self.0.status.borrow_mut().endpoint = "starting".into();
                    }
                    next = Instant::now() + Duration::from_secs(5);
                }
                previous = desired;
            }
            tokio::select! {
                result=watcher.updated()=>{if result.is_err(){break;}},
                _=sleep(Duration::from_secs(2))=>{},
            }
        }
    }

    fn allowed(&self, generation: u64, node: NodeId) -> bool {
        self.0.generation.get() == generation && self.0.ids.borrow().contains(&node)
    }

    fn disconnected(&self, peer: NodeId, start: Instant) -> bool {
        self.0
            .disconnected
            .borrow()
            .get(&peer)
            .is_some_and(|t| *t >= start)
    }

    pub fn disconnect(&self, peer: NodeId) -> HashSet<NodeId> {
        let peers = self.0.sessions.borrow_mut().disconnect(peer);
        let mut cancelled = self.0.disconnected.borrow_mut();
        cancelled.retain(|_, t| t.elapsed() < Duration::from_secs(15));
        for id in &peers {
            cancelled.insert(*id, Instant::now());
            self.0.lookup.forget(*id);
            self.0.failed.borrow_mut().0.remove(id);
        }
        peers
    }

    async fn maintain_pool(&self) {
        loop {
            sleep(self.0.settings.sweep).await;
            self.0
                .sessions
                .borrow_mut()
                .sweep(&self.0.settings, Instant::now());
        }
    }

    async fn listen(&self, ep: &Endpoint) {
        while let Some(incoming) = ep.accept().await {
            let IncomingAddr::Relay { endpoint_id, url } = incoming.remote_addr() else {
                incoming.ignore();
                continue;
            };
            if self.0.relays.0.borrow().map.get(&url).is_none() {
                incoming.ignore();
                continue;
            }
            // No unverified request can evict a peer or consume outbound capacity.
            let Ok(handshake) = self.0.inbound.handshakes.clone().try_acquire_owned() else {
                metrics::counter!("net.iroh.inbound_handshake_limit", 1);
                incoming.refuse();
                continue;
            };
            let Ok(slot) = self.0.inbound.reserve() else {
                metrics::counter!("net.iroh.inbound_connection_limit", 1);
                incoming.refuse();
                continue;
            };
            let start = Instant::now();
            if !self.0.pending.borrow_mut().start(endpoint_id, start) {
                metrics::counter!("net.iroh.inbound_cooldown", 1);
                incoming.refuse();
                continue;
            }
            let this = self.clone();
            let generation = self.0.generation.get();
            let id = ep.id();
            tokio::task::spawn_local(async move {
                let _handshake = handshake;
                let accept = async {
                    let conn = incoming.await?;
                    this.establish(conn, id, generation, start, None, slot)
                        .await
                };
                let failed = !matches!(timeout(HANDSHAKE, accept).await, Ok(Ok(_)));
                if generation == this.0.generation.get() {
                    this.0.pending.borrow_mut().finish(
                        endpoint_id,
                        failed,
                        this.0.settings.inbound.pending_limit(),
                    );
                }
                if failed {
                    metrics::counter!("net.iroh.inbound_rejected", 1);
                }
            });
        }
    }

    async fn establish(
        &self,
        conn: Connection,
        id: EndpointId,
        generation: u64,
        start: Instant,
        outgoing: Option<(NodeId, NodeId, Stamp)>,
        slot: OwnedSemaphorePermit,
    ) -> Result<Rc<Session>> {
        let local = self
            .0
            .local
            .borrow()
            .clone()
            .ok_or_else(|| anyhow::anyhow!("no local delegations"))?;
        ensure!(local.party.stamp.endpoint == id, "endpoint changed");
        let mut lease = None;
        let verified = auth::authenticate(
            &conn,
            &local,
            &self.0.lookup.history,
            outgoing,
            |node| self.allowed(generation, node),
            |default| {
                lease = self.0.sessions.borrow().reserve_peer(
                    default,
                    conn.remote_id(),
                    self.0.settings.per_peer,
                );
                if lease.is_none() {
                    metrics::counter!("net.iroh.inbound_peer_limit", 1);
                    anyhow::bail!("inbound peer limit");
                }
                Ok(())
            },
        )
        .await?;
        ensure!(
            verified
                .remote
                .ids
                .iter()
                .all(|id| !self.disconnected(*id, start)),
            "disconnected"
        );
        let session = Session::new(conn, verified, outgoing.is_some(), self.0.buffers.clone());
        let selected = self
            .0
            .sessions
            .borrow_mut()
            .install(session.clone(), slot, lease);
        let this = self.clone();
        tokio::task::spawn_local(async move {
            rpc::serve(session.clone(), this.0.state.clone(), this.0.book.clone()).await;
            session.conn.close(0u32.into(), b"session ended");
            this.0
                .sessions
                .borrow_mut()
                .remove(session.conn.stable_id());
        });
        metrics::counter!("net.iroh.authenticated", 1);
        Ok(selected)
    }

    fn session(&self, key: Pair) -> Option<Rc<Session>> {
        self.0.sessions.borrow().get(key)
    }

    async fn dial(
        &self,
        key: Pair,
        ep: Endpoint,
        deadline: tokio::time::Instant,
    ) -> Result<Rc<Session>, &'static str> {
        let start = Instant::now();
        let generation = self.0.generation.get();
        if let Some(existing) = self.session(key) {
            return Ok(existing);
        }
        let (addr, published) = self
            .0
            .lookup
            .lookup(&self.0.client, &self.0.relays, key.1)
            .await
            .map_err(|reason| match reason {
                "absent" => "ticket-absent",
                "rejected" => "ticket-rejected",
                _ => "lookup-failed",
            })?;
        if addr.id == ep.id() || !self.allowed(generation, key.0) || self.disconnected(key.1, start)
        {
            return Err("invalid-target");
        }
        let id = addr.id;
        // Different destination aliases have different GSB queues. Serialize
        // their first dial after discovery reveals a common endpoint.
        let gate = {
            let mut dialing = self.0.dialing.borrow_mut();
            dialing.retain(|_, gate| Rc::strong_count(gate) > 1);
            dialing.entry(id).or_default().clone()
        };
        let mut previous = tokio::time::timeout_at(deadline, gate.lock())
            .await
            .map_err(|_| "handshake-limit")?;
        if !self.allowed(generation, key.0) || self.disconnected(key.1, start) {
            return Err("invalid-target");
        }
        if let Some(session) = self.session(key) {
            return Ok(session);
        }
        self.0.failed.borrow().check(key.1)?;
        if let Some(reason) = *previous {
            return Err(reason);
        }
        // Only the leader for this endpoint consumes handshake capacity. Alias
        // waiters reuse its result without blocking unrelated endpoints.
        let _handshake = tokio::time::timeout_at(deadline, self.0.outbound.handshakes.acquire())
            .await
            .map_err(|_| "handshake-limit")?
            .map_err(|_| "handshake-limit")?;
        if !self.allowed(generation, key.0) || self.disconnected(key.1, start) {
            return Err("invalid-target");
        }
        if let Some(session) = self.session(key) {
            return Ok(session);
        }
        let slot = self.0.outbound.reserve()?;
        let connect = async {
            let conn = ep
                .connect(addr, auth::ALPN)
                .await
                .map_err(|_| "dial-failed")?;
            if conn.remote_id() != id {
                return Err("endpoint-mismatch");
            }
            self.establish(
                conn,
                ep.id(),
                generation,
                start,
                Some((key.0, key.1, published)),
                slot,
            )
            .await
            .map_err(|_| "auth-failed")
        };
        let result = tokio::time::timeout_at(deadline, connect)
            .await
            .unwrap_or(Err("dial-timeout"));
        if matches!(
            result,
            Err("dial-failed" | "dial-timeout" | "endpoint-mismatch")
        ) {
            *previous = result.as_ref().err().copied();
        }
        result
    }

    pub async fn prepare(
        &self,
        key: Pair,
        frame_size: Option<usize>,
        auto: bool,
    ) -> Result<(&'static str, bool, Option<rpc::RpcStream>), &'static str> {
        let generation = self.0.generation.get();
        if !self.allowed(generation, key.0) || self.0.local.borrow().is_none() {
            return Err("local-identity-unavailable");
        }
        let deadline = tokio::time::Instant::now() + if auto { AUTO_SETUP } else { HANDSHAKE };
        let (session, reused) = if let Some(s) = self.session(key) {
            (s, true)
        } else {
            self.0.failed.borrow().check(key.1)?;
            let ep = self
                .0
                .endpoint
                .borrow()
                .clone()
                .ok_or("endpoint-unavailable")?;
            let dial = tokio::time::timeout_at(deadline, self.dial(key, ep, deadline))
                .await
                .unwrap_or(Err("dial-timeout"));
            match dial {
                Ok(s) => {
                    self.0.failed.borrow_mut().0.remove(&key.1);
                    (s, false)
                }
                Err(reason) => {
                    if self.allowed(generation, key.0)
                        && self.0.local.borrow().is_some()
                        && !matches!(
                            reason,
                            "ticket-absent"
                                | "connection-limit"
                                | "handshake-limit"
                                | "invalid-target"
                                | "local-identity-unavailable"
                        )
                    {
                        self.0.lookup.forget(key.1);
                        let mut failed = self.0.failed.borrow_mut();
                        if failed.check(key.1).is_ok() {
                            failed.record(key.1, reason, self.0.lookup.limit);
                        }
                    }
                    return Err(reason);
                }
            }
        };
        session.idle_since.set(Instant::now());
        let stream = if let Some(bytes) = frame_size {
            let open = session.open(key, bytes);
            Some(
                tokio::time::timeout_at(deadline, open)
                    .await
                    .map_err(|_| "stream-timeout")?
                    .map_err(|_| "stream-closed")?,
            )
        } else {
            None
        };
        Ok((session.path(), reused, stream))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn backoff_replaces_expired_peers_first_and_admits_new_failures() {
        let mut failed = Failures::default();
        let [a, b, c, d] = [1, 2, 3, 4].map(|n| NodeId::from([n; 20]));
        failed.record(a, "timeout", 2);
        failed.record(b, "timeout", 2);
        failed.0.get_mut(&b).unwrap().retry = Instant::now();
        failed.record(c, "timeout", 2);
        assert!(failed.check(a).is_err());
        assert!(!failed.0.contains_key(&b));
        assert!(failed.check(c).is_err());
        failed.record(d, "timeout", 2);
        assert!(failed.check(d).is_err());
        assert_eq!(failed.0.len(), 2);
        assert_eq!(tickets::Cache::new(1).limit, 1024);
        assert_eq!(tickets::Cache::new(8192).limit, 8192);
    }

    #[test]
    fn failed_endpoints_cannot_exclude_new_callers_or_evict_live_handshakes() {
        let mut pending = Pending::default();
        let endpoint = |seed| ::iroh::SecretKey::from_bytes(&[seed; 32]).public();
        let now = Instant::now();
        assert!(pending.start(endpoint(0), now));
        for n in 1..=65 {
            assert!(pending.start(endpoint(n), now));
            pending.finish(endpoint(n), true, 64);
        }
        assert_eq!(pending.cooldown.len(), 64);
        assert!(pending.start(endpoint(66), now));
        assert!(!pending.start(endpoint(0), now));
        assert!(!pending.start(endpoint(65), now));
        assert!(pending.start(endpoint(65), Instant::now() + HANDSHAKE));
    }
}
