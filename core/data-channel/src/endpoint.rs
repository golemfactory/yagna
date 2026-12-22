//! The iroh endpoints of the link and their tickets.
//!
//! * [`LinkEndpoint`]: the ExeUnit's endpoint, on a runtime thread of its
//!   own (the ExeUnit's actix runtime is single-threaded). It takes
//!   connections only from the requestor endpoint it was told of
//!   ([`LinkEndpoint::admit`]), and none before; on those it serves the
//!   requestor's calls ([`crate::exeunit`]).
//! * [`RequestorEndpoint`]: the endpoint the requestor's yagna dials from.
//!   It serves nothing: every incoming attempt is refused before its
//!   handshake.
//!
//! Both are plain iroh endpoints without address lookup: a peer is dialed
//! from its ticket ([`encode_ticket`], [`decode_ticket`]), which goes
//! through the provider's yagna. The endpoints are built with https relays
//! only, port mapping off, no incoming unidirectional streams, at most 256
//! incoming bidirectional ones on the ExeUnit and a short wait for the first
//! addresses. Keep-alive, idle timeouts and the rest are iroh's defaults.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use futures::FutureExt;
use iroh::endpoint::{presets, Connection, PortmapperConfig, QuicTransportConfig, VarInt};
use iroh::tls::CaTlsConfig;
use iroh::{
    Endpoint, EndpointAddr, EndpointId, RelayConfig, RelayMap, RelayMode, RelayUrl, TransportAddr,
    Watcher,
};
use iroh_tickets::endpoint::EndpointTicket;
use iroh_tickets::Ticket;
use tokio::runtime::Handle;
use tokio::sync::{oneshot, watch};
use tokio::time::timeout;

use crate::codes;
use crate::exeunit::{CallServer, ALPN};

/// Both waits of a bind together, for the relay and for the first address:
/// a ticket made sooner may list neither.
const ONLINE_WAIT: Duration = Duration::from_secs(3);
/// How long [`LinkEndpoint`] calls wait for the background bind.
pub const BIND_WAIT: Duration = Duration::from_secs(10);
/// Connections of the admitted requestor at once on an ExeUnit's endpoint.
const MAX_CONNECTIONS: usize = 4;
/// From an admitted attempt to its connection.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Incoming bidirectional streams per connection of an ExeUnit's endpoint.
const MAX_STREAMS: u32 = 256;
/// Longest ticket taken from a peer, in characters of its text form.
pub const MAX_TICKET_LEN: usize = 4096;
/// Direct addresses and relays in a ticket, ours and those taken.
pub const MAX_TICKET_ADDRS: usize = 16;
pub const MAX_TICKET_RELAYS: usize = 8;

/// `YA_EXEUNIT_ENDPOINT_TRANSPORT`, as `DataChannelConfig` names it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Transport {
    /// Direct paths, and relayed ones when there are relays.
    #[default]
    Auto,
    /// Relayed paths only: the endpoint binds no socket of its own, so the
    /// other side learns no address of this machine.
    RelayOnly,
}

impl Transport {
    /// `relay-only`; anything else is `auto`.
    pub fn named(name: &str) -> Transport {
        match name {
            "relay-only" => Transport::RelayOnly,
            _ => Transport::Auto,
        }
    }
}

/// Which addresses of this machine an endpoint lists in its ticket, which
/// the other side gets (and the yagna of both sides on the way).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Addresses {
    /// Those reachable from the internet: no private, link-local, loopback
    /// or shared (carrier-grade NAT) address, nothing on a VPN interface.
    /// Addresses the relays saw, on no interface, stay if public. Relays
    /// stay.
    #[default]
    Public,
    /// All that iroh lists: for nodes on one LAN, and tests on one machine.
    All,
}

impl Addresses {
    /// As `DataChannelConfig` names it: `all`; anything else, also nothing
    /// (an older yagna), is `public`.
    pub fn named(name: &str) -> Addresses {
        match name {
            "all" => Addresses::All,
            _ => Addresses::Public,
        }
    }
}

/// What an endpoint of the link is built with.
#[derive(Clone, Debug, Default)]
pub struct EndpointConfig {
    /// Relays, as items of [`relay_configs`].
    pub relays: Vec<String>,
    /// Extra trusted certificates for the relays.
    pub relay_ca_pem: Option<String>,
    pub transport: Transport,
    pub addresses: Addresses,
    /// One socket on this address instead of iroh's default ones.
    pub bind_addr: Option<SocketAddr>,
}

/// VPN interfaces: their networks span machines, but not the internet.
const VPN_INTERFACES: &[&str] = &["wg*", "tun*", "tap*", "tailscale*", "zt*", "utun*"];

/// `pattern` is an interface name, or a prefix followed by `*`.
fn matches(pattern: &str, name: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => name == pattern,
    }
}

/// Whether `ip` is reachable from the internet (global unicast).
fn is_public(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            let [a, b, ..] = ip.octets();
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_unspecified()
                || ip.is_broadcast()
                || ip.is_multicast()
                // Shared address space (carrier-grade NAT), 100.64.0.0/10.
                || (a == 100 && (b & 0xc0) == 64))
        }
        IpAddr::V6(ip) => ip.segments()[0] & 0xe000 == 0x2000,
    }
}

/// The interfaces of this machine by address, as iroh sees them.
async fn interfaces() -> HashMap<IpAddr, Vec<String>> {
    let state = netwatch::interfaces::State::new().await;
    let mut names: HashMap<IpAddr, Vec<String>> = HashMap::new();
    for iface in state.interfaces.values() {
        for net in iface.addrs() {
            names
                .entry(net.addr().to_canonical())
                .or_default()
                .push(iface.name().to_string());
        }
    }
    names
}

/// The addresses of `addr` a ticket lists with `addresses`; `interfaces`
/// names the interfaces of each address of this machine. At most
/// [`MAX_TICKET_ADDRS`] direct addresses and [`MAX_TICKET_RELAYS`] relays.
fn ticket_addr(
    addr: &EndpointAddr,
    addresses: Addresses,
    interfaces: &HashMap<IpAddr, Vec<String>>,
) -> EndpointAddr {
    let listed = |ip: IpAddr| match addresses {
        Addresses::All => true,
        Addresses::Public => {
            let on_vpn = interfaces.get(&ip.to_canonical()).is_some_and(|names| {
                names
                    .iter()
                    .any(|name| VPN_INTERFACES.iter().any(|p| matches(p, name)))
            });
            is_public(ip) && !on_vpn
        }
    };
    let ips = addr
        .ip_addrs()
        .filter(|a| listed(a.ip()))
        .take(MAX_TICKET_ADDRS)
        .map(|a| TransportAddr::Ip(*a));
    let relays = addr
        .relay_urls()
        .take(MAX_TICKET_RELAYS)
        .map(|url| TransportAddr::Relay(url.clone()));
    EndpointAddr::from_parts(addr.id, relays.chain(ips))
}

/// The text form of a ticket for `addr`.
pub fn encode_ticket(addr: &EndpointAddr) -> String {
    EndpointTicket::new(addr.clone()).encode_string()
}

/// A ticket of a peer: its endpoint and the addresses it may be dialed
/// at. Refused: too long, not an endpoint ticket, a relay that is not
/// https, more addresses or relays than a ticket of ours lists. Addresses
/// of other transports are left out.
pub fn decode_ticket(ticket: &str) -> Result<EndpointAddr, String> {
    if ticket.len() > MAX_TICKET_LEN {
        return Err(format!("ticket of {} characters", ticket.len()));
    }
    let addr = EndpointTicket::decode_string(ticket)
        .map_err(|e| format!("ticket: {e}"))?
        .endpoint_addr()
        .clone();
    if addr.ip_addrs().count() > MAX_TICKET_ADDRS {
        return Err("ticket with too many addresses".into());
    }
    if addr.relay_urls().count() > MAX_TICKET_RELAYS {
        return Err("ticket with too many relays".into());
    }
    if let Some(url) = addr.relay_urls().find(|url| url.scheme() != "https") {
        return Err(format!("ticket with relay {url}, not https"));
    }
    let addrs = addr.addrs.into_iter().filter(|a| !a.is_custom());
    Ok(EndpointAddr::from_parts(addr.id, addrs))
}

/// Parses relay items: https URLs, each optionally followed by
/// `quic=<port>` or `quic=off`.
pub fn relay_configs(items: &[String]) -> Result<Vec<RelayConfig>, String> {
    let mut relays: Vec<(RelayConfig, bool)> = Vec::new();
    for item in items {
        match item.split_once('=') {
            Some(("quic", v)) => {
                let (relay, set) = relays
                    .last_mut()
                    .ok_or_else(|| format!("{item:?} before any relay URL"))?;
                if std::mem::replace(set, true) {
                    return Err(format!("two quic options for {}", relay.url));
                }
                if v.eq_ignore_ascii_case("off") {
                    relay.quic = None;
                } else {
                    let port = v
                        .parse::<u16>()
                        .ok()
                        .filter(|p| *p > 0)
                        .ok_or_else(|| format!("invalid QUIC port {v:?}"))?;
                    // `RelayConfig::from` set iroh's default port.
                    relay.quic.iter_mut().for_each(|quic| quic.port = port);
                }
            }
            _ => {
                let url: RelayUrl = item.parse().map_err(|e| format!("{item:?}: {e}"))?;
                // A plain-http relay would be dialed and listed in tickets
                // without TLS.
                if url.scheme() != "https" {
                    return Err(format!("{item:?}: not an https URL"));
                }
                relays.push((RelayConfig::from(url), false));
            }
        }
    }
    Ok(relays.into_iter().map(|(relay, _)| relay).collect())
}

/// TLS roots for relays: the embedded ones and those of `pem`, for a relay
/// with a self-signed or private-CA certificate.
pub fn relay_tls(pem: &str) -> Result<CaTlsConfig, String> {
    use rustls_pki_types::pem::PemObject;
    use rustls_pki_types::CertificateDer;

    let certs = CertificateDer::pem_slice_iter(pem.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("relay CA: {e}"))?;
    if certs.is_empty() {
        return Err("relay CA: no PEM certificate".into());
    }
    Ok(CaTlsConfig::embedded().with_extra_roots(certs))
}

/// Binds an endpoint of the link that accepts `alpns` and at most
/// `streams` incoming bidirectional streams per connection, and waits a
/// little for its relay and its first address.
async fn bind(cfg: &EndpointConfig, alpns: Vec<Vec<u8>>, streams: u32) -> Result<Endpoint, String> {
    let relays = relay_configs(&cfg.relays)?;
    if cfg.transport == Transport::RelayOnly && relays.is_empty() {
        return Err("relay-only without a relay".into());
    }
    let transport = QuicTransportConfig::builder()
        .max_concurrent_bidi_streams(VarInt::from_u32(streams))
        .max_concurrent_uni_streams(VarInt::from_u32(0))
        .build();
    let mut builder = Endpoint::builder(presets::Minimal)
        .alpns(alpns)
        .transport_config(transport)
        // Never map ports on the user's router (UPnP, PCP, NAT-PMP).
        .portmapper_config(PortmapperConfig::Disabled);
    if let Some(pem) = &cfg.relay_ca_pem {
        builder = builder.ca_tls_config(relay_tls(pem)?);
    }
    let use_relays = !relays.is_empty();
    builder = if use_relays {
        builder.relay_mode(RelayMode::Custom(relays.into_iter().collect::<RelayMap>()))
    } else {
        builder.relay_mode(RelayMode::Disabled)
    };
    if cfg.transport == Transport::RelayOnly {
        builder = builder.clear_ip_transports();
    } else if let Some(addr) = cfg.bind_addr {
        builder = builder
            .clear_ip_transports()
            .bind_addr(addr)
            .map_err(|e| e.to_string())?;
    }
    let ep = builder.bind().await.map_err(|e| e.to_string())?;

    let deadline = tokio::time::Instant::now() + ONLINE_WAIT;
    if use_relays {
        let _ = tokio::time::timeout_at(deadline, ep.online()).await;
    }
    if cfg.transport != Transport::RelayOnly {
        let mut w = ep.watch_addr();
        let _ = tokio::time::timeout_at(deadline, async {
            while w.get().ip_addrs().next().is_none() {
                if w.updated().await.is_err() {
                    break;
                }
            }
        })
        .await;
    }
    Ok(ep)
}

/// The kind of path a connection uses now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathKind {
    Direct,
    Relay,
    Unknown,
}

/// The kind of the selected path of `conn`.
pub fn path_of(conn: &Connection) -> PathKind {
    let paths = conn.paths();
    let selected = paths.iter().find(|p| p.is_selected());
    match selected {
        Some(p) if p.is_relay() => PathKind::Relay,
        Some(p) if p.is_ip() => PathKind::Direct,
        _ => PathKind::Unknown,
    }
}

/// Whether `conn` has closed.
pub fn is_closed(conn: &Connection) -> bool {
    conn.close_reason().is_some()
}

/// The ticket of `ep` now, with `addresses`.
async fn ticket_now(ep: &Endpoint, addresses: Addresses) -> EndpointAddr {
    let interfaces = match addresses {
        Addresses::All => HashMap::new(),
        Addresses::Public => interfaces().await,
    };
    ticket_addr(&ep.addr(), addresses, &interfaces)
}

/// The endpoint the requestor's yagna dials ExeUnits from.
pub struct RequestorEndpoint {
    ep: Endpoint,
    addresses: Addresses,
    refused: Arc<AtomicU64>,
}

impl RequestorEndpoint {
    /// Binds it on the current runtime.
    pub async fn bind(cfg: &EndpointConfig) -> Result<Self, String> {
        // No ALPN, no incoming stream: it accepts nothing.
        let ep = bind(cfg, Vec::new(), 0).await?;
        let refused = Arc::new(AtomicU64::new(0));
        tokio::spawn(refuse_all(ep.clone(), refused.clone()));
        Ok(RequestorEndpoint {
            ep,
            addresses: cfg.addresses,
            refused,
        })
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.ep
    }

    pub fn id(&self) -> EndpointId {
        self.ep.id()
    }

    /// Our ticket now, for `ConnectEndpoint`: the ExeUnit admits its
    /// endpoint and opens its NAT toward its addresses.
    pub async fn ticket(&self) -> String {
        encode_ticket(&ticket_now(&self.ep, self.addresses).await)
    }

    /// Connection attempts refused so far, the NAT openings of ExeUnits
    /// among them.
    pub fn refused_attempts(&self) -> u64 {
        self.refused.load(Ordering::Relaxed)
    }

    /// Dials the ExeUnit endpoint `addr`.
    pub async fn connect(&self, addr: EndpointAddr) -> Result<Connection, String> {
        let id = addr.id;
        let conn = self
            .ep
            .connect(addr, ALPN)
            .await
            .map_err(|e| e.to_string())?;
        // iroh checks the peer's key against the dialed ID; so do we.
        if conn.remote_id() != id {
            conn.close(codes::NOT_ADMITTED, b"another endpoint");
            return Err(format!("answered by {}", conn.remote_id().fmt_short()));
        }
        Ok(conn)
    }

    pub async fn close(&self) {
        self.ep.close().await
    }
}

/// Refuses every incoming attempt before its handshake.
async fn refuse_all(ep: Endpoint, refused: Arc<AtomicU64>) {
    while let Some(incoming) = ep.accept().await {
        refused.fetch_add(1, Ordering::Relaxed);
        incoming.refuse();
    }
}

/// The ExeUnit's endpoint once bound.
struct Served {
    ep: Endpoint,
    addresses: Addresses,
    server: Arc<CallServer>,
    /// The requestor endpoint admitted, and its ticket; none before
    /// `admit`.
    admitted: watch::Sender<Option<EndpointAddr>>,
    /// Its connections now.
    conns: Mutex<Vec<Connection>>,
    /// Its connections so far.
    connected: watch::Sender<u64>,
    /// Attempts and connections refused so far.
    refused: AtomicU64,
}

impl Served {
    fn conns(&self) -> MutexGuard<'_, Vec<Connection>> {
        self.conns.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn admitted_id(&self) -> Option<EndpointId> {
        self.admitted.borrow().as_ref().map(|a| a.id)
    }

    fn refuse(&self, why: &str) {
        log::debug!("ExeUnit endpoint: connection attempt refused: {why}");
        self.refused.fetch_add(1, Ordering::Relaxed);
    }

    /// Takes the attempts of the admitted requestor endpoint only. Refused
    /// before the handshake while none is admitted, or with
    /// [`MAX_CONNECTIONS`] open; after it when the attempt comes from
    /// another endpoint.
    async fn accept(self: Arc<Self>) {
        while let Some(incoming) = self.ep.accept().await {
            if self.admitted_id().is_none() {
                self.refuse("no requestor admitted");
                incoming.refuse();
                continue;
            }
            self.conns().retain(|c| !is_closed(c));
            if self.conns().len() >= MAX_CONNECTIONS {
                self.refuse("too many connections");
                incoming.refuse();
                continue;
            }
            tokio::spawn(self.clone().serve(incoming));
        }
    }

    async fn serve(self: Arc<Self>, incoming: iroh::endpoint::Incoming) {
        let handshake = async {
            let accepting = incoming.accept().map_err(|e| e.to_string())?;
            accepting.await.map_err(|e| e.to_string())
        };
        let conn = match timeout(HANDSHAKE_TIMEOUT, handshake).await {
            Ok(Ok(conn)) => conn,
            Ok(Err(e)) => return self.refuse(&e),
            Err(_) => return self.refuse("handshake timed out"),
        };
        {
            // Checked under the lock `admit` takes after it replaced the
            // admitted endpoint: either one sees the other's change.
            let mut conns = self.conns();
            if Some(conn.remote_id()) != self.admitted_id() {
                drop(conns);
                let id = conn.remote_id().fmt_short();
                self.refuse(&format!("endpoint {id} not admitted"));
                conn.close(codes::NOT_ADMITTED, b"not admitted");
                return;
            }
            conns.push(conn.clone());
        }
        log::info!(
            "ExeUnit endpoint: the requestor connected ({:?} path)",
            path_of(&conn)
        );
        self.connected.send_modify(|n| *n += 1);
        while let Ok((send, recv)) = conn.accept_bi().await {
            tokio::spawn(self.server.clone().serve_stream(send, recv));
        }
        log::debug!(
            "ExeUnit endpoint: connection of the requestor closed: {:?}",
            conn.close_reason()
        );
        // Its redial may find the NAT's mapping gone.
        if !self.ep.is_closed() {
            self.open_nat().await;
        }
    }

    /// Our ticket now.
    async fn ticket(&self) -> EndpointAddr {
        ticket_now(&self.ep, self.addresses).await
    }

    /// Behind a NAT, opens it toward the admitted requestor endpoint (see
    /// [`crate::nat`]); the number of addresses.
    async fn open_nat(&self) -> usize {
        let Some(peer) = self.admitted.borrow().clone() else {
            return 0;
        };
        let own: Vec<SocketAddr> = self.ep.addr().ip_addrs().copied().collect();
        if !crate::nat::behind_nat(&own) {
            return 0;
        }
        crate::nat::open_nat(&self.ep, &peer).await
    }
}

#[derive(Clone)]
enum BindState {
    Binding,
    Bound(Arc<Served>),
    Failed(String),
}

/// The ExeUnit's endpoint: the runtime thread and the endpoint. Methods can
/// be called from any runtime.
pub struct LinkEndpoint {
    rt: Handle,
    state: watch::Receiver<BindState>,
    stop: Mutex<Option<oneshot::Sender<()>>>,
}

/// What [`LinkEndpoint::admit`] did.
#[derive(Clone, Debug)]
pub struct Admitted {
    /// Our ticket now.
    pub ticket: String,
    /// The addresses the NAT was opened toward; 0 when this endpoint is
    /// behind none.
    pub nat_opened: usize,
}

impl LinkEndpoint {
    /// Starts the runtime thread and binds in the background; the
    /// requestor's calls go to `server`.
    pub fn start(cfg: EndpointConfig, server: Arc<CallServer>) -> Result<Self, String> {
        let (handle_tx, handle_rx) = std::sync::mpsc::sync_channel(1);
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        std::thread::Builder::new()
            .name("exeunit-link".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .thread_name("exeunit-link")
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = handle_tx.send(Err(e.to_string()));
                        return;
                    }
                };
                let _ = handle_tx.send(Ok(rt.handle().clone()));
                rt.block_on(async {
                    let _ = stop_rx.await;
                });
                // Not from an async context: dropping a runtime there panics.
                rt.shutdown_timeout(Duration::from_secs(2));
            })
            .map_err(|e| e.to_string())?;
        let rt = handle_rx.recv().map_err(|e| e.to_string())??;

        let (state_tx, state) = watch::channel(BindState::Binding);
        rt.spawn(async move {
            let state = match bind(&cfg, vec![ALPN.to_vec()], MAX_STREAMS).await {
                Ok(ep) => {
                    log::info!("ExeUnit endpoint {} bound", ep.id().fmt_short());
                    let served = Arc::new(Served {
                        ep,
                        addresses: cfg.addresses,
                        server,
                        admitted: watch::channel(None).0,
                        conns: Default::default(),
                        connected: watch::channel(0).0,
                        refused: AtomicU64::new(0),
                    });
                    tokio::spawn(served.clone().accept());
                    BindState::Bound(served)
                }
                Err(e) => {
                    log::warn!("ExeUnit endpoint: binding failed: {e}");
                    BindState::Failed(e)
                }
            };
            let _ = state_tx.send(state);
            // Keep the sender, so receivers see the final state.
            state_tx.closed().await;
        });
        Ok(LinkEndpoint {
            rt,
            state,
            stop: Mutex::new(Some(stop_tx)),
        })
    }

    async fn served(&self) -> Result<Arc<Served>, String> {
        let mut state = self.state.clone();
        let wait = state.wait_for(|s| !matches!(s, BindState::Binding));
        let state = match timeout(BIND_WAIT, wait).await {
            Err(_) => return Err("not bound in time".into()),
            Ok(Err(_)) => return Err("closed".into()),
            Ok(Ok(state)) => state.clone(),
        };
        match state {
            BindState::Bound(served) => Ok(served),
            BindState::Failed(e) => Err(e),
            BindState::Binding => Err("closed".into()),
        }
    }

    /// The endpoint's ID, once bound.
    pub async fn id(&self) -> Result<EndpointId, String> {
        Ok(self.served().await?.ep.id())
    }

    /// Our ticket, once bound. Without an address or a relay to list there
    /// is nothing to dial: an error.
    pub async fn ticket(&self) -> Result<String, String> {
        let served = self.served().await?;
        let task = self.rt.spawn(async move { served.ticket().await });
        let addr = task.await.map_err(|_| "closed".to_string())?;
        if addr.is_empty() {
            return Err("no address or relay to list".into());
        }
        Ok(encode_ticket(&addr))
    }

    /// Our ticket now and after each change of the endpoint's addresses,
    /// unless it lists nothing. Only the latest is kept. Closed when the
    /// endpoint closes.
    pub async fn watch_ticket(&self) -> Result<watch::Receiver<String>, String> {
        let served = self.served().await?;
        let task = self.rt.spawn(async move {
            // Watched first: no change is missed between the two.
            let mut addrs = served.ep.watch_addr();
            let (tx, rx) = watch::channel(encode_ticket(&served.ticket().await));
            tokio::spawn(async move {
                loop {
                    let changed = tokio::select! {
                        _ = tx.closed() => return,
                        _ = served.ep.closed() => return,
                        changed = addrs.updated() => changed,
                    };
                    if changed.is_err() {
                        return;
                    }
                    let addr = served.ticket().await;
                    // Nothing to dial: the last ticket may still work.
                    if addr.is_empty() {
                        continue;
                    }
                    let ticket = encode_ticket(&addr);
                    tx.send_if_modified(|current| {
                        let new = *current != ticket;
                        if new {
                            *current = ticket;
                        }
                        new
                    });
                }
            });
            rx
        });
        task.await.map_err(|_| "closed".to_string())
    }

    /// Admits the requestor endpoint of `ticket`, in place of any earlier
    /// one (whose connections are closed), and opens the NAT toward it.
    pub async fn admit(&self, ticket: &str) -> Result<Admitted, String> {
        let peer = decode_ticket(ticket)?;
        let served = self.served().await?;
        let task = self.rt.spawn(async move {
            let id = peer.id;
            served.admitted.send_replace(Some(peer));
            served.conns().retain(|conn| {
                if conn.remote_id() == id {
                    return true;
                }
                conn.close(codes::NOT_ADMITTED, b"another requestor endpoint");
                false
            });
            let nat_opened = served.open_nat().await;
            Admitted {
                ticket: encode_ticket(&served.ticket().await),
                nat_opened,
            }
        });
        task.await.map_err(|_| "closed".to_string())
    }

    /// Waits up to `within` for a connection of the admitted requestor.
    pub async fn wait_for_peer(&self, within: Duration) -> bool {
        let Ok(served) = self.served().await else {
            return false;
        };
        let mut connected = served.connected.subscribe();
        timeout(within, connected.wait_for(|n| *n > 0))
            .await
            .is_ok_and(|r| r.is_ok())
    }

    /// Attempts and connections refused so far.
    pub fn refused(&self) -> u64 {
        match &*self.state.borrow() {
            BindState::Bound(served) => served.refused.load(Ordering::Relaxed),
            _ => 0,
        }
    }

    /// Connections of the admitted requestor now.
    pub fn connections(&self) -> Vec<Connection> {
        match &*self.state.borrow() {
            BindState::Bound(served) => {
                let mut conns = served.conns();
                conns.retain(|c| !is_closed(c));
                conns.clone()
            }
            _ => Vec::new(),
        }
    }

    /// Closes the endpoint (peers see a QUIC close at once) and stops the
    /// runtime thread.
    pub async fn close(&self) {
        if let BindState::Bound(served) = self.state.borrow().clone() {
            let close = self.rt.spawn(async move { served.ep.close().await });
            let _ = timeout(Duration::from_secs(3), close.map(|_| ())).await;
        }
        self.stop_runtime();
    }

    fn stop_runtime(&self) {
        let stop = self.stop.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(stop) = stop {
            let _ = stop.send(());
        }
    }
}

impl Drop for LinkEndpoint {
    fn drop(&mut self) {
        self.stop_runtime();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exeunit::{CallScope, Limits};
    use crate::gsb::{self, Reply};
    use ya_client_model::NodeId;
    use ya_sb_proto::codec::GsbMessage;
    use ya_service_bus::ResponseChunk;

    fn loopback() -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], 0))
    }

    fn on_loopback() -> EndpointConfig {
        EndpointConfig {
            bind_addr: Some(loopback()),
            addresses: Addresses::All,
            ..Default::default()
        }
    }

    /// The requestor `R` and the provider `P`.
    fn node(b: u8) -> NodeId {
        NodeId::from([b; 20])
    }

    /// An ExeUnit endpoint for the calls of `R` to `P`, as the ExeUnit
    /// starts it, without relays. Every call is answered with `[7]`.
    fn exe_unit_endpoint(cfg: EndpointConfig) -> LinkEndpoint {
        let scope = CallScope {
            requestor: node(1),
            provider: node(2),
            activity_id: "act".into(),
        };
        let (server, mut calls) = CallServer::new(scope, Limits::default());
        tokio::spawn(async move {
            while let Some(call) = calls.recv().await {
                let _ = call.replies.send(Ok(ResponseChunk::Full(vec![7]))).await;
            }
        });
        LinkEndpoint::start(cfg, server).unwrap()
    }

    /// One call of `R` on `conn`, as the requestor's yagna sends it; the
    /// replies, or why there are none.
    async fn call(conn: &Connection) -> Result<Vec<(Reply, bool)>, String> {
        let (mut send, mut recv) = conn.open_bi().await.map_err(|e| e.to_string())?;
        let frame = gsb::encode_request(
            node(1),
            format!("/net/{}/exeunit/act/GetRunningCommand", node(2)),
            "1".into(),
            Vec::new(),
            false,
        )
        .unwrap();
        send.write_all(&frame).await.map_err(|e| e.to_string())?;
        send.finish().map_err(|e| e.to_string())?;
        let buf = recv.read_to_end(1 << 20).await.map_err(|e| e.to_string())?;
        let mut replies = Vec::new();
        let mut at = 0;
        while let Ok(Some(GsbMessage::CallReply(reply))) = gsb::decode_message(&buf[at..]) {
            at += 4 + u32::from_be_bytes(buf[at..at + 4].try_into().unwrap()) as usize;
            replies.push(gsb::reply_item(reply));
        }
        Ok(replies)
    }

    fn answered(replies: &Result<Vec<(Reply, bool)>, String>) -> bool {
        matches!(replies, Ok(r) if matches!(&r[..], [(Ok(ResponseChunk::Full(d)), true)] if d == &[7]))
    }

    /// A connection that is refused or closed at once: its call fails.
    async fn refused(requestor: &RequestorEndpoint, ticket: &str) -> bool {
        let addr = decode_ticket(ticket).unwrap();
        match timeout(Duration::from_secs(10), requestor.connect(addr)).await {
            Ok(Err(_)) => true,
            Ok(Ok(conn)) => !answered(&call(&conn).await),
            Err(_) => panic!("no answer to the attempt"),
        }
    }

    /// Without relays the endpoint runs on direct paths only. Nothing is
    /// admitted before `admit`; then the requestor dials it from its ticket
    /// alone and its call is answered. Relay-only without a relay does not
    /// bind, so the ExeUnit runs without its endpoint.
    #[tokio::test(flavor = "multi_thread")]
    async fn calls_of_the_admitted_requestor() {
        let requestor = RequestorEndpoint::bind(&on_loopback()).await.unwrap();
        let endpoint = exe_unit_endpoint(on_loopback());
        let ticket = endpoint.ticket().await.unwrap();
        let addr = decode_ticket(&ticket).unwrap();
        assert_eq!(addr.id, endpoint.id().await.unwrap());
        assert_eq!(addr.relay_urls().count(), 0);
        assert!(addr.ip_addrs().all(|a| a.ip().is_loopback()));
        assert!(addr.ip_addrs().next().is_some());

        // None admitted yet: refused before the handshake.
        assert!(refused(&requestor, &ticket).await);
        assert_eq!(endpoint.refused(), 1);
        assert!(!endpoint.wait_for_peer(Duration::ZERO).await);

        let admitted = endpoint.admit(&requestor.ticket().await).await.unwrap();
        assert_eq!(admitted.ticket, ticket);
        // On one machine it is behind no NAT.
        assert_eq!(admitted.nat_opened, 0);
        let conn = requestor.connect(addr).await.unwrap();
        assert_eq!(conn.alpn(), ALPN);
        assert!(answered(&call(&conn).await));
        assert!(endpoint.wait_for_peer(Duration::ZERO).await);
        assert_eq!(path_of(&conn), PathKind::Direct);
        endpoint.close().await;
        requestor.close().await;

        let relay_only = exe_unit_endpoint(EndpointConfig {
            transport: Transport::RelayOnly,
            ..on_loopback()
        });
        let e = relay_only.ticket().await.unwrap_err();
        assert!(e.contains("relay"), "{e}");
        relay_only.close().await;
    }

    /// Only the admitted requestor endpoint: a connection of another one is
    /// closed unserved. A second `admit` replaces the first: the first
    /// one's connection is closed, and it cannot connect again.
    #[tokio::test(flavor = "multi_thread")]
    async fn one_requestor_endpoint_admitted() {
        let (first, other) = (
            RequestorEndpoint::bind(&on_loopback()).await.unwrap(),
            RequestorEndpoint::bind(&on_loopback()).await.unwrap(),
        );
        let endpoint = exe_unit_endpoint(on_loopback());
        let ticket = endpoint.ticket().await.unwrap();
        endpoint.admit(&first.ticket().await).await.unwrap();
        let conn = first
            .connect(decode_ticket(&ticket).unwrap())
            .await
            .unwrap();
        assert!(answered(&call(&conn).await));

        assert!(refused(&other, &ticket).await);
        assert_eq!(endpoint.refused(), 1);
        // The admitted one's connection is still served.
        assert!(answered(&call(&conn).await));
        assert_eq!(endpoint.connections().len(), 1);

        endpoint.admit(&other.ticket().await).await.unwrap();
        let reason = timeout(Duration::from_secs(10), conn.closed())
            .await
            .unwrap();
        assert!(
            matches!(&reason, iroh::endpoint::ConnectionError::ApplicationClosed(c) if c.error_code == codes::NOT_ADMITTED),
            "{reason:?}"
        );
        assert!(refused(&first, &ticket).await);
        let conn = other
            .connect(decode_ticket(&ticket).unwrap())
            .await
            .unwrap();
        assert!(answered(&call(&conn).await));
        assert_eq!(endpoint.connections().len(), 1);

        endpoint.close().await;
        first.close().await;
        other.close().await;
    }

    /// The NAT opening of an ExeUnit reaches the requestor's endpoint,
    /// which refuses it before its handshake, as it refuses every attempt.
    #[tokio::test(flavor = "multi_thread")]
    async fn nat_opening_reaches_the_requestor() {
        let requestor = RequestorEndpoint::bind(&on_loopback()).await.unwrap();
        let exe_unit = bind(&on_loopback(), vec![ALPN.to_vec()], MAX_STREAMS)
            .await
            .unwrap();
        let peer = decode_ticket(&requestor.ticket().await).unwrap();
        assert_eq!(
            crate::nat::open_nat(&exe_unit, &peer).await,
            peer.ip_addrs().count()
        );
        for _ in 0..100 {
            if requestor.refused_attempts() > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(requestor.refused_attempts(), 1);
        // Without an address there is nothing to open.
        let bare = EndpointAddr::new(peer.id);
        assert_eq!(crate::nat::open_nat(&exe_unit, &bare).await, 0);
        exe_unit.close().await;
        requestor.close().await;
    }

    #[test]
    fn relay_items() {
        let items: Vec<String> = [
            "https://a.example:443/",
            "quic=7843",
            "https://b.example/",
            "https://c.example/",
            "quic=off",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let relays = relay_configs(&items).unwrap();
        assert_eq!(relays.len(), 3);
        assert_eq!(relays[0].quic.as_ref().unwrap().port, 7843);
        assert!(relays[1].quic.is_some());
        assert!(relays[2].quic.is_none());

        for bad in [
            vec!["quic=1"],
            vec!["https://a.example/", "quic=0"],
            vec!["https://a.example/", "quic=1", "quic=2"],
            vec!["not a url"],
            vec!["http://a.example/"],
        ] {
            let bad: Vec<String> = bad.iter().map(|s| s.to_string()).collect();
            assert!(relay_configs(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn relay_ca() {
        assert!(relay_tls("").is_err());
        assert!(
            relay_tls("-----BEGIN CERTIFICATE-----\nnot base64\n-----END CERTIFICATE-----\n")
                .is_err()
        );
    }

    fn sa(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    /// With `Public`, only public addresses on no VPN interface, and those
    /// on no interface at all (seen by a relay) if public; relays stay.
    /// With `All`, everything. At most 16 addresses either way.
    #[test]
    fn addresses_in_the_ticket() {
        let id = iroh::SecretKey::generate().public();
        let relay: RelayUrl = "https://relay.example/".parse().unwrap();
        let addrs = [
            "127.0.0.1:1",
            "192.168.1.10:1",
            "10.0.0.1:1",
            "100.64.1.1:1",
            "169.254.1.1:1",
            "[fe80::10]:1",
            "[fd00::1]:1",
            "203.0.113.7:1",
            "[2001:db8::10]:1",
            "198.51.100.9:1",
            "[2001:db8::99]:1",
            "192.0.2.44:1",
        ];
        let interfaces: HashMap<IpAddr, Vec<String>> = [
            ("127.0.0.1", "lo"),
            ("192.168.1.10", "eth0"),
            ("10.0.0.1", "eth1"),
            ("100.64.1.1", "tailscale0"),
            ("169.254.1.1", "eth2"),
            ("fe80::10", "eth0"),
            ("fd00::1", "eth3"),
            ("203.0.113.7", "eth4"),
            ("2001:db8::10", "eth0"),
            ("198.51.100.9", "wg0"),
            ("2001:db8::99", "tun1"),
        ]
        .into_iter()
        .map(|(ip, name)| (ip.parse().unwrap(), vec![name.to_string()]))
        .collect();
        let addr = EndpointAddr::from_parts(
            id,
            addrs
                .iter()
                .map(|a| TransportAddr::Ip(sa(a)))
                .chain([TransportAddr::Relay(relay.clone())]),
        );
        let public = ticket_addr(&addr, Addresses::Public, &interfaces);
        let mut ips: Vec<SocketAddr> = public.ip_addrs().copied().collect();
        ips.sort();
        // The dual-stack interface keeps its global IPv6 address; the one
        // on no interface stays.
        let mut expected = vec![
            sa("203.0.113.7:1"),
            sa("[2001:db8::10]:1"),
            sa("192.0.2.44:1"),
        ];
        expected.sort();
        assert_eq!(ips, expected);
        assert_eq!(public.relay_urls().collect::<Vec<_>>(), [&relay]);
        assert_eq!(public.id, id);
        let all = ticket_addr(&addr, Addresses::All, &interfaces);
        assert_eq!(all, addr);

        let many = EndpointAddr::from_parts(
            id,
            (1..=40).map(|port| TransportAddr::Ip(sa(&format!("203.0.113.7:{port}")))),
        );
        let capped = ticket_addr(&many, Addresses::All, &interfaces);
        assert_eq!(capped.ip_addrs().count(), MAX_TICKET_ADDRS);
        assert!(decode_ticket(&encode_ticket(&many)).is_err());
        assert_eq!(decode_ticket(&encode_ticket(&capped)).unwrap(), capped);

        assert_eq!(Addresses::named("all"), Addresses::All);
        for name in ["public", "", "other"] {
            assert_eq!(Addresses::named(name), Addresses::Public, "{name:?}");
        }
        assert_eq!(Transport::named("relay-only"), Transport::RelayOnly);
        assert_eq!(Transport::named("auto"), Transport::Auto);
    }

    /// Tickets of peers: an endpoint ticket of at most 16 addresses and 8
    /// https relays, at most 4096 characters.
    #[test]
    fn tickets_taken() {
        let id = iroh::SecretKey::generate().public();
        let relay = |url: &str| TransportAddr::Relay(url.parse().unwrap());
        let good = EndpointAddr::from_parts(
            id,
            [
                relay("https://relay.example/"),
                TransportAddr::Ip(sa("203.0.113.7:1")),
            ],
        );
        assert_eq!(decode_ticket(&encode_ticket(&good)).unwrap(), good);
        let bare = EndpointAddr::new(id);
        assert_eq!(decode_ticket(&encode_ticket(&bare)).unwrap(), bare);

        let http = EndpointAddr::from_parts(id, [relay("http://relay.example/")]);
        let relays = EndpointAddr::from_parts(
            id,
            (0..9).map(|i| relay(&format!("https://relay{i}.example/"))),
        );
        let text = encode_ticket(&good);
        for bad in [
            encode_ticket(&http),
            encode_ticket(&relays),
            text.replacen("endpoint", "blob", 1),
            text[..text.len() - 4].to_string(),
            "x".repeat(MAX_TICKET_LEN + 1),
            String::new(),
        ] {
            assert!(decode_ticket(&bad).is_err(), "{bad}");
        }
    }

    /// With `Public` (the default) the ticket lists no private, link-local
    /// or loopback address; `All` lists what iroh does, at least one. Bound
    /// to 127.0.0.1 without relays, the default ticket lists nothing, and
    /// so there is none.
    #[tokio::test(flavor = "multi_thread")]
    async fn addresses_of_a_bound_endpoint() {
        let ticket_of = |bind_addr, addresses| async move {
            let endpoint = exe_unit_endpoint(EndpointConfig {
                bind_addr,
                addresses,
                ..Default::default()
            });
            let ticket = endpoint.ticket().await;
            endpoint.close().await;
            ticket.map(|t| decode_ticket(&t).unwrap())
        };
        match ticket_of(None, Addresses::default()).await {
            Ok(public) => assert!(public.ip_addrs().all(|a| is_public(a.ip())), "{public:?}"),
            Err(e) => assert!(e.contains("no address"), "{e}"),
        }
        let all = ticket_of(None, Addresses::All).await.unwrap();
        assert!(all.ip_addrs().next().is_some());

        let e = ticket_of(Some(loopback()), Addresses::default())
            .await
            .unwrap_err();
        assert!(e.contains("no address"), "{e}");
        let all = ticket_of(Some(loopback()), Addresses::All).await.unwrap();
        assert!(all.ip_addrs().all(|a| a.ip().is_loopback()));
    }
}
