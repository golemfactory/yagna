//! ExeUnit endpoints (`ya_data_channel::exeunit`): the requestor sends the
//! allowlisted calls of an activity straight to its ExeUnit.
//!
//! Provider side, `/local/activity/RegisterEndpoint`: before it reports
//! `Initialized`, an ExeUnit registers its endpoint's ticket. The `Create`
//! answer says the ExeUnit has an endpoint only if the `Initialized` report
//! repeats the registration ID; otherwise the registration is dropped (the
//! ExeUnit gave up on its endpoint).
//!
//! While the endpoint runs, the ExeUnit passes each new ticket
//! (`/local/activity/UpdateEndpoint`); the provider keeps the latest until
//! the endpoint closes or the activity ends. The agreement's requestor
//! connects with `/public/activity/ConnectActivityEndpoint`: the ExeUnit
//! admits the requestor's endpoint and opens its NAT toward it
//! (`AdmitRequestorEndpoint`), and then the provider identity vouches for
//! the ExeUnit's endpoint in the answer. Nothing here fails an activity:
//! without the endpoint, calls take the provider's yagna.
//!
//! Requestor side: on a `Create` answer that says the ExeUnit has an
//! endpoint, the net connects the link (`ConnectExeUnitLink`) before the
//! activity ID goes back, for at most [`EXEUNIT_LINK_CONNECT_BOUND`].
//! Destroying the activity drops the link (`RevokeExeUnitEndpoint`).
//! Without a link the calls go through the provider's yagna, as before.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};

use ya_client_model::activity::State;
use ya_client_model::market::agreement::State as AgreementState;
use ya_client_model::market::{Agreement, Role};
use ya_client_model::NodeId;
use ya_core_model::activity::local::{
    AdmitRequestorEndpoint, RegisterEndpoint, RegisterEndpointResult, UpdateEndpoint,
};
use ya_core_model::activity::{
    self, ConnectEndpoint, EndpointOffer, ExeUnitEndpoint, RpcMessageError,
};
use ya_core_model::net::local::{
    ConnectExeUnitLink, GetDataChannelConfig, RevokeExeUnitEndpoint, EXEUNIT_LINK_CONNECT_BOUND,
};
use ya_core_model::{identity, net};
use ya_data_channel::endpoint::decode_ticket;
use ya_data_channel::exeunit::CALLS_VERSION;
use ya_data_channel::voucher::{SignedVoucher, Voucher};
use ya_persistence::executor::DbExecutor;
use ya_service_bus::typed::ServiceBinder;
use ya_service_bus::{typed as bus, RpcEndpoint};

use crate::common::{
    authorize_activity_initiator, get_agreement, get_agreement_id, get_persisted_state,
    RpcMessageResult,
};

/// Registrations kept at once; registrations beyond are refused.
const MAX_OFFERS: usize = 4096;
/// A registration not confirmed by `Initialized` by then is dropped.
const OFFER_TTL: Duration = Duration::from_secs(600);
/// Each local call while registering; creation does not wait longer.
const LOCAL_CALL: Duration = Duration::from_secs(2);
/// The ExeUnit's answer to `AdmitRequestorEndpoint`.
const ADMIT_TIMEOUT: Duration = Duration::from_secs(3);

static OFFERS: LazyLock<Offers> = LazyLock::new(Offers::default);

pub fn bind_gsb(db: &DbExecutor) {
    ServiceBinder::new(activity::local::BUS_ID, db, ())
        .bind(register_endpoint_gsb)
        .bind(update_endpoint_gsb);
    // Public, for the agreement's requestor.
    ServiceBinder::new(activity::BUS_ID, db, ()).bind(connect_endpoint_gsb);
}

/// `voucher` signed by its principal `p` through the identity service.
async fn sign_voucher(voucher: &Voucher, p: NodeId) -> Result<Vec<u8>, String> {
    let payload = voucher.encode();
    let signature = bus::service(identity::BUS_ID)
        .send(identity::Sign {
            node_id: p,
            payload: Voucher::digest_of(&payload).to_vec(),
        })
        .await
        .map_err(|e| format!("signing the voucher: {e}"))?
        .map_err(|e| format!("signing the voucher: {e}"))?;
    Ok(SignedVoucher::assemble(payload, signature))
}

/// What `GetDataChannelConfig` of the local net says about ExeUnit
/// endpoints (`YA_EXEUNIT_ENDPOINT`).
async fn enabled() -> Result<bool, String> {
    let config = bus::service(net::local::BUS_ID).send(GetDataChannelConfig {});
    match tokio::time::timeout(LOCAL_CALL, config).await {
        Ok(Ok(Ok(config))) => Ok(config.exeunit_endpoint),
        Ok(Ok(Err(e))) => Err(e.to_string()),
        // Another net backend.
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("net did not answer".into()),
    }
}

/// The iroh endpoint ID of a registered endpoint: what a voucher for it
/// covers. The same in every ticket of one endpoint.
type Subject = [u8; 32];

/// A ticket of an endpoint, checked, and its endpoint.
fn ticket_subject(ticket: &str) -> Result<Subject, String> {
    let addr = decode_ticket(ticket).map_err(|e| format!("ExeUnit ticket: {e}"))?;
    Ok(*addr.id.as_bytes())
}

/// A registered endpoint.
#[derive(Clone)]
struct Registered {
    id: String,
    subject: Subject,
    /// The latest ticket; `None` once the endpoint closed.
    ticket: Option<String>,
}

enum Slot {
    /// Being checked.
    Pending,
    Offered(Registered),
    /// `Initialized` repeated the ID: the `Create` answer says so once, and
    /// the requestor may connect until the endpoint closes or the activity
    /// ends.
    Confirmed {
        endpoint: Registered,
        taken: bool,
    },
    /// Refused or dropped: no second registration.
    Spent,
}

struct Entry {
    slot: Slot,
    since: Instant,
}

impl Entry {
    /// Whether the entry is still of use, for the bound of [`Offers`].
    fn live(&self, now: Instant) -> bool {
        match &self.slot {
            Slot::Pending | Slot::Offered(_) => now.duration_since(self.since) < OFFER_TTL,
            Slot::Confirmed { endpoint, .. } => endpoint.ticket.is_some(),
            Slot::Spent => false,
        }
    }
}

/// The provider's registered endpoints, by activity.
#[derive(Default)]
pub(crate) struct Offers(Mutex<HashMap<String, Entry>>);

impl Offers {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Entry>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The first registration of an activity; `false` for any later one.
    fn reserve(&self, activity_id: &str, now: Instant) -> bool {
        let mut map = self.lock();
        if map.contains_key(activity_id) {
            return false;
        }
        if map.len() >= MAX_OFFERS {
            map.retain(|_, e| e.live(now));
            if map.len() >= MAX_OFFERS {
                return false;
            }
        }
        map.insert(
            activity_id.to_string(),
            Entry {
                slot: Slot::Pending,
                since: now,
            },
        );
        true
    }

    fn offer(&self, activity_id: &str, endpoint: Registered) {
        if let Some(e) = self.lock().get_mut(activity_id) {
            if matches!(e.slot, Slot::Pending) {
                e.slot = Slot::Offered(endpoint);
            }
        }
    }

    fn spend(&self, activity_id: &str) {
        if let Some(e) = self.lock().get_mut(activity_id) {
            e.slot = Slot::Spent;
        }
    }

    /// A state reported by the ExeUnit, before it is stored.
    pub(crate) fn on_state(&self, activity_id: &str, state: State, registration: Option<&str>) {
        let mut map = self.lock();
        match state {
            State::Initialized => {
                let Some(e) = map.get_mut(activity_id) else {
                    return;
                };
                e.slot = match std::mem::replace(&mut e.slot, Slot::Spent) {
                    Slot::Offered(endpoint) if Some(endpoint.id.as_str()) == registration => {
                        Slot::Confirmed {
                            endpoint,
                            taken: false,
                        }
                    }
                    confirmed @ Slot::Confirmed { .. } => confirmed,
                    _ => Slot::Spent,
                };
            }
            State::Terminated => {
                map.remove(activity_id);
            }
            _ => {}
        }
    }

    /// For the `Create` answer, once: the ExeUnit's endpoint, if it was
    /// confirmed and is open. Any other entry is dropped.
    pub(crate) fn take(&self, activity_id: &str) -> Option<ExeUnitEndpoint> {
        let mut map = self.lock();
        let e = map.get_mut(activity_id)?;
        if let Slot::Confirmed { endpoint, taken } = &mut e.slot {
            if std::mem::replace(taken, true) || endpoint.ticket.is_none() {
                return None;
            }
            return Some(ExeUnitEndpoint {
                versions: vec![CALLS_VERSION],
            });
        }
        map.remove(activity_id);
        None
    }

    /// `Create` failed: the activity will not be used.
    pub(crate) fn forget(&self, activity_id: &str) {
        self.lock().remove(activity_id);
    }

    /// A new ticket of the registered endpoint, or `None` if the endpoint
    /// closed. A ticket of another endpoint is refused, and none is taken
    /// once the endpoint closed.
    fn update(
        &self,
        activity_id: &str,
        registration_id: Option<&str>,
        ticket: Option<String>,
    ) -> Result<(), String> {
        // Checked before the lock is taken.
        let subject = ticket.as_deref().map(ticket_subject).transpose()?;
        let mut map = self.lock();
        let endpoint = match map.get_mut(activity_id).map(|e| &mut e.slot) {
            Some(Slot::Offered(endpoint)) | Some(Slot::Confirmed { endpoint, .. })
                if registration_id.is_none_or(|id| endpoint.id == id) =>
            {
                endpoint
            }
            _ => return Err("no such registration".into()),
        };
        if subject.is_some_and(|s| s != endpoint.subject) {
            return Err("the ticket of another endpoint".into());
        }
        if endpoint.ticket.is_none() && ticket.is_some() {
            return Err("the endpoint closed".into());
        }
        endpoint.ticket = ticket;
        Ok(())
    }

    /// The confirmed endpoint and its latest ticket, unless it closed.
    fn current(&self, activity_id: &str) -> Option<(Subject, String)> {
        match self.lock().get(activity_id).map(|e| &e.slot) {
            Some(Slot::Confirmed { endpoint, .. }) => endpoint
                .ticket
                .clone()
                .map(|ticket| (endpoint.subject, ticket)),
            _ => None,
        }
    }
}

/// Provider: the state an ExeUnit reports, before it is stored (so that
/// `Create`, which waits for `Initialized`, finds the endpoint confirmed).
pub(crate) fn on_state(activity_id: &str, state: State, registration: Option<&str>) {
    OFFERS.on_state(activity_id, state, registration)
}

/// Provider: the endpoint for the `Create` answer, if one was confirmed.
pub(crate) fn take_offer(activity_id: &str) -> Option<ExeUnitEndpoint> {
    OFFERS.take(activity_id)
}

/// Provider: `Create` failed.
pub(crate) fn forget(activity_id: &str) {
    OFFERS.forget(activity_id)
}

fn unavailable(reason: impl Into<String>) -> RegisterEndpointResult {
    RegisterEndpointResult::Unavailable {
        reason: reason.into(),
    }
}

/// Why a registration in this state is refused, if it is.
fn refusal(versions: &[u16], state: State) -> Result<(), String> {
    if !versions.contains(&CALLS_VERSION) {
        return Err("no common protocol version".into());
    }
    if state != State::New {
        return Err(format!("activity is {state:?}, not New"));
    }
    Ok(())
}

/// The voucher of the provider `P` of `agreement` for the ExeUnit's
/// endpoint.
fn endpoint_voucher(
    agreement: &Agreement,
    activity_id: &str,
    subject: Subject,
    now: SystemTime,
) -> Result<Voucher, String> {
    if agreement.state != AgreementState::Approved {
        return Err("agreement not approved".into());
    }
    Ok(Voucher::exe_unit(
        *agreement.provider_id(),
        *agreement.requestor_id(),
        &agreement.agreement_id,
        activity_id,
        subject,
        now,
    ))
}

fn registration_id() -> String {
    use rand::Rng;
    hex::encode(rand::thread_rng().gen::<[u8; 16]>())
}

/// Called by an ExeUnit of this provider. Authorized like `SetState`: by
/// knowing the activity ID.
async fn register_endpoint_gsb(
    db: DbExecutor,
    _caller: String,
    msg: RegisterEndpoint,
) -> RpcMessageResult<RegisterEndpoint> {
    let activity_id = msg.activity_id.clone();
    let result = register_endpoint(&db, &OFFERS, msg).await;
    match &result {
        Ok(RegisterEndpointResult::Registered { .. }) => {
            log::info!("ExeUnit endpoint of activity {activity_id} registered")
        }
        Ok(RegisterEndpointResult::Unavailable { reason }) => {
            log::info!("ExeUnit endpoint of activity {activity_id} refused: {reason}")
        }
        Err(e) => log::debug!("ExeUnit endpoint of activity {activity_id}: {e}"),
    }
    result
}

async fn register_endpoint(
    db: &DbExecutor,
    offers: &Offers,
    msg: RegisterEndpoint,
) -> Result<RegisterEndpointResult, RpcMessageError> {
    match enabled().await {
        Ok(true) => {}
        Ok(false) => return Ok(unavailable("ExeUnit endpoints disabled")),
        Err(e) => return Ok(unavailable(format!("no ExeUnit endpoints: {e}"))),
    }
    let not_found = |_| RpcMessageError::NotFound(format!("activity {}", msg.activity_id));
    let state = get_persisted_state(db, &msg.activity_id)
        .await
        .map_err(not_found)?;
    if let Err(reason) = refusal(&msg.versions, state.state.0) {
        return Ok(unavailable(reason));
    }
    if !offers.reserve(&msg.activity_id, Instant::now()) {
        return Ok(unavailable("endpoint already registered"));
    }
    match ticket_subject(&msg.ticket) {
        Ok(subject) => {
            let id = registration_id();
            let endpoint = Registered {
                id: id.clone(),
                subject,
                ticket: Some(msg.ticket),
            };
            offers.offer(&msg.activity_id, endpoint);
            Ok(RegisterEndpointResult::Registered {
                registration_id: id,
            })
        }
        Err(reason) => {
            offers.spend(&msg.activity_id);
            Ok(unavailable(reason))
        }
    }
}

/// Called by the ExeUnit for each new ticket of its endpoint, and when it
/// closes. Authorized by the registration ID.
async fn update_endpoint_gsb(
    _db: DbExecutor,
    _caller: String,
    msg: UpdateEndpoint,
) -> RpcMessageResult<UpdateEndpoint> {
    let activity_id = &msg.activity_id;
    let closed = msg.ticket.is_none();
    match OFFERS.update(activity_id, Some(&msg.registration_id), msg.ticket) {
        Ok(()) if closed => {
            log::debug!("ExeUnit endpoint of activity {activity_id} closed");
            Ok(())
        }
        Ok(()) => {
            log::debug!("ExeUnit endpoint of activity {activity_id}: new ticket");
            Ok(())
        }
        Err(e) => {
            log::debug!("ExeUnit endpoint of activity {activity_id}: {e}");
            Err(RpcMessageError::BadRequest(e))
        }
    }
}

/// The requestor's call: the ExeUnit admits the requestor's endpoint, and
/// the answer is the ExeUnit's endpoint with a new voucher. Authorized like
/// `GetState`.
async fn connect_endpoint_gsb(
    db: DbExecutor,
    caller: String,
    msg: ConnectEndpoint,
) -> RpcMessageResult<ConnectEndpoint> {
    let activity_id = msg.activity_id.clone();
    let offer = connect_endpoint(&db, &OFFERS, caller, msg).await;
    match &offer {
        Ok(Some(_)) => {
            log::debug!("ExeUnit endpoint of activity {activity_id}: requestor admitted")
        }
        Ok(None) => log::debug!("ExeUnit endpoint of activity {activity_id}: none to connect to"),
        Err(e) => log::debug!("ExeUnit endpoint of activity {activity_id}: connect: {e}"),
    }
    offer
}

async fn connect_endpoint(
    db: &DbExecutor,
    offers: &Offers,
    caller: String,
    msg: ConnectEndpoint,
) -> RpcMessageResult<ConnectEndpoint> {
    let activity_id = &msg.activity_id;
    authorize_activity_initiator(db, caller, activity_id, Role::Provider).await?;
    if !msg.versions.contains(&CALLS_VERSION) {
        return Ok(None);
    }
    decode_ticket(&msg.ticket)
        .map_err(|e| RpcMessageError::BadRequest(format!("requestor ticket: {e}")))?;
    let Some((subject, _)) = offers.current(activity_id) else {
        return Ok(None);
    };
    let agreement_id = get_agreement_id(db, activity_id).await?;
    let agreement = get_agreement(&agreement_id, Role::Provider).await?;
    if let Err(e) = endpoint_voucher(&agreement, activity_id, subject, SystemTime::now()) {
        log::debug!("ExeUnit endpoint of activity {activity_id} not offered: {e}");
        return Ok(None);
    }

    let admit =
        bus::service(activity::exeunit::local_bus_id(activity_id)).send(AdmitRequestorEndpoint {
            activity_id: activity_id.clone(),
            ticket: msg.ticket,
        });
    let ticket = match tokio::time::timeout(ADMIT_TIMEOUT, admit).await {
        Ok(Ok(Ok(ticket))) => ticket,
        Ok(Ok(Err(e))) => {
            log::debug!("ExeUnit endpoint of activity {activity_id} not admitting: {e}");
            let _ = offers.update(activity_id, None, None);
            return Ok(None);
        }
        // The ExeUnit is gone.
        Ok(Err(e)) => {
            log::debug!("ExeUnit endpoint of activity {activity_id}: no ExeUnit: {e}");
            let _ = offers.update(activity_id, None, None);
            return Ok(None);
        }
        Err(_) => return Err(RpcMessageError::Timeout),
    };
    offers
        .update(activity_id, None, Some(ticket.clone()))
        .map_err(|e| RpcMessageError::Service(format!("ExeUnit answer: {e}")))?;

    let voucher = endpoint_voucher(&agreement, activity_id, subject, SystemTime::now())
        .map_err(RpcMessageError::Service)?;
    let voucher = sign_voucher(&voucher, *agreement.provider_id())
        .await
        .map_err(RpcMessageError::Service)?;
    Ok(Some(EndpointOffer {
        voucher,
        ticket,
        versions: vec![CALLS_VERSION],
    }))
}

/// Requestor: the provider created the activity. An answer that says the
/// ExeUnit has an endpoint (a provider with the feature on) has the net
/// connect the link, for at most [`EXEUNIT_LINK_CONNECT_BOUND`]; a bare
/// activity ID (an older provider, or the feature off) changes nothing.
pub(crate) async fn on_created(agreement: &Agreement, created: &activity::CreateResponseCompat) {
    if let Some(endpoint) = created.endpoint() {
        connect(agreement, created.activity_id(), endpoint).await;
    }
}

/// Requestor: has the net connect the link to the ExeUnit, and waits until
/// it is connected or the bound has passed. Logs any failure: the calls
/// then go to the provider, until the link comes up.
async fn connect(agreement: &Agreement, activity_id: &str, endpoint: &ExeUnitEndpoint) {
    let connect = bus::service(net::local::BUS_ID).send(ConnectExeUnitLink {
        activity_id: activity_id.to_string(),
        agreement_id: agreement.agreement_id.clone(),
        requestor_id: *agreement.requestor_id(),
        provider_id: *agreement.provider_id(),
        versions: endpoint.versions.clone(),
    });
    let connected = match tokio::time::timeout(EXEUNIT_LINK_CONNECT_BOUND, connect).await {
        Ok(Ok(Ok(connected))) => Ok(connected),
        Ok(Ok(Err(e))) => Err(e.to_string()),
        // Another net backend.
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Ok(false),
    };
    match connected {
        Ok(true) => log::info!("ExeUnit link of activity {activity_id} connected"),
        Ok(false) => log::info!(
            "ExeUnit link of activity {activity_id} not connected within {} s; calls go to the provider until it is",
            EXEUNIT_LINK_CONNECT_BOUND.as_secs()
        ),
        Err(e) => log::info!(
            "ExeUnit endpoint of activity {activity_id} not used: {e}; calls go to the provider"
        ),
    }
}

/// Requestor: the activity was destroyed (or its destroy failed); the net
/// drops its link and stops dialing. Sent for every activity, as nothing
/// here keeps which ones have a link: the net answers at once when it has
/// none, starts nothing and sends nothing to other nodes.
pub(crate) async fn revoke(activity_id: &str) {
    let revoke = bus::service(net::local::BUS_ID).send(RevokeExeUnitEndpoint {
        activity_id: activity_id.to_string(),
    });
    match tokio::time::timeout(LOCAL_CALL, revoke).await {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(e))) => log::debug!("ExeUnit endpoint of activity {activity_id}: revoke: {e}"),
        Ok(Err(e)) => log::debug!("ExeUnit endpoint of activity {activity_id}: revoke: {e}"),
        Err(_) => log::debug!("ExeUnit endpoint of activity {activity_id}: revoke timed out"),
    }
}

/// Tests that bind services on the bus, which is one for the process, run
/// one at a time.
#[cfg(test)]
static BUS_TESTS: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(Default::default);

#[cfg(test)]
mod link_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::UNIX_EPOCH;
    use ya_core_model::market;
    use ya_data_channel::endpoint::encode_ticket;
    use ya_data_channel::iroh::{EndpointAddr, SecretKey, TransportAddr};
    use ya_data_channel::voucher::testing::TestSigner;
    use ya_data_channel::voucher::VOUCHER_LIFETIME;

    use crate::common::set_persisted_state;
    use crate::dao::ActivityDao;
    use ya_client_model::activity::{ActivityState, StatePair};

    fn unix(t: SystemTime) -> u64 {
        t.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
    }

    /// A ticket of the endpoint of `key` at `port` on a documentation
    /// address.
    fn ticket(key: &SecretKey, port: u16) -> String {
        encode_ticket(&EndpointAddr::from_parts(
            key.public(),
            [TransportAddr::Ip(([192, 0, 2, 1], port).into())],
        ))
    }

    fn registered(key: &SecretKey, id: &str) -> Registered {
        Registered {
            id: id.into(),
            subject: *key.public().as_bytes(),
            ticket: Some(ticket(key, 1)),
        }
    }

    fn flag() -> Option<ExeUnitEndpoint> {
        Some(ExeUnitEndpoint {
            versions: vec![CALLS_VERSION],
        })
    }

    #[test]
    fn refusals() {
        assert!(refusal(&[CALLS_VERSION], State::New).is_ok());
        assert!(refusal(&[1, CALLS_VERSION], State::New).is_ok());
        // No common version, or not before `Initialized`.
        assert!(refusal(&[1], State::New).is_err());
        assert!(refusal(&[], State::New).is_err());
        for state in [
            State::Initialized,
            State::Deployed,
            State::Ready,
            State::Unresponsive,
            State::Terminated,
        ] {
            assert!(refusal(&[CALLS_VERSION], state).is_err(), "{:?}", state);
        }
    }

    #[test]
    fn offer_confirmed_by_its_registration() {
        let key = SecretKey::generate();
        let o = Offers::default();
        let now = Instant::now();
        assert!(o.reserve("a", now));
        // Once per activity, also while the first is checked.
        assert!(!o.reserve("a", now));
        o.offer("a", registered(&key, "id1"));
        // Not before `Initialized`.
        o.on_state("a", State::New, None);
        assert!(o.current("a").is_none());
        o.on_state("a", State::Initialized, Some("id1"));
        assert_eq!(o.take("a"), flag());
        // Taken once; no second registration after that either, as the
        // activity is no longer `New`.
        assert_eq!(o.take("a"), None);
        assert!(!o.reserve("a", now));
        // Kept for the requestor until the activity ends.
        let (subject, current) = o.current("a").unwrap();
        assert_eq!(subject, *key.public().as_bytes());
        assert_eq!(current, ticket(&key, 1));
        o.on_state("a", State::Ready, None);
        assert!(o.current("a").is_some());
        o.on_state("a", State::Terminated, None);
        assert!(o.current("a").is_none());
    }

    #[test]
    fn offer_dropped_without_its_registration() {
        let key = SecretKey::generate();
        let now = Instant::now();
        for registration in [None, Some("other")] {
            let o = Offers::default();
            assert!(o.reserve("a", now));
            o.offer("a", registered(&key, "id1"));
            o.on_state("a", State::Initialized, registration);
            // A later report with the ID does not bring it back.
            o.on_state("a", State::Initialized, Some("id1"));
            assert_eq!(o.take("a"), None);
            assert!(o.current("a").is_none());
        }
        // Still being checked when `Initialized` came.
        let o = Offers::default();
        assert!(o.reserve("a", now));
        o.on_state("a", State::Initialized, Some("id1"));
        o.offer("a", registered(&key, "id1"));
        assert_eq!(o.take("a"), None);
        // Refused: no second try.
        let o = Offers::default();
        assert!(o.reserve("a", now));
        o.spend("a");
        assert!(!o.reserve("a", now));
        assert_eq!(o.take("a"), None);
        // Terminated before `Create` answered.
        let o = Offers::default();
        assert!(o.reserve("a", now));
        o.offer("a", registered(&key, "id1"));
        o.on_state("a", State::Terminated, None);
        assert_eq!(o.take("a"), None);
        // `Create` failed.
        let o = Offers::default();
        assert!(o.reserve("a", now));
        o.offer("a", registered(&key, "id1"));
        o.on_state("a", State::Initialized, Some("id1"));
        o.forget("a");
        assert_eq!(o.take("a"), None);
        assert!(o.current("a").is_none());
        // Closed before `Create` answered: the answer says nothing.
        let o = Offers::default();
        assert!(o.reserve("a", now));
        o.offer("a", registered(&key, "id1"));
        o.on_state("a", State::Initialized, Some("id1"));
        o.update("a", Some("id1"), None).unwrap();
        assert_eq!(o.take("a"), None);
    }

    #[test]
    fn offers_are_bounded() {
        let key = SecretKey::generate();
        let o = Offers::default();
        let now = Instant::now();
        for i in 0..MAX_OFFERS {
            assert!(o.reserve(&i.to_string(), now));
        }
        assert!(!o.reserve("x", now));
        // Old entries make room.
        assert!(o.reserve("x", now + OFFER_TTL));

        // Confirmed endpoints stay while they are open.
        let o = Offers::default();
        for i in 0..MAX_OFFERS {
            let a = i.to_string();
            assert!(o.reserve(&a, now));
            o.offer(&a, registered(&key, "id1"));
            o.on_state(&a, State::Initialized, Some("id1"));
        }
        assert!(!o.reserve("x", now + OFFER_TTL));
        // A closed one makes room.
        o.update("7", Some("id1"), None).unwrap();
        assert!(o.reserve("x", now + OFFER_TTL));
    }

    /// The ExeUnit's new tickets: the provider keeps the latest of its own
    /// endpoint, until it closed.
    #[test]
    fn tickets_of_the_endpoint() {
        let key = SecretKey::generate();
        let o = Offers::default();
        assert!(o.reserve("a", Instant::now()));
        o.offer("a", registered(&key, "id1"));
        let update =
            |registration: &str, ticket: Option<String>| o.update("a", Some(registration), ticket);
        // Also before `Initialized`.
        update("id1", Some(ticket(&key, 2))).unwrap();
        o.on_state("a", State::Initialized, Some("id1"));
        assert_eq!(o.current("a").unwrap().1, ticket(&key, 2));
        assert_eq!(o.take("a"), flag());

        // Another registration, another endpoint, a broken ticket, another
        // activity: refused.
        assert!(update("id2", Some(ticket(&key, 3))).is_err());
        assert!(update("id1", Some(ticket(&SecretKey::generate(), 3))).is_err());
        let mut broken = ticket(&key, 3);
        broken.truncate(broken.len() - 3);
        assert!(update("id1", Some(broken)).is_err());
        assert!(o.update("b", Some("id1"), None).is_err());
        assert_eq!(o.current("a").unwrap().1, ticket(&key, 2));
        // Without the registration ID: the ExeUnit's answer to an
        // admission, of the same endpoint only.
        o.update("a", None, Some(ticket(&key, 4))).unwrap();
        assert!(o
            .update("a", None, Some(ticket(&SecretKey::generate(), 4)))
            .is_err());
        assert_eq!(o.current("a").unwrap().1, ticket(&key, 4));

        // Closed: nothing to serve, and no ticket brings it back.
        update("id1", None).unwrap();
        assert!(o.current("a").is_none());
        assert!(update("id1", Some(ticket(&key, 5))).is_err());
    }

    /// Nothing goes to a router: a call to an address without a handler
    /// fails at once.
    fn no_router() {
        std::env::set_var("GSB_URL", "unix:/nonexistent/exeunit-endpoint-test.sock");
    }

    async fn db() -> DbExecutor {
        let db =
            DbExecutor::in_memory(&format!("exeunit-endpoint-{}", uuid::Uuid::new_v4())).unwrap();
        db.apply_migration(crate::db::migrations::MIGRATIONS)
            .unwrap();
        db
    }

    /// The handler's refusals: switch off, unknown activity, no common
    /// version, a second registration, not `New`, a ticket that is none.
    #[actix_rt::test]
    async fn register_endpoint_refusals() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use ya_core_model::net::local::DataChannelConfig;

        let _bus = BUS_TESTS.lock().await;
        no_router();

        let db = db().await;
        let on = Arc::new(AtomicBool::new(false));
        let switch = on.clone();
        let _ = bus::bind(net::local::BUS_ID, move |_: GetDataChannelConfig| {
            let exeunit_endpoint = switch.load(Ordering::SeqCst);
            async move {
                Ok(DataChannelConfig {
                    relay_urls: vec![],
                    relay_ca_pem: None,
                    transport: "auto".into(),
                    versions: vec![CALLS_VERSION],
                    exeunit_endpoint,
                    addresses: "public".into(),
                })
            }
        });
        let offers = Offers::default();
        let key = SecretKey::generate();
        let register = |activity_id: &str, ticket: String, versions: Vec<u16>| {
            register_endpoint(
                &db,
                &offers,
                RegisterEndpoint {
                    activity_id: activity_id.into(),
                    ticket,
                    versions,
                },
            )
        };
        let reason = |result: Result<RegisterEndpointResult, RpcMessageError>| match result {
            Ok(RegisterEndpointResult::Unavailable { reason }) => reason,
            Ok(RegisterEndpointResult::Registered { .. }) => panic!("registered"),
            Err(e) => panic!("{}", e),
        };
        let dao = db.as_dao::<ActivityDao>();
        dao.create_if_not_exists("a1", "agreement").await.unwrap();

        let refused = reason(register("a1", ticket(&key, 1), vec![CALLS_VERSION]).await);
        assert!(refused.contains("disabled"), "{}", refused);
        on.store(true, Ordering::SeqCst);
        assert!(matches!(
            register("unknown", ticket(&key, 1), vec![CALLS_VERSION]).await,
            Err(RpcMessageError::NotFound(_))
        ));
        let refused = reason(register("a1", ticket(&key, 1), vec![1, 2]).await);
        assert!(refused.contains("version"), "{}", refused);
        // Refusals so far leave the first registration open.
        assert!(offers.reserve("a1", Instant::now()));
        let refused = reason(register("a1", ticket(&key, 1), vec![CALLS_VERSION]).await);
        assert!(refused.contains("already"), "{}", refused);

        dao.create_if_not_exists("a2", "agreement").await.unwrap();
        let initialized = ActivityState::from(StatePair(State::Initialized, None));
        set_persisted_state(&db, "a2", initialized).await.unwrap();
        let refused = reason(register("a2", ticket(&key, 1), vec![CALLS_VERSION]).await);
        assert!(refused.contains("not New"), "{}", refused);
        assert!(offers.reserve("a2", Instant::now()));

        // Not a ticket: refused, and no second try.
        dao.create_if_not_exists("a3", "agreement").await.unwrap();
        let refused = reason(register("a3", "endpoint123".into(), vec![CALLS_VERSION]).await);
        assert!(refused.contains("ticket"), "{}", refused);
        let refused = reason(register("a3", ticket(&key, 1), vec![CALLS_VERSION]).await);
        assert!(refused.contains("already"), "{}", refused);

        dao.create_if_not_exists("a4", "agreement").await.unwrap();
        assert!(matches!(
            register("a4", ticket(&key, 1), vec![CALLS_VERSION]).await,
            Ok(RegisterEndpointResult::Registered { .. })
        ));
        assert_eq!(offers.lock()["a4"].slot_ticket(), Some(ticket(&key, 1)));
    }

    impl Entry {
        fn slot_ticket(&self) -> Option<String> {
            match &self.slot {
                Slot::Offered(r) | Slot::Confirmed { endpoint: r, .. } => r.ticket.clone(),
                _ => None,
            }
        }
    }

    pub(super) fn agreement(
        provider: NodeId,
        requestor: NodeId,
        state: AgreementState,
    ) -> Agreement {
        serde_json::from_value(serde_json::json!({
            "agreementId": "agreement",
            "demand": {
                "properties": {},
                "constraints": "",
                "demandId": "d",
                "requestorId": requestor,
                "expiration": "2026-01-01T00:00:00Z",
                "timestamp": "2026-01-01T00:00:00Z"
            },
            "offer": {
                "properties": {},
                "constraints": "",
                "offerId": "o",
                "providerId": provider,
                "expiration": "2026-01-01T00:00:00Z",
                "timestamp": "2026-01-01T00:00:00Z"
            },
            "validTo": "2026-01-01T00:00:00Z",
            "state": state,
            "timestamp": "2026-01-01T00:00:00Z"
        }))
        .unwrap()
    }

    #[test]
    fn voucher_fields() {
        let key = SecretKey::generate();
        let (p, r) = (NodeId::from([1u8; 20]), NodeId::from([2u8; 20]));
        let now = SystemTime::now();
        let a = agreement(p, r, AgreementState::Approved);
        let subject = ticket_subject(&ticket(&key, 1)).unwrap();
        let v = endpoint_voucher(&a, "activity", subject, now).unwrap();
        assert_eq!((v.principal(), v.counterparty()), (p, r));
        assert_eq!(v.agreement_id, "agreement");
        assert_eq!(v.activity_id, "activity");
        assert_eq!(v.subject_endpoint, *key.public().as_bytes());
        assert_eq!(v.expires_at, unix(now + VOUCHER_LIFETIME));

        // Not for an agreement that is not approved, nor for a broken
        // ticket.
        let pending = agreement(p, r, AgreementState::Pending);
        assert!(endpoint_voucher(&pending, "activity", subject, now).is_err());
        assert!(ticket_subject("endpointabc").is_err());
    }

    /// The requestor's `ConnectEndpoint`: the ExeUnit admits the
    /// requestor's ticket, then the answer is its ticket with a new
    /// voucher, for the agreement's requestor only. A second call passes
    /// the new ticket on. No endpoint once the ExeUnit is gone or the
    /// activity ended.
    #[actix_rt::test]
    async fn connect_endpoint_for_the_requestor() {
        let _bus = BUS_TESTS.lock().await;
        no_router();
        let signer = TestSigner::new();
        let p = signer.generate();
        let r = NodeId::from([2u8; 20]);
        let approved = agreement(p, r, AgreementState::Approved);
        let _ = bus::bind(market::local::BUS_ID, move |_: market::GetAgreement| {
            let agreement = approved.clone();
            async move { Ok(agreement) }
        });
        let key = signer.clone();
        let _ = bus::bind(identity::BUS_ID, move |msg: identity::Sign| {
            let mut digest = [0u8; 32];
            digest.copy_from_slice(&msg.payload);
            let signature = key.sign(msg.node_id, &digest).unwrap();
            async move { Ok(signature) }
        });
        // The ExeUnit: keeps what it was told, answers its ticket on port 2.
        let exe_unit = SecretKey::generate();
        let admitted: Arc<Mutex<Vec<String>>> = Default::default();
        let (told, current) = (admitted.clone(), ticket(&exe_unit, 2));
        let _ = bus::bind(
            &activity::exeunit::local_bus_id("a1"),
            move |msg: AdmitRequestorEndpoint| {
                told.lock().unwrap().push(msg.ticket);
                let current = current.clone();
                async move { Ok(current) }
            },
        );
        let db = db().await;
        db.as_dao::<ActivityDao>()
            .create_if_not_exists("a1", "agreement")
            .await
            .unwrap();

        // Registered and confirmed by `Initialized`.
        let offers = Offers::default();
        assert!(offers.reserve("a1", Instant::now()));
        offers.offer("a1", registered(&exe_unit, "id1"));
        offers.on_state("a1", State::Initialized, Some("id1"));
        assert_eq!(offers.take("a1"), flag());

        let requestor = SecretKey::generate();
        let ask = |caller: NodeId, ticket: String, versions: Vec<u16>| {
            connect_endpoint(
                &db,
                &offers,
                caller.to_string(),
                ConnectEndpoint {
                    activity_id: "a1".into(),
                    ticket,
                    versions,
                },
            )
        };
        let checked = |offer: &EndpointOffer| {
            let v = SignedVoucher::verify(&offer.voucher, SystemTime::now()).unwrap();
            assert_eq!((v.principal(), v.counterparty()), (p, r));
            assert_eq!(
                (v.agreement_id.as_str(), v.activity_id.as_str()),
                ("agreement", "a1")
            );
            assert_eq!(v.subject_endpoint, *exe_unit.public().as_bytes());
            assert_eq!(offer.versions, vec![CALLS_VERSION]);
            v
        };
        let first = ask(r, ticket(&requestor, 7), vec![CALLS_VERSION])
            .await
            .unwrap()
            .unwrap();
        let first_voucher = checked(&first);
        // The ExeUnit's answer, kept as its latest ticket.
        assert_eq!(first.ticket, ticket(&exe_unit, 2));
        assert_eq!(offers.current("a1").unwrap().1, ticket(&exe_unit, 2));
        assert_eq!(*admitted.lock().unwrap(), [ticket(&requestor, 7)]);
        // Again, from another address of the requestor: a new voucher.
        let again = ask(r, ticket(&requestor, 8), vec![2, CALLS_VERSION])
            .await
            .unwrap()
            .unwrap();
        assert_ne!(checked(&again).nonce, first_voucher.nonce);
        assert_eq!(
            *admitted.lock().unwrap(),
            [ticket(&requestor, 7), ticket(&requestor, 8)]
        );

        // Nobody else; nothing reaches the ExeUnit.
        for caller in [NodeId::from([9u8; 20]), p] {
            assert!(matches!(
                ask(caller, ticket(&requestor, 9), vec![CALLS_VERSION]).await,
                Err(RpcMessageError::Forbidden(_))
            ));
        }
        // Not a ticket; no common version.
        assert!(matches!(
            ask(r, "endpointabc".into(), vec![CALLS_VERSION]).await,
            Err(RpcMessageError::BadRequest(_))
        ));
        assert_eq!(ask(r, ticket(&requestor, 9), vec![2]).await.unwrap(), None);
        assert_eq!(admitted.lock().unwrap().len(), 2);

        // An ExeUnit that answers with another endpoint's ticket.
        let _ = bus::bind(
            &activity::exeunit::local_bus_id("a1"),
            move |_: AdmitRequestorEndpoint| async move { Ok(ticket(&SecretKey::generate(), 2)) },
        );
        assert!(matches!(
            ask(r, ticket(&requestor, 9), vec![CALLS_VERSION]).await,
            Err(RpcMessageError::Service(_))
        ));
        // An ExeUnit that closed its endpoint: none, for good.
        let _ = bus::bind(
            &activity::exeunit::local_bus_id("a1"),
            move |_: AdmitRequestorEndpoint| async move {
                Err::<String, _>(RpcMessageError::Service("closed".into()))
            },
        );
        assert_eq!(
            ask(r, ticket(&requestor, 9), vec![CALLS_VERSION])
                .await
                .unwrap(),
            None
        );
        assert!(offers.current("a1").is_none());

        // The ExeUnit is gone (nothing at its address): none either.
        db.as_dao::<ActivityDao>()
            .create_if_not_exists("a2", "agreement")
            .await
            .unwrap();
        assert!(offers.reserve("a2", Instant::now()));
        offers.offer("a2", registered(&exe_unit, "id2"));
        offers.on_state("a2", State::Initialized, Some("id2"));
        let gone = connect_endpoint(
            &db,
            &offers,
            r.to_string(),
            ConnectEndpoint {
                activity_id: "a2".into(),
                ticket: ticket(&requestor, 7),
                versions: vec![CALLS_VERSION],
            },
        )
        .await;
        assert_eq!(gone.unwrap(), None);
        assert!(offers.current("a2").is_none());

        // No endpoint once the activity ended.
        offers.on_state("a1", State::Terminated, None);
        assert_eq!(
            ask(r, ticket(&requestor, 9), vec![CALLS_VERSION])
                .await
                .unwrap(),
            None
        );
    }
}
