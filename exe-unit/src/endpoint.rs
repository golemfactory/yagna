//! The ExeUnit's own endpoint (`ya_data_channel::exeunit`): the requestor's
//! yagna sends `Exec` and the batch result calls of this activity here
//! instead of through the provider's yagna.
//!
//! Set up before `Initialized`, all of it within [`DEADLINE`] of the start:
//! the bind and the registration of the endpoint's ticket with the
//! provider's yagna. The `Initialized` report then carries the
//! registration ID; without it the provider drops the registration and the
//! activity uses its yagna only.
//!
//! The endpoint takes connections only from the requestor endpoint the
//! provider's yagna tells it (`AdmitRequestorEndpoint`, on the requestor's
//! `ConnectEndpoint`), the latest one, and none before; it opens its NAT
//! toward that endpoint before it answers. It closes if the requestor has
//! not connected within [`CONNECT_WITHIN`] of `Initialized`, and on
//! shutdown. While it runs, each new ticket (its addresses changed) goes to
//! the provider's yagna.
//!
//! [`ExeUnitEndpoint`] is all the rest of the ExeUnit uses. Not in SGX
//! builds: there the requestor's calls are encrypted for the provider's
//! yagna.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use actix::prelude::*;
use futures::future::{LocalBoxFuture, Shared};
use futures::FutureExt;
use tokio::sync::watch;

use ya_client_model::NodeId;
use ya_core_model::activity::local::{
    AdmitRequestorEndpoint, RegisterEndpoint, RegisterEndpointResult, UpdateEndpoint,
};
use ya_core_model::activity::{self, RpcMessageError};
use ya_core_model::net;
use ya_core_model::net::local::GetDataChannelConfig;
use ya_data_channel::endpoint::{Addresses, EndpointConfig, LinkEndpoint, Transport};
use ya_data_channel::exeunit::{
    dispatch_local, CallScope, CallServer, CallStats, Limits, CALLS_VERSION,
};
use ya_service_bus::{typed as bus, RpcEndpoint};

use crate::message::Shutdown;

/// `off` disables the endpoint of this ExeUnit, for A/B runs.
const KILL_SWITCH: &str = "EXE_UNIT_ENDPOINT";
/// The whole setup, from the start of the ExeUnit; past it, the activity
/// starts without the endpoint.
const DEADLINE: Duration = Duration::from_secs(5);
/// The requestor connects right after `Create`; one that has not by then
/// will not.
const CONNECT_WITHIN: Duration = Duration::from_secs(60);
/// A ticket update to the provider's yagna; the next one does not wait
/// longer.
const UPDATE_TIMEOUT: Duration = Duration::from_secs(10);

type Slot = Rc<RefCell<Option<Rc<LinkEndpoint>>>>;
type Stats = Rc<RefCell<Option<Arc<CallStats>>>>;

/// What the provider's yagna registered.
#[derive(Clone)]
struct Registration {
    id: String,
    /// The ticket registered; later ones are passed on.
    ticket: String,
}

/// The endpoint, from its start to the `Initialized` report and after.
#[derive(Clone)]
pub struct ExeUnitEndpoint {
    /// The registration, or `None` if the setup failed or ran late.
    setup: Shared<LocalBoxFuture<'static, Option<Registration>>>,
    endpoint: Slot,
    /// The registration ID for the `Initialized` report, once.
    report: Rc<RefCell<Option<String>>>,
    /// Set once registered.
    registered: Rc<RefCell<Option<Registration>>>,
    activity_id: String,
    report_url: String,
    /// The calls served, logged at shutdown.
    stats: Stats,
}

impl ExeUnitEndpoint {
    /// Starts the setup in the background. `None` if this ExeUnit runs
    /// without an activity, with the kill switch, or in an SGX build.
    pub fn start(
        activity_id: Option<String>,
        report_url: Option<String>,
        requestor: Option<NodeId>,
        provider: Option<NodeId>,
        started: Instant,
    ) -> Option<Self> {
        if cfg!(feature = "sgx") {
            return None;
        }
        let (activity_id, report_url) = (activity_id?, report_url?);
        let (requestor, provider) = (requestor?, provider?);
        if std::env::var(KILL_SWITCH).is_ok_and(|v| v.eq_ignore_ascii_case("off")) {
            log::info!("ExeUnit endpoint disabled by {KILL_SWITCH}");
            return None;
        }
        let endpoint = Slot::default();
        let stats = Stats::default();
        let deadline = tokio::time::Instant::from_std(started + DEADLINE);
        let (slot, served) = (endpoint.clone(), stats.clone());
        let (activity, url) = (activity_id.clone(), report_url.clone());
        let setup = async move {
            let setup = set_up(activity, url, requestor, provider, slot.clone(), served);
            let reason = match tokio::time::timeout_at(deadline, setup).await {
                Ok(Ok(registration)) => {
                    log::info!("ExeUnit endpoint registered");
                    return Some(registration);
                }
                Ok(Err(reason)) => reason,
                Err(_) => format!("not ready within {} s of the start", DEADLINE.as_secs()),
            };
            log::info!("ExeUnit endpoint not used: {reason}");
            close(&slot).await;
            None
        }
        .boxed_local()
        .shared();
        tokio::task::spawn_local(setup.clone());
        Some(ExeUnitEndpoint {
            setup,
            endpoint,
            report: Default::default(),
            registered: Default::default(),
            activity_id,
            report_url,
            stats,
        })
    }

    /// Waits for the setup, at most until its deadline. Called before the
    /// `Initialized` report.
    pub async fn prepare(&self) {
        let registration = self.setup.clone().await;
        *self.report.borrow_mut() = registration.as_ref().map(|r| r.id.clone());
        *self.registered.borrow_mut() = registration;
    }

    /// The registration ID for the `Initialized` report.
    pub fn take_registration(&self) -> Option<String> {
        self.report.borrow_mut().take()
    }

    /// `Initialized` was reported: new tickets go to the provider's yagna,
    /// and the endpoint closes unless the requestor connects in time.
    pub fn initialized(&self) {
        self.initialized_within(CONNECT_WITHIN)
    }

    fn initialized_within(&self, within: Duration) {
        let Some(registration) = self.registered.borrow().clone() else {
            return;
        };
        let Some(endpoint) = self.endpoint.borrow().clone() else {
            return;
        };
        tokio::task::spawn_local(pass_tickets(
            endpoint.clone(),
            self.report_url.clone(),
            self.activity_id.clone(),
            registration,
        ));
        let slot = self.endpoint.clone();
        tokio::task::spawn_local(async move {
            if !endpoint.wait_for_peer(within).await {
                log::info!(
                    "ExeUnit endpoint closed: the requestor did not connect within {} s",
                    within.as_secs()
                );
                close(&slot).await;
            }
        });
    }

    async fn close(&self) {
        close(&self.endpoint).await;
        if let Some(stats) = self.stats.borrow().as_ref() {
            log::info!("ExeUnit endpoint closed; requestor calls {stats}");
        }
    }
}

async fn close(slot: &Slot) {
    let endpoint = slot.borrow_mut().take();
    if let Some(endpoint) = endpoint {
        endpoint.close().await;
    }
}

/// Binds the endpoint, takes the provider yagna's admissions and registers
/// the endpoint.
async fn set_up(
    activity_id: String,
    report_url: String,
    requestor: NodeId,
    provider: NodeId,
    slot: Slot,
    stats: Stats,
) -> Result<Registration, String> {
    let config = match bus::service(net::local::BUS_ID)
        .send(GetDataChannelConfig {})
        .await
    {
        Ok(Ok(config)) => config,
        Ok(Err(e)) => return Err(e.to_string()),
        // An older yagna, or another net backend.
        Err(e) => return Err(e.to_string()),
    };
    if !config.exeunit_endpoint {
        return Err("disabled by the provider's yagna".into());
    }
    if !config.versions.contains(&CALLS_VERSION) {
        return Err("no common protocol version".into());
    }
    let scope = CallScope {
        requestor,
        provider,
        activity_id: activity_id.clone(),
    };
    let (server, calls) = CallServer::new(scope, Limits::default());
    *stats.borrow_mut() = Some(server.stats());
    // On this (the actix) thread: the handlers of the calls are bound here.
    tokio::task::spawn_local(dispatch_local(calls));
    let endpoint = LinkEndpoint::start(
        EndpointConfig {
            relays: config.relay_urls,
            relay_ca_pem: config.relay_ca_pem,
            transport: Transport::named(&config.transport),
            addresses: Addresses::named(&config.addresses),
            bind_addr: None,
        },
        server,
    )?;
    let endpoint = Rc::new(endpoint);
    *slot.borrow_mut() = Some(endpoint.clone());
    let ticket = endpoint.ticket().await?;
    bind_admit(&activity_id, slot);

    let registered = bus::service(&report_url)
        .send(RegisterEndpoint {
            activity_id,
            ticket: ticket.clone(),
            versions: vec![CALLS_VERSION],
        })
        .await;
    let id = match registered {
        Ok(Ok(RegisterEndpointResult::Registered { registration_id })) => registration_id,
        Ok(Ok(RegisterEndpointResult::Unavailable { reason })) => return Err(reason),
        Ok(Err(e)) => return Err(e.to_string()),
        // The provider's yagna does not know the call.
        Err(e) => return Err(e.to_string()),
    };
    Ok(Registration { id, ticket })
}

/// Serves `AdmitRequestorEndpoint` of the provider's yagna, on the local
/// bus only: the requestor endpoint to take connections from, and our
/// ticket in the answer. Refused once the endpoint closed.
fn bind_admit(activity_id: &str, slot: Slot) {
    let ours = activity_id.to_string();
    let _ = bus::bind(
        &activity::exeunit::local_bus_id(activity_id),
        move |msg: AdmitRequestorEndpoint| {
            let endpoint = slot.borrow().clone();
            let ours = ours.clone();
            async move {
                if msg.activity_id != ours {
                    return Err(RpcMessageError::BadRequest("another activity".into()));
                }
                let endpoint =
                    endpoint.ok_or_else(|| RpcMessageError::Service("endpoint closed".into()))?;
                let admitted = endpoint
                    .admit(&msg.ticket)
                    .await
                    .map_err(RpcMessageError::Service)?;
                log::debug!(
                    "ExeUnit endpoint: requestor endpoint admitted, NAT opened toward {} addresses",
                    admitted.nat_opened
                );
                Ok(admitted.ticket)
            }
        },
    );
}

/// Passes each new ticket of the endpoint to the provider's yagna, and says
/// when the endpoint closed.
async fn pass_tickets(
    endpoint: Rc<LinkEndpoint>,
    report_url: String,
    activity_id: String,
    registration: Registration,
) {
    let tickets = match endpoint.watch_ticket().await {
        Ok(tickets) => tickets,
        Err(e) => {
            log::debug!("ExeUnit endpoint: tickets not passed on: {e}");
            return;
        }
    };
    // The tickets end when the endpoint closes, whoever closes it.
    drop(endpoint);
    pass_on(tickets, &report_url, &activity_id, registration).await
}

async fn pass_on(
    mut tickets: watch::Receiver<String>,
    report_url: &str,
    activity_id: &str,
    registration: Registration,
) {
    let mut passed = registration.ticket;
    loop {
        let ticket = tickets.borrow_and_update().clone();
        if ticket != passed {
            update(
                report_url,
                activity_id,
                &registration.id,
                Some(ticket.clone()),
            )
            .await;
            passed = ticket;
        }
        if tickets.changed().await.is_err() {
            break;
        }
    }
    update(report_url, activity_id, &registration.id, None).await;
}

async fn update(
    report_url: &str,
    activity_id: &str,
    registration_id: &str,
    ticket: Option<String>,
) {
    let what = match ticket {
        Some(_) => "new ticket",
        None => "closure",
    };
    let sent = bus::service(report_url).send(UpdateEndpoint {
        activity_id: activity_id.to_string(),
        registration_id: registration_id.to_string(),
        ticket,
    });
    match tokio::time::timeout(UPDATE_TIMEOUT, sent).await {
        Ok(Ok(Ok(()))) => log::debug!("ExeUnit endpoint: {what} passed on"),
        Ok(Ok(Err(e))) => log::debug!("ExeUnit endpoint: {what} refused: {e}"),
        // The provider gives the requestor our ticket of the admission.
        Ok(Err(e)) => log::debug!("ExeUnit endpoint: {what} not passed on: {e}"),
        Err(_) => log::debug!("ExeUnit endpoint: {what} not passed on in time"),
    }
}

/// Closes the endpoint when the ExeUnit shuts down.
pub struct EndpointService(pub ExeUnitEndpoint);

impl Actor for EndpointService {
    type Context = Context<Self>;
}

impl Handler<Shutdown> for EndpointService {
    type Result = ResponseFuture<crate::Result<()>>;

    fn handle(&mut self, _: Shutdown, ctx: &mut Self::Context) -> Self::Result {
        ctx.stop();
        let endpoint = self.0.clone();
        async move {
            endpoint.close().await;
            Ok(())
        }
        .boxed_local()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use std::time::SystemTime;

    use ya_client_model::activity::{ActivityState, State, StatePair};
    use ya_client_model::market::agreement::State as AgreementState;
    use ya_client_model::market::Agreement;
    use ya_core_model::activity::local::SetState as SetActivityState;
    use ya_core_model::net::local::DataChannelConfig;
    use ya_core_model::net::GenericNetError;
    use ya_core_model::{identity, market};
    use ya_data_channel::endpoint::{decode_ticket, RequestorEndpoint};
    use ya_data_channel::gsb;
    use ya_data_channel::iroh::endpoint::Connection;
    use ya_data_channel::voucher::testing::TestSigner;
    use ya_data_channel::voucher::SignedVoucher;
    use ya_sb_proto::codec::GsbMessage;
    use ya_service_bus::ResponseChunk;

    /// Calls to addresses not bound in the test fail at once: no yagna is
    /// reached.
    fn no_router() {
        std::env::set_var("GSB_URL", "unix:/nonexistent/exe-unit-endpoint-test.sock");
    }

    /// The net's answer without a relay. All addresses: the machine a test
    /// runs on may have no public one.
    fn config(transport: &str, exeunit_endpoint: bool) -> DataChannelConfig {
        DataChannelConfig {
            relay_urls: Vec::new(),
            relay_ca_pem: None,
            transport: transport.into(),
            versions: vec![CALLS_VERSION],
            exeunit_endpoint,
            addresses: "all".into(),
        }
    }

    #[derive(Clone)]
    enum Answer<T> {
        Is(T),
        Fails,
        Hangs,
    }

    impl<T: 'static> Answer<T> {
        async fn give<E>(self, error: E) -> Result<T, E> {
            match self {
                Answer::Is(v) => Ok(v),
                Answer::Fails => Err(error),
                Answer::Hangs => futures::future::pending().await,
            }
        }
    }

    fn registered() -> RegisterEndpointResult {
        RegisterEndpointResult::Registered {
            registration_id: "r1".into(),
        }
    }

    /// Binds the net's config and a provider at `report_url`.
    fn provider(
        report_url: &str,
        net: Answer<DataChannelConfig>,
        register: Answer<RegisterEndpointResult>,
    ) {
        let _ = bus::bind(net::local::BUS_ID, move |_: GetDataChannelConfig| {
            net.clone().give(GenericNetError("config".into()))
        });
        let _ = bus::bind(report_url, move |_: RegisterEndpoint| {
            register
                .clone()
                .give(RpcMessageError::Service("register".into()))
        });
    }

    fn node(b: u8) -> NodeId {
        NodeId::from([b; 20])
    }

    /// Runs the setup of an endpoint started `ago`, as the ExeUnit does
    /// before `Initialized`; returns the registration and how long
    /// `prepare` waited.
    async fn prepared(report_url: &str, ago: Duration) -> (Option<String>, Duration) {
        let started = Instant::now() - ago;
        let Some(endpoint) = ExeUnitEndpoint::start(
            Some("act".into()),
            Some(report_url.into()),
            Some(node(1)),
            Some(node(2)),
            started,
        ) else {
            return (None, Duration::ZERO);
        };
        let waited = Instant::now();
        endpoint.prepare().await;
        let waited = waited.elapsed();
        let registration = endpoint.take_registration();
        // Once.
        assert_eq!(endpoint.take_registration(), None);
        if registration.is_none() {
            assert!(endpoint.endpoint.borrow().is_none(), "not closed");
        }
        endpoint.close().await;
        (registration, waited)
    }

    /// What the setup does in each case, and how long `Initialized` waits
    /// for it: never past the deadline, and at once when the provider's
    /// yagna says no or does not know the calls.
    #[serial_test::serial]
    async fn setup_outcomes() {
        no_router();
        let auto = || Answer::Is(config("auto", true));
        let quick = Duration::from_secs(1);

        provider("/local/test-endpoint/ok", auto(), Answer::Is(registered()));
        let (registration, waited) = prepared("/local/test-endpoint/ok", Duration::ZERO).await;
        assert_eq!(registration.as_deref(), Some("r1"));
        eprintln!("endpoint set up, prepare waited {waited:?}");
        assert!(waited < DEADLINE);
        // The runtime took longer than the setup: nothing to wait for.
        let (registration, waited) = prepared("/local/test-endpoint/ok", DEADLINE).await;
        assert_eq!(registration, None);
        assert!(waited < quick, "{:?}", waited);

        // Switched off for this ExeUnit.
        std::env::set_var(KILL_SWITCH, "off");
        let (registration, waited) = prepared("/local/test-endpoint/ok", Duration::ZERO).await;
        std::env::remove_var(KILL_SWITCH);
        assert_eq!((registration, waited), (None, Duration::ZERO));

        // The provider's yagna: off, failing, relay-only without a relay,
        // an older one that does not know the calls; each at once.
        let cases = vec![
            (Answer::Is(config("auto", false)), Answer::Is(registered())),
            (Answer::Fails, Answer::Is(registered())),
            (
                Answer::Is(config("relay-only", true)),
                Answer::Is(registered()),
            ),
            (
                auto(),
                Answer::Is(RegisterEndpointResult::Unavailable {
                    reason: "no".into(),
                }),
            ),
            (auto(), Answer::Fails),
        ];
        for (i, (net, register)) in cases.into_iter().enumerate() {
            let report_url = format!("/local/test-endpoint/case{i}");
            provider(&report_url, net, register);
            let (registration, waited) = prepared(&report_url, Duration::ZERO).await;
            assert_eq!(registration, None, "case {i}");
            assert!(waited < quick, "case {}: {:?}", i, waited);
        }
        // Nothing bound: the call goes to the bus router. A provider's
        // yagna is the router and refuses an unknown call at once; here is
        // no router, and the bus waits about a second for one after the
        // first attempt.
        let (registration, waited) = prepared("/local/test-endpoint/unbound", Duration::ZERO).await;
        assert_eq!(registration, None);
        assert!(waited < DEADLINE, "{:?}", waited);
        let _ = bus::unbind(net::local::BUS_ID).await;
        let (registration, waited) = prepared("/local/test-endpoint/ok", Duration::ZERO).await;
        assert_eq!(registration, None);
        assert!(waited < DEADLINE, "{:?}", waited);

        // No answer: bounded by the deadline, from the start of the
        // ExeUnit.
        let ago = DEADLINE - Duration::from_millis(500);
        let cases = vec![
            (Answer::Hangs, Answer::Is(registered())),
            (auto(), Answer::Hangs),
        ];
        for (i, (net, register)) in cases.into_iter().enumerate() {
            let report_url = format!("/local/test-endpoint/hangs{i}");
            provider(&report_url, net, register);
            let (registration, waited) = prepared(&report_url, ago).await;
            assert_eq!(registration, None, "case {i}");
            assert!(
                waited >= Duration::from_millis(400),
                "case {}: {:?}",
                i,
                waited
            );
            assert!(waited < quick, "case {}: {:?}", i, waited);
        }
    }

    /// Each new ticket goes to the provider's yagna once, and the closure
    /// after the last.
    #[actix_rt::test]
    async fn tickets_passed_on() {
        let report_url = "/local/test-endpoint/tickets";
        let got = Rc::new(RefCell::new(Vec::new()));
        let seen = got.clone();
        let _ = bus::bind(report_url, move |msg: UpdateEndpoint| {
            seen.borrow_mut().push(msg);
            async { Ok(()) }
        });
        let (tx, rx) = watch::channel("t1".to_string());
        let registration = Registration {
            id: "r1".into(),
            ticket: "t1".into(),
        };
        let passing = tokio::task::spawn_local(pass_on(rx, report_url, "act", registration));
        tokio::task::yield_now().await;
        tx.send("t2".into()).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        // The same again: not passed on.
        tx.send("t2".into()).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        tx.send("t3".into()).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(tx);
        passing.await.unwrap();
        let got: Vec<_> = got.borrow().iter().map(|m| m.ticket.clone()).collect();
        assert_eq!(
            got,
            vec![Some("t2".to_string()), Some("t3".to_string()), None]
        );
    }

    /// A stand-in for the ExeUnit's handler of `StreamExecBatchResults`.
    /// It keeps the reply channel of a silent stream, to see when its
    /// caller left.
    struct Batches(Rc<RefCell<Option<futures::channel::mpsc::Sender<StreamItem>>>>);

    type StreamItem = Result<ya_client_model::activity::RuntimeEvent, RpcMessageError>;

    impl Actor for Batches {
        type Context = Context<Self>;
    }

    impl Handler<ya_service_bus::RpcStreamCall<activity::StreamExecBatchResults>> for Batches {
        type Result = ActorResponse<Self, Result<(), ya_service_bus::Error>>;

        fn handle(
            &mut self,
            msg: ya_service_bus::RpcStreamCall<activity::StreamExecBatchResults>,
            _: &mut Self::Context,
        ) -> Self::Result {
            use futures::SinkExt;
            let mut reply = msg.reply;
            match msg.body.batch_id.as_str() {
                "unknown" => ActorResponse::reply(Err(ya_service_bus::Error::GsbBadRequest(
                    "Unknown batch".into(),
                ))),
                "broken" => ActorResponse::r#async(
                    async move {
                        let broken = Err(RpcMessageError::Service("stream error".into()));
                        let _ = reply.send(broken).await;
                        Ok(())
                    }
                    .into_actor(self),
                ),
                _ => {
                    *self.0.borrow_mut() = Some(reply);
                    ActorResponse::reply(Ok(()))
                }
            }
        }
    }

    /// The bus of this yagna (no fork) on the endpoint's call path, which
    /// runs a call on the ExeUnit's local bus (`dispatch_local`), not
    /// through a raw stream handler: an error of the handler or of its
    /// stream reaches the requestor, and a requestor that leaves a silent
    /// stream frees its request at once and closes the handler's reply
    /// channel; the handler sees that when it next sends.
    #[actix_rt::test]
    async fn stream_calls_on_the_local_bus() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use ya_data_channel::exeunit::Outcome;

        let (r, p) = (node(1), node(2));
        let silent = Rc::new(RefCell::new(None));
        let batches = Batches(silent.clone()).start();
        let _ = ya_service_bus::actix_rpc::binds::<activity::StreamExecBatchResults>(
            &activity::exeunit::bus_id("act"),
            batches.recipient(),
        );
        let scope = CallScope {
            requestor: r,
            provider: p,
            activity_id: "act".into(),
        };
        let (server, calls) = CallServer::new(scope, Limits::default());
        tokio::task::spawn_local(dispatch_local(calls));
        let request = |batch_id: &str| {
            let body = ya_service_bus::serialization::to_vec(&activity::StreamExecBatchResults {
                activity_id: "act".into(),
                batch_id: batch_id.into(),
            })
            .unwrap();
            gsb::encode_request(
                r,
                format!("/net/{p}/exeunit/act/StreamExecBatchResults"),
                "1".into(),
                body,
                false,
            )
            .unwrap()
        };
        let run = |batch_id: &str, gone: tokio::sync::oneshot::Receiver<()>| {
            let server = server.clone();
            let frame = request(batch_id);
            async move {
                let (mut client, server_side) = tokio::io::duplex(1 << 16);
                client.write_all(&frame).await.unwrap();
                let (mut recv, mut send) = tokio::io::split(server_side);
                let gone = async {
                    let _ = gone.await;
                };
                let outcome = server.serve_call_until(&mut recv, &mut send, gone).await;
                drop((recv, send));
                let mut buf = Vec::new();
                let _ = client.read_to_end(&mut buf).await;
                let mut replies = Vec::new();
                let mut at = 0;
                while let Ok(Some(GsbMessage::CallReply(reply))) = gsb::decode_message(&buf[at..]) {
                    at += 4 + u32::from_be_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]])
                        as usize;
                    replies.push(gsb::reply_item(reply));
                }
                (outcome, replies)
            }
        };

        // The handler's error: the call's only reply.
        let (_stay, gone) = tokio::sync::oneshot::channel();
        let (outcome, replies) = run("unknown", gone).await;
        assert_eq!(outcome, Outcome::Answered);
        match &replies[..] {
            [(Err(e), true)] => assert!(e.to_string().contains("Unknown batch"), "{}", e),
            _ => panic!("{} replies", replies.len()),
        }

        // An error of the stream: an item, then the end.
        let (_stay, gone) = tokio::sync::oneshot::channel();
        let (outcome, replies) = run("broken", gone).await;
        assert_eq!(outcome, Outcome::Answered);
        let item: StreamItem = match &replies[..] {
            [(Ok(ResponseChunk::Part(item)), false), (Ok(ResponseChunk::Full(end)), true)]
                if end.is_empty() =>
            {
                ya_service_bus::serialization::from_slice(item).unwrap()
            }
            _ => panic!("{} replies", replies.len()),
        };
        assert!(matches!(item, Err(RpcMessageError::Service(_))));

        // A silent stream whose caller leaves.
        let (leave, gone) = tokio::sync::oneshot::channel();
        let call = tokio::task::spawn_local(run("silent", gone));
        while silent.borrow().is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!silent.borrow().as_ref().unwrap().is_closed());
        leave.send(()).unwrap();
        let (outcome, replies) = call.await.unwrap();
        assert_eq!(outcome, Outcome::Broken);
        assert!(replies.is_empty());
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(silent.borrow().as_ref().unwrap().is_closed());
    }

    fn agreement(provider: NodeId, requestor: NodeId) -> Agreement {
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
            "state": AgreementState::Approved,
            "timestamp": "2026-01-01T00:00:00Z"
        }))
        .unwrap()
    }

    struct ActivityContext {
        db: ya_persistence::executor::DbExecutor,
        tracker: ya_activity::TrackerRef,
    }

    impl
        ya_service_api_interfaces::Provider<
            ya_activity::service::Activity,
            ya_persistence::executor::DbExecutor,
        > for ActivityContext
    {
        fn component(&self) -> ya_persistence::executor::DbExecutor {
            self.db.clone()
        }
    }

    impl
        ya_service_api_interfaces::Provider<ya_activity::service::Activity, ya_activity::TrackerRef>
        for ActivityContext
    {
        fn component(&self) -> ya_activity::TrackerRef {
            self.tracker.clone()
        }
    }

    /// One call of the requestor `r` on its connection to the ExeUnit's
    /// endpoint, as the requestor's yagna sends it; returns the replies.
    async fn call(
        conn: &Connection,
        r: NodeId,
        address: String,
        body: Vec<u8>,
    ) -> Vec<(gsb::Reply, bool)> {
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        let frame = gsb::encode_request(r, address, "1".into(), body, false).unwrap();
        send.write_all(&frame).await.unwrap();
        send.finish().unwrap();
        let buf = recv.read_to_end(1 << 20).await.unwrap();
        let mut replies = Vec::new();
        let mut at = 0;
        while let Ok(Some(GsbMessage::CallReply(reply))) = gsb::decode_message(&buf[at..]) {
            at += 4 + u32::from_be_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]]) as usize;
            replies.push(gsb::reply_item(reply));
        }
        replies
    }

    /// A requestor endpoint on loopback.
    async fn requestor_endpoint() -> RequestorEndpoint {
        RequestorEndpoint::bind(&EndpointConfig {
            bind_addr: Some(SocketAddr::from(([127, 0, 0, 1], 0))),
            addresses: Addresses::All,
            ..Default::default()
        })
        .await
        .unwrap()
    }

    /// The ExeUnit's endpoint with the provider's real activity service
    /// and the net's answer without a relay: registered before
    /// `Initialized`, announced in the `Create` answer; the requestor's
    /// `ConnectEndpoint` has the ExeUnit admit the requestor's endpoint,
    /// whose dial from the offer's ticket alone (no discovery) gets its
    /// call answered on the ExeUnit's local bus. `ConnectEndpoint` for the
    /// requestor only, until the activity ends.
    #[serial_test::serial]
    async fn link_with_the_provider() {
        no_router();
        // The requestor `r` and the provider `p`, whose identity service
        // signs here.
        let signer = TestSigner::new();
        let (r, p) = (signer.generate(), signer.generate());
        let approved = agreement(p, r);
        let _ = bus::bind(market::local::BUS_ID, move |_: market::GetAgreement| {
            let agreement = approved.clone();
            async move { Ok(agreement) }
        });
        let _ = bus::bind(identity::BUS_ID, move |msg: identity::Sign| {
            let mut digest = [0u8; 32];
            digest.copy_from_slice(&msg.payload);
            let signature = signer.sign(msg.node_id, &digest).unwrap();
            async move { Ok(signature) }
        });
        ya_net::exeunit_endpoint::bind(&ya_net::exeunit_endpoint::Settings {
            exeunit_endpoint_addresses: ya_net::exeunit_endpoint::Addresses::All,
            ..Default::default()
        });
        let db = ya_persistence::executor::DbExecutor::in_memory(&format!(
            "exe-unit-endpoint-{}",
            hex::encode(rand::random::<[u8; 8]>())
        ))
        .unwrap();
        let mut tracker = ya_activity::TrackerRef::create();
        let (_, mut events) = tracker.subscribe().await.unwrap();
        ya_activity::service::Activity::gsb(&ActivityContext { db, tracker })
            .await
            .unwrap();

        // The requestor creates the activity; the provider starts the
        // ExeUnit for it.
        let create = tokio::task::spawn_local(bus::service(activity::BUS_ID).send_as(
            r,
            activity::Create {
                provider_id: p,
                agreement_id: "agreement".into(),
                timeout: Some(30.0),
                requestor_pub_key: None,
            },
        ));
        let activity_id = loop {
            let event = serde_json::to_value(events.recv().await.unwrap()).unwrap();
            if let Some(id) = event["activities"][0]["id"].as_str() {
                break id.to_string();
            }
        };
        let started = Instant::now();
        let endpoint = ExeUnitEndpoint::start(
            Some(activity_id.clone()),
            Some(activity::local::BUS_ID.into()),
            Some(r),
            Some(p),
            started,
        )
        .unwrap();
        endpoint.prepare().await;
        eprintln!(
            "endpoint registered {:?} after the start",
            started.elapsed()
        );
        let registration = endpoint.take_registration();
        assert!(registration.is_some());
        bus::service(activity::local::BUS_ID)
            .send(SetActivityState {
                endpoint_registration: registration,
                ..SetActivityState::new(
                    activity_id.clone(),
                    ActivityState::from(StatePair(State::Initialized, None)),
                    None,
                )
            })
            .await
            .unwrap()
            .unwrap();
        endpoint.initialized();

        let created = create.await.unwrap().unwrap().unwrap();
        assert_eq!(created.activity_id(), activity_id);
        assert_eq!(created.endpoint().unwrap().versions, vec![CALLS_VERSION]);

        // The ExeUnit answers on its local bus.
        let _ = bus::bind(
            &activity::exeunit::bus_id(&activity_id),
            move |msg: activity::GetRunningCommand| async move {
                assert_eq!(msg.timeout, Some(1.0));
                Ok(Vec::new())
            },
        );
        let requestor = requestor_endpoint().await;
        let connect = |caller: NodeId, ticket: String| {
            bus::service(activity::BUS_ID).send_as(
                caller,
                activity::ConnectEndpoint {
                    activity_id: activity_id.clone(),
                    ticket,
                    versions: vec![CALLS_VERSION],
                },
            )
        };
        let offer = connect(r, requestor.ticket().await)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let voucher = SignedVoucher::verify(&offer.voucher, SystemTime::now()).unwrap();
        assert_eq!((voucher.principal(), voucher.counterparty()), (p, r));
        assert_eq!(voucher.activity_id, activity_id);
        let addr = decode_ticket(&offer.ticket).unwrap();
        assert_eq!(addr.id.as_bytes(), &voucher.subject_endpoint);
        assert_eq!(addr.relay_urls().count(), 0);
        let conn = requestor.connect(addr).await.unwrap();

        let body = ya_service_bus::serialization::to_vec(&activity::GetRunningCommand {
            activity_id: activity_id.clone(),
            timeout: Some(1.0),
        })
        .unwrap();
        let replies = call(
            &conn,
            r,
            format!("/net/{p}/exeunit/{activity_id}/GetRunningCommand"),
            body,
        )
        .await;
        let answer = match &replies[..] {
            [(Ok(ResponseChunk::Full(answer)), true)] => answer.clone(),
            _ => panic!("{} replies", replies.len()),
        };
        let answer: Result<Vec<ya_client_model::activity::ExeScriptCommandState>, RpcMessageError> =
            ya_service_bus::serialization::from_slice(&answer).unwrap();
        assert!(answer.unwrap().is_empty());
        let served = endpoint.stats.borrow().as_ref().unwrap().clone();
        assert_eq!(
            served.dispatched.load(std::sync::atomic::Ordering::Relaxed),
            1
        );

        // For the requestor only: the provider is refused, and the ExeUnit
        // is not told.
        let other = requestor_endpoint().await;
        assert!(matches!(
            connect(p, other.ticket().await).await.unwrap(),
            Err(RpcMessageError::Forbidden(_))
        ));
        assert!(!conn.close_reason().is_some());

        // Ended: no offer.
        bus::service(activity::local::BUS_ID)
            .send(SetActivityState::new(
                activity_id.clone(),
                ActivityState::from(StatePair(State::Terminated, None)),
                None,
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            connect(r, requestor.ticket().await).await.unwrap().unwrap(),
            None
        );
        endpoint.close().await;
        requestor.close().await;
        other.close().await;
    }

    /// An older requestor never connects: the endpoint closes after its
    /// time (60 s; shorter here), tells the provider's yagna, and admits
    /// nobody after that.
    #[serial_test::serial]
    async fn closed_without_the_requestor() {
        no_router();
        let report_url = "/local/test-endpoint/unused";
        provider(
            report_url,
            Answer::Is(config("auto", true)),
            Answer::Is(registered()),
        );
        let updates = Rc::new(RefCell::new(Vec::new()));
        let seen = updates.clone();
        let _ = bus::bind(report_url, move |msg: UpdateEndpoint| {
            seen.borrow_mut().push(msg.ticket);
            async { Ok(()) }
        });
        let endpoint = ExeUnitEndpoint::start(
            Some("unused".into()),
            Some(report_url.into()),
            Some(node(1)),
            Some(node(2)),
            Instant::now(),
        )
        .unwrap();
        endpoint.prepare().await;
        assert_eq!(endpoint.take_registration().as_deref(), Some("r1"));
        endpoint.initialized_within(Duration::from_secs(1));
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(endpoint.endpoint.borrow().is_some());
        for _ in 0..100 {
            if updates.borrow().last() == Some(&None) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(endpoint.endpoint.borrow().is_none());
        assert_eq!(updates.borrow().last(), Some(&None));
        let ticket = requestor_endpoint().await.ticket().await;
        let admit = bus::service(activity::exeunit::local_bus_id("unused"))
            .send(AdmitRequestorEndpoint {
                activity_id: "unused".into(),
                ticket,
            })
            .await
            .unwrap();
        assert!(
            matches!(admit, Err(RpcMessageError::Service(_))),
            "{:?}",
            admit
        );
    }
}
