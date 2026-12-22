//! The requestor's end of ExeUnit links.
//!
//! * The activity service asks for the link of an activity whose `Create`
//!   answer said the ExeUnit runs an endpoint of its own
//!   (`ConnectExeUnitLink`). A [`Link`] for the activity then keeps a
//!   connection to the ExeUnit ([`keep_connected`]); the answer waits until
//!   it is connected, at most [`EXEUNIT_LINK_CONNECT_BOUND`].
//!   `RevokeExeUnitEndpoint` (on destroy) drops the link.
//! * Every connection, the first and each one after a loss, starts with
//!   `ConnectEndpoint` to the provider's yagna over this net, with the
//!   ticket of our endpoint: the ExeUnit admits that endpoint and opens its
//!   NAT toward it, and the answer is the ExeUnit's ticket with the
//!   provider's voucher for it ([`check_offer`]).
//! * The links dial from one iroh endpoint of this process. It is bound
//!   with the first link, serves nothing, and is closed [`LINGER`] after
//!   its last link ended. A node that never gets such a `Create` answer
//!   binds nothing and starts nothing.
//! * The endpoint and the links run on a runtime of their own
//!   ([`Requestor`]); GSB calls are made on the net thread.

use std::sync::{Arc, LazyLock, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant, SystemTime};

use futures::future::LocalBoxFuture;
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot, watch};

use ya_client_model::market::agreement::State as AgreementState;
use ya_core_model::activity::{self, ConnectEndpoint, EndpointOffer};
use ya_core_model::market;
use ya_core_model::net::local::{
    ConnectExeUnitLink, DataChannelConfig, RevokeExeUnitEndpoint, EXEUNIT_LINK_CONNECT_BOUND,
};
use ya_core_model::net::{self, GenericNetError, RemoteEndpoint};
use ya_core_model::NodeId;
use ya_data_channel::codes;
use ya_data_channel::endpoint::{
    decode_ticket, path_of, Addresses, EndpointConfig, RequestorEndpoint, Transport,
};
use ya_data_channel::exeunit::CALLS_VERSION;
use ya_data_channel::iroh::endpoint::ConnectionError;
use ya_data_channel::iroh::EndpointAddr;
use ya_data_channel::voucher::{SignedVoucher, VoucherRole};
use ya_service_bus::{typed, RpcEndpoint};

use super::LinkCounters;
use link::{BusReceiver, Counters, Link, Links};

mod link;

/// Links at once.
const MAX_LINKS: usize = 1024;
/// Redials of a link wait 1, 2, 4 … s, at most this long.
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// A connection that lasted this long starts the backoff anew.
const STABLE: Duration = Duration::from_secs(60);
/// One dial.
const DIAL_TIMEOUT: Duration = Duration::from_secs(20);
/// Failed dials in a row before the provider is asked again.
const REFRESH_AFTER: u32 = 2;
/// `ConnectEndpoint` to the provider, over this net.
const CONNECT_ENDPOINT_TIMEOUT: Duration = Duration::from_secs(30);
/// Calls to the services of this node.
const LOCAL_CALL: Duration = Duration::from_secs(5);
/// The endpoint without links is closed after this long.
const LINGER: Duration = Duration::from_secs(300);
/// How often the endpoint is looked at for that.
const SWEEP_INTERVAL: Duration = Duration::from_secs(30);

/// The links, their endpoint and runtime, once a link was asked for.
static REQUESTOR: Mutex<Option<Arc<Requestor>>> = Mutex::new(None);
/// Calls of linked activities, for the life of the process.
static COUNTERS: LazyLock<Arc<Counters>> = LazyLock::new(Default::default);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn counters() -> Arc<Counters> {
    COUNTERS.clone()
}

/// What the links' endpoint is built with: the settings of the ExeUnits'
/// endpoints.
#[derive(Clone, Debug)]
pub(super) struct Config(EndpointConfig);

impl Config {
    pub(super) fn of(answer: &DataChannelConfig) -> Config {
        Config(EndpointConfig {
            relays: answer.relay_urls.clone(),
            relay_ca_pem: answer.relay_ca_pem.clone(),
            transport: Transport::named(&answer.transport),
            addresses: Addresses::named(&answer.addresses),
            bind_addr: None,
        })
    }
}

/// Whether `offer` is one for the link's activity: the voucher signed by
/// the agreement's provider, in date, for the agreement's requestor, the
/// agreement and the activity; the ticket that of the vouched endpoint.
/// The address to dial.
fn check_offer(
    link: &Link,
    offer: &EndpointOffer,
    now: SystemTime,
) -> Result<EndpointAddr, String> {
    if !offer.versions.contains(&CALLS_VERSION) {
        return Err("no common protocol version".into());
    }
    let voucher =
        SignedVoucher::verify(&offer.voucher, now).map_err(|e| format!("voucher: {e}"))?;
    if voucher.role != VoucherRole::ExeUnit {
        return Err("voucher is not for an ExeUnit".into());
    }
    if voucher.principal() != link.provider {
        return Err(format!(
            "voucher of {}, not of the provider",
            voucher.principal()
        ));
    }
    if voucher.counterparty() != link.requestor {
        return Err(format!(
            "voucher for {}, not for the requestor",
            voucher.counterparty()
        ));
    }
    if voucher.agreement_id != link.agreement_id {
        return Err(format!("voucher of agreement {}", voucher.agreement_id));
    }
    if voucher.activity_id != link.activity_id {
        return Err(format!("voucher of activity {}", voucher.activity_id));
    }
    let addr = decode_ticket(&offer.ticket)?;
    if addr.id.as_bytes() != &voucher.subject_endpoint {
        return Err(format!(
            "ticket of endpoint {}, not of the vouched one",
            addr.id.fmt_short()
        ));
    }
    Ok(addr)
}

/// Answers `ConnectExeUnitLink` and `RevokeExeUnitEndpoint`. `config` is
/// `Err` when ExeUnit endpoints are off: no link is started.
pub(super) fn bind(config: Result<Config, String>) {
    let _ = typed::bind(net::local::BUS_ID, move |msg: ConnectExeUnitLink| {
        let started = start_link(config.as_ref().map_err(String::as_str), &msg);
        async move {
            match started {
                Ok(link) => Ok(link.connected(EXEUNIT_LINK_CONNECT_BOUND).await),
                Err(e) => {
                    log::debug!(
                        "Net: no link to the ExeUnit of activity {}: {e}",
                        msg.activity_id
                    );
                    Err(GenericNetError(e))
                }
            }
        }
    });
    let _ = typed::bind(net::local::BUS_ID, |msg: RevokeExeUnitEndpoint| {
        if revoke(&msg.activity_id) {
            log::info!(
                "Net: link to the ExeUnit of activity {} dropped",
                msg.activity_id
            );
        }
        futures::future::ok(())
    });
}

/// Requestor side, on the net thread: starts the link of an activity whose
/// ExeUnit runs an endpoint. `config` is `Err` when ExeUnit endpoints are
/// off.
fn start_link(
    config: Result<&Config, &str>,
    msg: &ConnectExeUnitLink,
) -> Result<Arc<Link>, String> {
    let config = config?;
    if !msg.versions.contains(&CALLS_VERSION) {
        return Err("no common protocol version".into());
    }
    requestor(config)?.add_link(msg)
}

/// Requestor side: the activity is over. Whether it had a link.
fn revoke(activity_id: &str) -> bool {
    let requestor = lock(&REQUESTOR).clone();
    requestor.is_some_and(|r| r.links.revoke(activity_id))
}

/// The link a call from `caller` to `remote` may go on: an allowlisted call
/// of an activity with a link between the two. Calls of a node that never
/// started a link return at once.
pub(super) fn link_for(caller: NodeId, remote: NodeId, address: &str) -> Option<LinkCall> {
    let requestor = lock(&REQUESTOR).clone()?;
    let activity_id = link::call_activity(address, remote)?;
    let link = requestor.links.get(&activity_id)?;
    if link.requestor != caller || link.provider != remote {
        return None;
    }
    Some(LinkCall {
        rt: requestor.rt.clone(),
        link,
    })
}

/// The counters, with the links and the endpoint there are now.
pub(super) fn snapshot() -> LinkCounters {
    let mut counters = COUNTERS.snapshot();
    if let Some(r) = lock(&REQUESTOR).clone() {
        counters.links = r.links.len();
        counters.connected = r.links.connected();
        let node = lock(&r.node);
        counters.endpoints = node.iter().count();
        if let Some(BindState::Bound(ep)) = node.as_ref().map(|n| n.state.borrow().clone()) {
            counters.refused_attempts = ep.refused_attempts();
        }
    }
    counters
}

/// A call of a linked activity.
pub(crate) struct LinkCall {
    rt: Handle,
    link: Arc<Link>,
}

impl LinkCall {
    /// Sends the call (on the net thread): on the link if it is up and the
    /// path rule allows, else with `old_path`.
    pub(crate) fn forward<P, O>(
        self,
        address: String,
        msg: &[u8],
        is_p2p: P,
        old_path: O,
    ) -> BusReceiver
    where
        P: FnOnce() -> LocalBoxFuture<'static, bool> + 'static,
        O: FnOnce() -> BusReceiver + 'static,
    {
        link::forward(
            self.rt,
            counters(),
            self.link,
            address,
            msg,
            is_p2p,
            old_path,
        )
    }
}

#[derive(Clone)]
enum BindState {
    Binding,
    Bound(Arc<RequestorEndpoint>),
    Failed(String),
}

/// The links' endpoint.
struct Node {
    state: watch::Receiver<BindState>,
    /// Since when there has been no link.
    idle: Option<Instant>,
}

/// Calls the links need from the services of this node, made on the net
/// thread.
enum LocalCall {
    /// `ConnectEndpoint` to the provider, over this net.
    Connect {
        requestor: NodeId,
        provider: NodeId,
        activity_id: String,
        ticket: String,
        reply: oneshot::Sender<Result<Option<EndpointOffer>, String>>,
    },
    /// Whether the market still has the agreement approved; `None` if it
    /// cannot tell.
    Approved {
        agreement_id: String,
        reply: oneshot::Sender<Option<bool>>,
    },
}

/// The links, their endpoint and their runtime.
struct Requestor {
    rt: Handle,
    config: Config,
    local: mpsc::Sender<LocalCall>,
    node: Mutex<Option<Node>>,
    links: Arc<Links>,
    stop: Mutex<Option<oneshot::Sender<()>>>,
}

/// The requestor side, started on the first link (on the net thread).
fn requestor(config: &Config) -> Result<Arc<Requestor>, String> {
    let mut slot = lock(&REQUESTOR);
    if let Some(r) = slot.as_ref().filter(|r| !r.local.is_closed()) {
        return Ok(r.clone());
    }
    // The net thread it was started on is gone (in tests, each runs its
    // own).
    if let Some(old) = slot.take() {
        old.shutdown();
    }
    let r = Requestor::start(config.clone())?;
    *slot = Some(r.clone());
    Ok(r)
}

/// A runtime on a thread of its own, until `stop` is sent.
fn runtime() -> Result<(Handle, oneshot::Sender<()>), String> {
    let (handle_tx, handle_rx) = std::sync::mpsc::sync_channel(1);
    let (stop_tx, stop_rx) = oneshot::channel::<()>();
    std::thread::Builder::new()
        .name("exeunit-links".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("exeunit-links")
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
    Ok((rt, stop_tx))
}

impl Requestor {
    fn start(config: Config) -> Result<Arc<Requestor>, String> {
        let (rt, stop) = runtime()?;
        let (local, local_rx) = mpsc::channel(64);
        tokio::task::spawn_local(serve_local(local_rx));
        let requestor = Arc::new(Requestor {
            rt,
            config,
            local,
            node: Default::default(),
            links: Default::default(),
            stop: Mutex::new(Some(stop)),
        });
        requestor.rt.spawn(sweep(Arc::downgrade(&requestor)));
        log::info!("Net: ExeUnit links started");
        Ok(requestor)
    }

    /// Stops every link and the runtime.
    fn shutdown(&self) {
        self.links.stop_all();
        if let Some(stop) = lock(&self.stop).take() {
            let _ = stop.send(());
        }
    }

    fn add_link(self: &Arc<Self>, msg: &ConnectExeUnitLink) -> Result<Arc<Link>, String> {
        let link = Link::new(
            msg.activity_id.clone(),
            msg.agreement_id.clone(),
            msg.requestor_id,
            msg.provider_id,
        );
        if !self.links.insert(link.clone(), MAX_LINKS) {
            return Err(format!("{MAX_LINKS} links already"));
        }
        let node = self.node();
        self.rt
            .spawn(keep_connected(self.clone(), node, link.clone()));
        Ok(link)
    }

    /// The endpoint, being bound if it is not yet. One that failed is bound
    /// again.
    fn node(&self) -> watch::Receiver<BindState> {
        let mut node = lock(&self.node);
        if let Some(node) = node.as_mut() {
            if !matches!(*node.state.borrow(), BindState::Failed(_)) {
                node.idle = None;
                return node.state.clone();
            }
        }
        let (tx, rx) = watch::channel(BindState::Binding);
        let config = self.config.0.clone();
        self.rt.spawn(async move {
            let state = match RequestorEndpoint::bind(&config).await {
                Ok(ep) => {
                    log::info!(
                        "Net: endpoint {} of the ExeUnit links bound",
                        ep.id().fmt_short()
                    );
                    BindState::Bound(Arc::new(ep))
                }
                Err(e) => {
                    log::warn!(
                        "Net: no endpoint for ExeUnit links: {e}; their calls go to the providers"
                    );
                    BindState::Failed(e)
                }
            };
            let _ = tx.send(state);
            // Keep the sender, so receivers see the final state.
            tx.closed().await;
        });
        *node = Some(Node {
            state: rx.clone(),
            idle: None,
        });
        rx
    }

    /// The endpoint if it has had no link for [`LINGER`], taken out to be
    /// closed.
    fn idle_endpoint(&self, now: Instant) -> Option<Arc<RequestorEndpoint>> {
        let mut slot = lock(&self.node);
        let node = slot.as_mut()?;
        if self.links.len() > 0 {
            node.idle = None;
            return None;
        }
        let since = *node.idle.get_or_insert(now);
        if now.duration_since(since) < LINGER {
            return None;
        }
        let node = slot.take()?;
        let state = node.state.borrow().clone();
        match state {
            BindState::Bound(ep) => Some(ep),
            _ => None,
        }
    }

    async fn local_call<T>(
        &self,
        call: impl FnOnce(oneshot::Sender<T>) -> LocalCall,
    ) -> Result<T, String> {
        let (reply, rx) = oneshot::channel();
        self.local
            .send(call(reply))
            .await
            .map_err(|_| "net service stopped".to_string())?;
        rx.await.map_err(|_| "net service stopped".to_string())
    }

    /// `ConnectEndpoint` for the link with our `ticket`: the address of the
    /// ExeUnit's endpoint, checked.
    async fn offer(&self, link: &Link, ticket: String) -> Result<EndpointAddr, String> {
        let offer = self
            .local_call(|reply| LocalCall::Connect {
                requestor: link.requestor,
                provider: link.provider,
                activity_id: link.activity_id.clone(),
                ticket,
                reply,
            })
            .await??
            .ok_or("the provider has none")?;
        check_offer(link, &offer, SystemTime::now())
    }

    /// Whether the agreement may still have activities. When the market
    /// cannot tell, it may.
    async fn approved(&self, agreement_id: &str) -> bool {
        let approved = self
            .local_call(|reply| LocalCall::Approved {
                agreement_id: agreement_id.to_string(),
                reply,
            })
            .await;
        approved.ok().flatten().unwrap_or(true)
    }
}

async fn bound(mut state: watch::Receiver<BindState>) -> Result<Arc<RequestorEndpoint>, String> {
    let state = state
        .wait_for(|s| !matches!(s, BindState::Binding))
        .await
        .map_err(|_| "endpoint task ended".to_string())?;
    match &*state {
        BindState::Bound(ep) => Ok(ep.clone()),
        BindState::Failed(e) => Err(e.clone()),
        BindState::Binding => Err("not bound".into()),
    }
}

/// Runs a link until it is stopped or given up, then drops it.
async fn keep_connected(
    requestor: Arc<Requestor>,
    node: watch::Receiver<BindState>,
    link: Arc<Link>,
) {
    let ep = tokio::select! {
        _ = link.stopped() => None,
        ep = bound(node) => match ep {
            Ok(ep) => Some(ep),
            Err(e) => {
                log::debug!(
                    "Net: ExeUnit of activity {} not dialed, no endpoint: {e}",
                    link.activity_id
                );
                None
            }
        },
    };
    if let Some(ep) = ep {
        dial(&requestor, &ep, &link).await;
    }
    link.stop();
    requestor.links.remove_link(&link);
    log::info!(
        "Net: no longer dialing the ExeUnit of activity {}; calls of linked activities so far: {}",
        link.activity_id,
        counters()
    );
}

/// Keeps a connection to the link's ExeUnit until the link is stopped.
/// Asks the provider for the endpoint (`ConnectEndpoint`) first, and again
/// when the ExeUnit closed the connection, dials keep failing, or our
/// ticket changed since; at most once per lost connection. Without an
/// endpoint from the provider, gives up, and the activity's calls go to the
/// provider. Dials, and after a failure or a close redials after 1, 2, 4 …
/// 60 s. The only place that dials an ExeUnit endpoint.
async fn dial(requestor: &Arc<Requestor>, ep: &RequestorEndpoint, link: &Arc<Link>) {
    let mut backoff = Duration::from_secs(1);
    let mut failures = 0;
    let mut closed_by_peer = false;
    // The ExeUnit's address, and our ticket the ExeUnit was given.
    let mut target: Option<(EndpointAddr, String)> = None;
    // Whether the provider was asked again since the last connection.
    let mut asked = false;
    let mut first = true;
    loop {
        if link.is_stopped() {
            return;
        }
        let ticket = ep.ticket().await;
        let moved = target.as_ref().is_some_and(|(_, sent)| *sent != ticket);
        let again = target.is_some();
        if !again || closed_by_peer || failures >= REFRESH_AFTER || moved {
            if again && asked {
                log::info!(
                    "Net: ExeUnit of activity {} unreachable; its calls go to the provider",
                    link.activity_id
                );
                return;
            }
            log::debug!(
                "Net: asking the provider for the endpoint of activity {} (again {again}, closed {closed_by_peer}, failed dials {failures}, our addresses changed {moved})",
                link.activity_id
            );
            let offer = tokio::select! {
                _ = link.stopped() => return,
                offer = requestor.offer(link, ticket.clone()) => offer,
            };
            match offer {
                Ok(addr) => {
                    if again {
                        COUNTERS.refreshed();
                        asked = true;
                    }
                    target = Some((addr, ticket));
                    (failures, closed_by_peer) = (0, false);
                }
                Err(e) => {
                    log::info!(
                        "Net: no endpoint of activity {} from the provider: {e}; its calls go to the provider",
                        link.activity_id
                    );
                    return;
                }
            }
        }
        let Some((addr, _)) = target.clone() else {
            return;
        };
        if !std::mem::take(&mut first) {
            COUNTERS.redial();
        }
        let dialed = tokio::select! {
            _ = link.stopped() => return,
            dialed = tokio::time::timeout(DIAL_TIMEOUT, ep.connect(addr)) => dialed,
        };
        match dialed {
            Ok(Ok(conn)) => {
                log::info!(
                    "Net: connected to the ExeUnit of activity {} ({:?} path)",
                    link.activity_id,
                    path_of(&conn)
                );
                link.set_conn(Some(conn.clone()));
                (failures, asked) = (0, false);
                let since = Instant::now();
                tokio::select! {
                    _ = link.stopped() => {
                        conn.close(codes::CANCELLED, b"link dropped");
                        return;
                    }
                    _ = conn.closed() => {}
                }
                link.set_conn(None);
                closed_by_peer = matches!(
                    conn.close_reason(),
                    Some(ConnectionError::ApplicationClosed(_))
                );
                log::info!(
                    "Net: connection to the ExeUnit of activity {} closed{}",
                    link.activity_id,
                    if closed_by_peer {
                        " by the ExeUnit"
                    } else {
                        ""
                    }
                );
                if since.elapsed() >= STABLE {
                    backoff = Duration::from_secs(1);
                }
                if !requestor.approved(&link.agreement_id).await {
                    log::info!(
                        "Net: agreement of activity {} ended; its link is dropped",
                        link.activity_id
                    );
                    return;
                }
            }
            Ok(Err(e)) => {
                log::debug!(
                    "Net: dialing the ExeUnit of activity {} failed: {e}",
                    link.activity_id
                );
                failures += 1;
            }
            Err(_) => {
                log::debug!(
                    "Net: dialing the ExeUnit of activity {} timed out",
                    link.activity_id
                );
                failures += 1;
            }
        }
        tokio::select! {
            _ = link.stopped() => return,
            _ = tokio::time::sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

/// Closes the endpoint once it has had no links for [`LINGER`].
async fn sweep(requestor: Weak<Requestor>) {
    let mut tick = tokio::time::interval(SWEEP_INTERVAL);
    loop {
        tick.tick().await;
        let Some(requestor) = requestor.upgrade() else {
            return;
        };
        if let Some(ep) = requestor.idle_endpoint(Instant::now()) {
            log::info!(
                "Net: endpoint {} of the ExeUnit links closed, no links for {}s",
                ep.id().fmt_short(),
                LINGER.as_secs()
            );
            ep.close().await;
        }
    }
}

/// Answers the links' calls on the net thread, until the requestor side is
/// gone.
async fn serve_local(mut rx: mpsc::Receiver<LocalCall>) {
    while let Some(call) = rx.recv().await {
        tokio::task::spawn_local(answer(call));
    }
}

async fn answer(call: LocalCall) {
    match call {
        LocalCall::Connect {
            requestor,
            provider,
            activity_id,
            ticket,
            reply,
        } => {
            let ask = net::from(requestor)
                .to(provider)
                .service(activity::BUS_ID)
                .send(ConnectEndpoint {
                    activity_id,
                    ticket,
                    versions: vec![CALLS_VERSION],
                });
            let offer = match tokio::time::timeout(CONNECT_ENDPOINT_TIMEOUT, ask).await {
                Ok(Ok(Ok(offer))) => Ok(offer),
                Ok(Ok(Err(e))) => Err(e.to_string()),
                // An older provider does not know the call.
                Ok(Err(e)) => Err(e.to_string()),
                Err(_) => Err("no answer".into()),
            };
            let _ = reply.send(offer);
        }
        LocalCall::Approved {
            agreement_id,
            reply,
        } => {
            let get = typed::service(market::local::BUS_ID)
                .send(market::GetAgreement::as_requestor(agreement_id));
            let approved = match tokio::time::timeout(LOCAL_CALL, get).await {
                Ok(Ok(Ok(agreement))) => Some(agreement.state == AgreementState::Approved),
                _ => None,
            };
            let _ = reply.send(approved);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ya_data_channel::endpoint::encode_ticket;
    use ya_data_channel::iroh::{SecretKey, TransportAddr};
    use ya_data_channel::voucher::testing::TestSigner;
    use ya_data_channel::voucher::Voucher;

    /// The provider `P`, the requestor `R` and an ExeUnit endpoint.
    struct Parties {
        signer: TestSigner,
        p: NodeId,
        r: NodeId,
        key: SecretKey,
    }

    impl Parties {
        fn new() -> Self {
            let signer = TestSigner::new();
            let p = signer.generate();
            Parties {
                signer,
                p,
                r: NodeId::from([2u8; 20]),
                key: SecretKey::generate(),
            }
        }

        fn link(&self) -> Arc<Link> {
            Link::new("activity".into(), "agreement".into(), self.r, self.p)
        }

        fn ticket(&self, key: &SecretKey) -> String {
            let addr = EndpointAddr::from_parts(
                key.public(),
                [TransportAddr::Ip("127.0.0.1:1234".parse().unwrap())],
            );
            encode_ticket(&addr)
        }

        fn voucher(&self, edit: impl FnOnce(&mut Voucher)) -> Voucher {
            let mut v = Voucher::exe_unit(
                self.p,
                self.r,
                "agreement",
                "activity",
                *self.key.public().as_bytes(),
                SystemTime::now(),
            );
            edit(&mut v);
            v
        }

        fn signed(&self, v: &Voucher, by: NodeId) -> Vec<u8> {
            let payload = v.encode();
            let sig = self.signer.sign(by, &Voucher::digest_of(&payload)).unwrap();
            SignedVoucher::assemble(payload, sig)
        }

        fn offer(&self) -> EndpointOffer {
            EndpointOffer {
                voucher: self.signed(&self.voucher(|_| {}), self.p),
                ticket: self.ticket(&self.key),
                versions: vec![CALLS_VERSION],
            }
        }
    }

    /// The voucher binds the endpoint to the agreement's parties, the
    /// agreement and the activity; the ticket must be of the vouched
    /// endpoint.
    #[test]
    fn offers_checked() {
        let k = Parties::new();
        let now = SystemTime::now();
        let addr = check_offer(&k.link(), &k.offer(), now).unwrap();
        assert_eq!(addr.id, k.key.public());

        let other = k.signer.generate();
        let with_voucher = |edit: fn(&mut Voucher), by: Option<NodeId>| {
            let v = k.voucher(edit);
            EndpointOffer {
                voucher: k.signed(&v, by.unwrap_or(k.p)),
                ..k.offer()
            }
        };
        let link_of = |edit: fn(&mut (String, String, NodeId, NodeId))| {
            let mut parts = ("activity".to_string(), "agreement".to_string(), k.r, k.p);
            edit(&mut parts);
            Link::new(parts.0, parts.1, parts.2, parts.3)
        };
        let refused = [
            (
                "no common version",
                k.link(),
                EndpointOffer {
                    versions: vec![2],
                    ..k.offer()
                },
            ),
            (
                "not a voucher",
                k.link(),
                EndpointOffer {
                    voucher: vec![1, 2, 3],
                    ..k.offer()
                },
            ),
            (
                "signed by another node",
                k.link(),
                with_voucher(|_| {}, Some(other)),
            ),
            (
                "not for an ExeUnit",
                k.link(),
                with_voucher(|v| v.role = VoucherRole::RequestorAgent, None),
            ),
            (
                "of another provider",
                link_of(|l| l.3 = NodeId::from([4u8; 20])),
                k.offer(),
            ),
            (
                "for another requestor",
                link_of(|l| l.2 = NodeId::from([3u8; 20])),
                k.offer(),
            ),
            (
                "of another agreement",
                link_of(|l| l.1 = "other".into()),
                k.offer(),
            ),
            (
                "of another activity",
                link_of(|l| l.0 = "other".into()),
                k.offer(),
            ),
            (
                "expired",
                k.link(),
                with_voucher(
                    |v| {
                        v.issued_at -= 7200;
                        v.expires_at -= 7200;
                    },
                    None,
                ),
            ),
            (
                "not a ticket",
                k.link(),
                EndpointOffer {
                    ticket: "endpoint123".into(),
                    ..k.offer()
                },
            ),
            (
                "a ticket of another endpoint than the voucher's",
                k.link(),
                EndpointOffer {
                    ticket: k.ticket(&SecretKey::generate()),
                    ..k.offer()
                },
            ),
        ];
        for (case, link, offer) in refused {
            assert!(check_offer(&link, &offer, now).is_err(), "{}", case);
        }
    }

    /// Switched off, or no common version: refused before anything is
    /// started.
    #[test]
    fn nothing_started_for_refused_links() {
        let k = Parties::new();
        let config = Config::of(&super::super::config_answer(&Default::default()).unwrap());
        let msg = ConnectExeUnitLink {
            activity_id: "activity".into(),
            agreement_id: "agreement".into(),
            requestor_id: k.r,
            provider_id: k.p,
            versions: vec![CALLS_VERSION],
        };
        assert!(start_link(Err("off"), &msg).is_err());
        let old = ConnectExeUnitLink {
            versions: vec![1, 2],
            ..msg
        };
        assert!(start_link(Ok(&config), &old).is_err());
        assert!(lock(&REQUESTOR).is_none());
        assert!(link_for(k.r, k.p, &format!("/net/{}/exeunit/activity/Exec", k.p)).is_none());
    }
}
