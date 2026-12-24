//! Authenticated connections are charged to the side that initiated them,
//! independently of the direction of subsequent RPCs.
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ::iroh::EndpointId;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use ya_core_model::{net::local::IrohPoolStatus, NodeId};

use super::rpc::Session;

pub(super) type Pair = (NodeId, NodeId);

#[derive(Clone, Copy, Debug)]
pub(super) struct Limits {
    pub max: usize,
    high: usize,
    handshakes: usize,
}

impl Limits {
    // Only failed handshakes consume cooldown entries.
    pub fn pending_limit(&self) -> usize {
        self.handshakes.max(64)
    }
}

pub(super) struct Settings {
    pub inbound: Limits,
    pub outbound: Limits,
    pub per_peer: usize,
    pub sweep: Duration,
    pub min_idle: Duration,
    pub max_idle: Duration,
    pub lifetime: Duration,
}

impl Settings {
    pub fn from_env() -> Self {
        Self::read(|name| std::env::var_os(name).map(|s| s.to_string_lossy().into_owned()))
    }

    // Read once. A bad optional setting must not prevent ya-relay startup.
    pub fn read(get: impl Fn(&str) -> Option<String>) -> Self {
        let number = |suffix: &str, default: usize, min: usize, max: usize| {
            let name = format!("YA_NET_IROH_{suffix}");
            match get(&name) {
                None => default,
                Some(raw) => match raw.parse::<usize>() {
                    Ok(n) if (min..=max).contains(&n) => n,
                    _ => {
                        log::warn!("Invalid {name}, expected {min}..={max}, using {default}");
                        default
                    }
                },
            }
        };
        let direction = |side: &str, default: usize, handshakes: usize| {
            let max = number(&format!("{side}_MAX_CONNECTIONS"), default, 1, 65536);
            Limits {
                max,
                high: number(&format!("{side}_HIGH_WATER_MARK"), max * 3 / 4, 0, max - 1),
                handshakes: number(
                    &format!("{side}_MAX_HANDSHAKES"),
                    handshakes.min(max),
                    1,
                    max.min(1024),
                ),
            }
        };
        let inbound = direction("INBOUND", 256, 32);
        Self {
            inbound,
            outbound: direction("OUTBOUND", 4096, 32),
            per_peer: number("INBOUND_PER_PEER", 4.min(inbound.max), 1, inbound.max),
            sweep: Duration::from_secs(number("POOL_SWEEP_SECS", 5, 1, 300) as u64),
            min_idle: Duration::from_secs(number("POOL_MIN_IDLE_SECS", 10, 0, 3600) as u64),
            max_idle: Duration::from_secs(number("POOL_MAX_IDLE_SECS", 900, 1, 86400) as u64),
            lifetime: Duration::from_secs(number("SESSION_LIFETIME_SECS", 10_800, 1, 86400) as u64),
        }
    }
}

pub(super) struct Budget {
    limits: Limits,
    pub handshakes: Arc<Semaphore>,
    slots: Arc<Semaphore>,
}

impl Budget {
    pub fn new(limits: Limits) -> Self {
        Self {
            limits,
            handshakes: Arc::new(Semaphore::new(limits.handshakes)),
            slots: Arc::new(Semaphore::new(limits.max)),
        }
    }

    // Reserve before doing authentication work. Dropping a cancelled dial or
    // failed admission releases its slot without needing an async cleanup task.
    pub fn reserve(&self) -> Result<OwnedSemaphorePermit, &'static str> {
        self.slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| "connection-limit")
    }

    pub fn status(&self) -> IrohPoolStatus {
        IrohPoolStatus {
            max_connections: self.limits.max,
            high_water_mark: self.limits.high,
            max_handshakes: self.limits.handshakes,
            handshakes: self.limits.handshakes - self.handshakes.available_permits(),
            ..Default::default()
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum PeerKey {
    Identity(NodeId),
    Endpoint(EndpointId),
}

type PeerCounts = Rc<RefCell<HashMap<PeerKey, usize>>>;

pub(super) struct PeerLease {
    keys: [PeerKey; 2],
    counts: PeerCounts,
}

impl Drop for PeerLease {
    fn drop(&mut self) {
        let mut counts = self.counts.borrow_mut();
        for key in self.keys {
            if let Some(n) = counts.get_mut(&key) {
                *n -= 1;
                if *n == 0 {
                    counts.remove(&key);
                }
            }
        }
    }
}

struct Entry {
    session: Rc<Session>,
    _slot: OwnedSemaphorePermit,
    _peer: Option<PeerLease>,
}

#[derive(Default)]
pub(super) struct Pool {
    // All unlocked local identities share one route per proved remote alias.
    routes: HashMap<NodeId, usize>,
    entries: HashMap<usize, Entry>,
    peers: PeerCounts,
}

impl Pool {
    pub fn iter(&self) -> impl Iterator<Item = &Rc<Session>> {
        self.entries.values().map(|e| &e.session)
    }

    pub fn get(&self, pair: Pair) -> Option<Rc<Session>> {
        let s = &self.entries.get(self.routes.get(&pair.1)?)?.session;
        (!s.draining.get() && s.conn.close_reason().is_none() && s.auth.allows(pair.0, pair.1))
            .then(|| s.clone())
    }

    // Reserve both keys after the remote proofs have been verified and
    // before sending Ready. Count concurrent handshakes as well.
    pub fn reserve_peer(
        &self,
        default: NodeId,
        endpoint: EndpointId,
        limit: usize,
    ) -> Option<PeerLease> {
        let keys = [PeerKey::Identity(default), PeerKey::Endpoint(endpoint)];
        let mut counts = self.peers.borrow_mut();
        if keys
            .iter()
            .any(|key| counts.get(key).is_some_and(|n| *n >= limit))
        {
            return None;
        }
        for key in keys {
            *counts.entry(key).or_default() += 1;
        }
        Some(PeerLease {
            keys,
            counts: self.peers.clone(),
        })
    }

    // Every connection that sent Ready needs a receiver until the peer has
    // stopped using it, including the loser of simultaneous dials.
    pub fn install(
        &mut self,
        new: Rc<Session>,
        slot: OwnedSemaphorePermit,
        peer: Option<PeerLease>,
    ) -> Rc<Session> {
        let local = new.auth.local.stamp;
        let key = (local.default, new.auth.remote.stamp.default);
        let mut selected = new.clone();
        if let Some(old) = self.get(key) {
            let same_direction = old.initiated == new.initiated;
            let prefer_new = new.initiated == (local.endpoint < new.conn.remote_id());
            let covers = new
                .auth
                .remote
                .ids
                .iter()
                .all(|id| old.auth.allows(key.0, *id));
            if same_direction || prefer_new || !covers {
                old.drain();
            } else {
                new.drain();
                selected = old;
            }
        }
        self.insert(new, slot, peer);
        selected
    }

    pub fn insert(
        &mut self,
        session: Rc<Session>,
        slot: OwnedSemaphorePermit,
        peer: Option<PeerLease>,
    ) {
        let id = session.conn.stable_id();
        if !session.draining.get() {
            for &peer in &session.auth.remote.ids {
                self.routes.insert(peer, id);
            }
        }
        self.entries.insert(
            id,
            Entry {
                session,
                _slot: slot,
                _peer: peer,
            },
        );
    }

    pub fn remove(&mut self, id: usize) {
        if let Some(entry) = self.entries.remove(&id) {
            for key in &entry.session.auth.remote.ids {
                if self.routes.get(key) == Some(&id) {
                    self.routes.remove(key);
                }
            }
        }
    }

    pub fn close_all(&mut self) {
        for s in self.iter() {
            s.conn.close(0u32.into(), b"network changed");
        }
        self.entries.clear();
        self.routes.clear();
    }

    pub fn disconnect(&mut self, peer: NodeId) -> HashSet<NodeId> {
        let mut peers = HashSet::from([peer]);
        for s in self.iter() {
            if s.auth.remote.ids.contains(&peer) {
                peers.insert(s.auth.remote.stamp.default);
            }
        }
        let mut closed = Vec::new();
        for s in self.iter() {
            if peers.contains(&s.auth.remote.stamp.default) {
                peers.extend(s.auth.remote.ids.iter().copied());
                s.conn.close(0u32.into(), b"disconnect");
                closed.push(s.conn.stable_id());
            }
        }
        for id in closed {
            self.remove(id);
        }
        peers
    }

    pub fn sweep(&mut self, settings: &Settings, now: Instant) {
        let mut inbound = Pressure::default();
        let mut outbound = Pressure::default();
        let mut closed = Vec::new();
        for (&id, entry) in &self.entries {
            let s = &entry.session;
            let idle_for = now.saturating_duration_since(s.idle_since.get());
            if now.duration_since(s.created) >= settings.lifetime
                || !s.auth.valid()
                || (s.active() == 0 && idle_for >= settings.max_idle)
            {
                s.drain();
            }
            if s.draining.get() {
                if s.can_close(now) {
                    closed.push(id);
                }
                continue;
            }
            let side = if s.initiated {
                &mut outbound
            } else {
                &mut inbound
            };
            let idle = s.active() == 0 && idle_for >= settings.min_idle;
            side.observe(id, idle.then(|| s.idle_since.get()));
        }
        // At saturation, even regular small pings must not pin every slot.
        // Drain at most one old inbound connection if there is no idle victim.
        // A draining connection is not counted again on the next tick.
        if inbound.count == settings.inbound.max && inbound.idle.is_empty() {
            if let Some(oldest) = self
                .iter()
                .filter(|s| !s.initiated)
                .min_by_key(|s| s.created)
                .filter(|s| now.duration_since(s.created) >= settings.min_idle + settings.sweep)
            {
                oldest.drain();
            }
        }
        for id in inbound
            .victims(settings.inbound.high)
            .chain(outbound.victims(settings.outbound.high))
        {
            self.entries[&id].session.drain();
            metrics::counter!("net.iroh.retiring", 1, "reason" => "pressure");
        }
        for id in closed {
            let s = &self.entries[&id].session;
            metrics::counter!("net.iroh.retired", 1, "reason" => "drained");
            s.conn.close(0u32.into(), b"session retired");
            self.remove(id);
        }
    }
}

#[derive(Default)]
struct Pressure {
    count: usize,
    idle: Vec<(Instant, usize)>,
}

impl Pressure {
    fn observe(&mut self, id: usize, idle_since: Option<Instant>) {
        self.count += 1;
        if let Some(time) = idle_since {
            self.idle.push((time, id));
        }
    }

    // Close one eighth of the excess each tick. A larger excess increases
    // pressure, while a pool just over its high water mark loses one session.
    fn victims(mut self, high: usize) -> impl Iterator<Item = usize> {
        let batch = self
            .count
            .saturating_sub(high)
            .div_ceil(8)
            .min(self.idle.len());
        if batch > 0 && batch < self.idle.len() {
            self.idle.select_nth_unstable(batch);
        }
        self.idle.into_iter().take(batch).map(|(_, id)| id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budgets_are_independent_and_release_cancelled_reservations() {
        let cfg = Settings::read(|_| None);
        let incoming = Budget::new(cfg.inbound);
        let outgoing = Budget::new(cfg.outbound);
        assert_eq!(cfg.inbound.max, 256);
        assert_eq!(cfg.inbound.high, 192);
        assert_eq!(cfg.max_idle, Duration::from_secs(15 * 60));
        assert_eq!(cfg.lifetime, Duration::from_secs(3 * 60 * 60));
        assert_eq!(cfg.outbound.high, 3072);
        let incoming_slots: Vec<_> = (0..cfg.inbound.max)
            .map(|_| incoming.reserve().unwrap())
            .collect();
        assert_eq!(incoming.reserve().unwrap_err(), "connection-limit");
        let jobs = incoming.handshakes.try_acquire_many(32).unwrap();
        assert!(incoming.handshakes.try_acquire().is_err());
        assert_eq!(incoming.status().handshakes, 32);
        assert_eq!(outgoing.status().handshakes, 0);
        let _dial = outgoing.handshakes.try_acquire().unwrap();
        let mut outgoing_slots: Vec<_> = (0..4096).map(|_| outgoing.reserve().unwrap()).collect();
        assert_eq!(outgoing.reserve().unwrap_err(), "connection-limit");
        drop(incoming_slots);
        drop(jobs);
        assert!(incoming.reserve().is_ok());
        assert_eq!(incoming.status().handshakes, 0);
        assert!(outgoing.reserve().is_err());
        outgoing_slots.pop();
        assert!(outgoing.reserve().is_ok());
    }

    #[test]
    fn aliases_share_the_default_and_endpoint_limits() {
        let pool = Pool::default();
        let [a, b] = [1, 2].map(|n| NodeId::from([n; 20]));
        let [x, y] = [1, 2].map(|n| ::iroh::SecretKey::from_bytes(&[n; 32]).public());
        let first = pool.reserve_peer(a, x, 1).unwrap();
        assert!(pool.reserve_peer(a, y, 1).is_none());
        assert!(pool.reserve_peer(b, x, 1).is_none());
        assert!(pool.reserve_peer(b, y, 1).is_some());
        drop(first);
        assert!(pool.peers.borrow().is_empty());
        assert!(pool.reserve_peer(a, y, 1).is_some());
    }

    #[test]
    fn environment_bounds_follow_the_configured_maximum() {
        let cfg = Settings::read(|key| match key {
            "YA_NET_IROH_INBOUND_MAX_CONNECTIONS" => Some("2".into()),
            "YA_NET_IROH_INBOUND_HIGH_WATER_MARK" => Some("3".into()),
            "YA_NET_IROH_INBOUND_MAX_HANDSHAKES" => Some("0".into()),
            "YA_NET_IROH_INBOUND_PER_PEER" => Some("1".into()),
            "YA_NET_IROH_OUTBOUND_MAX_CONNECTIONS" => Some("8192".into()),
            "YA_NET_IROH_OUTBOUND_HIGH_WATER_MARK" => Some("7000".into()),
            "YA_NET_IROH_OUTBOUND_MAX_HANDSHAKES" => Some("128".into()),
            "YA_NET_IROH_POOL_SWEEP_SECS" => Some("0".into()),
            "YA_NET_IROH_POOL_MIN_IDLE_SECS" => Some("20".into()),
            "YA_NET_IROH_POOL_MAX_IDLE_SECS" => Some("90".into()),
            "YA_NET_IROH_SESSION_LIFETIME_SECS" => Some("invalid".into()),
            _ => None,
        });
        assert_eq!(cfg.inbound.max, 2);
        assert_eq!(cfg.inbound.high, 1);
        assert_eq!(cfg.inbound.handshakes, 2);
        assert_eq!(cfg.per_peer, 1);
        assert_eq!(cfg.outbound.max, 8192);
        assert_eq!(cfg.outbound.high, 7000);
        assert_eq!(cfg.outbound.handshakes, 128);
        assert_eq!(cfg.sweep, Duration::from_secs(5));
        assert_eq!(cfg.min_idle, Duration::from_secs(20));
        assert_eq!(cfg.max_idle, Duration::from_secs(90));
        assert_eq!(cfg.lifetime, Duration::from_secs(3 * 60 * 60));
    }

    #[test]
    fn pressure_is_gradual_and_only_selects_the_oldest_idle_connections() {
        let start = Instant::now();
        let choose = |high| {
            let mut side = Pressure::default();
            for id in (0..64).rev() {
                // Ineligible connections still count towards the high water mark.
                side.observe(
                    id,
                    (id >= 3).then(|| start + Duration::from_secs(id as u64)),
                );
            }
            let mut ids = side.victims(high).collect::<Vec<_>>();
            ids.sort_unstable();
            ids
        };
        assert!(choose(64).is_empty());
        assert_eq!(choose(63), vec![3]);
        assert_eq!(choose(48), vec![3, 4]);
        assert_eq!(choose(32), vec![3, 4, 5, 6]);
        let mut busy = Pressure::default();
        for n in 0..64 {
            busy.observe(n, None);
        }
        assert_eq!(busy.victims(0).count(), 0);
    }
}
