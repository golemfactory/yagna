//! The requestor's links to ExeUnits on loopback, with the real pieces on
//! both sides: the provider's service (the registration, the answer of
//! `Create`, `ConnectEndpoint`), an endpoint as the ExeUnit runs it
//! (`CallServer` and `dispatch_local` on a `LinkEndpoint`, which admits
//! the requestor's endpoint when the provider's yagna tells it), the
//! activity service's requestor side (`on_created`, `revoke`), and the
//! net's links with the net's own handlers of calls to other nodes.
//!
//! The provider is this process. What stands in for the net's transport
//! (ya-relay) is `ya_net::hybrid::testing::loopback`: a call the old way
//! reaches the `/public` services here as the provider's yagna would
//! deliver it, and its replies come back as frames. Which side served a
//! call is told by the loopback (the old way), by the dispatch count of the
//! ExeUnit's endpoint (the link) and by the link counters.

use std::cell::RefCell;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use tokio::net::UdpSocket;

use ya_client_model::activity::{
    ActivityState, CommandOutput, ExeScriptCommandResult, ExeScriptCommandState, RuntimeEvent,
    RuntimeEventKind, State, StatePair,
};
use ya_client_model::market::agreement::State as AgreementState;
use ya_client_model::market::Agreement;
use ya_client_model::NodeId;
use ya_core_model::activity::local::{
    AdmitRequestorEndpoint, RegisterEndpoint, RegisterEndpointResult,
};
use ya_core_model::activity::{
    self, ConnectEndpoint, CreateResponse, CreateResponseCompat, Exec, GetExecBatchResults,
    GetRunningCommand, GetState, RpcMessageError, StreamExecBatchResults,
};
use ya_core_model::net::local::{ConnectExeUnitLink, EXEUNIT_LINK_CONNECT_BOUND};
use ya_core_model::{identity, market, net};
use ya_data_channel::codes;
use ya_data_channel::endpoint::{
    decode_ticket, encode_ticket, Addresses, EndpointConfig, LinkEndpoint, RequestorEndpoint,
};
use ya_data_channel::exeunit::{
    dispatch_local, CallScope, CallServer, CallStats, Limits, CALLS_VERSION,
};
use ya_data_channel::iroh::endpoint::ConnectionError;
use ya_data_channel::iroh::{EndpointAddr, TransportAddr};
use ya_data_channel::voucher::testing::TestSigner;
use ya_net::exeunit_endpoint::{self as links, link_counters, LinkCounters, Settings, Switch};
use ya_net::hybrid::testing::loopback::{self, Loopback};
use ya_net::RemoteEndpoint;
use ya_persistence::executor::DbExecutor;
use ya_service_bus::{typed as bus, RpcEndpoint};

use super::{on_created, on_state, revoke, take_offer, BUS_TESTS};
use crate::dao::ActivityDao;

/// Events of a streamed batch.
const EVENTS: usize = 100;
/// Bytes of output in each.
const EVENT_SIZE: usize = 4096;

fn on_loopback() -> EndpointConfig {
    EndpointConfig {
        bind_addr: Some(SocketAddr::from(([127, 0, 0, 1], 0))),
        addresses: Addresses::All,
        ..Default::default()
    }
}

/// An ExeUnit's endpoint.
struct ExeUnit {
    endpoint: Arc<LinkEndpoint>,
    stats: Arc<CallStats>,
}

impl ExeUnit {
    /// Calls it took from the requestor.
    fn dispatched(&self) -> u64 {
        self.stats.dispatched.load(Ordering::Relaxed)
    }

    /// Ends its connections, the endpoint stays. The requestor's side of
    /// a connection is up a moment before the ExeUnit's: waits for one.
    async fn close_connections(&self) {
        let endpoint = self.endpoint.clone();
        wait_for("a connection at the ExeUnit", move || {
            !endpoint.connections().is_empty()
        })
        .await;
        for conn in self.endpoint.connections() {
            conn.close(codes::CLOSING, b"closed by the test");
        }
    }
}

/// A UDP relay on loopback in front of an endpoint, for one peer: it drops
/// every packet until it is opened.
struct Gate {
    addr: SocketAddr,
    open: Arc<AtomicBool>,
}

impl Gate {
    async fn new(to: SocketAddr) -> Gate {
        let front = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let back = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let addr = front.local_addr().unwrap();
        let open = Arc::new(AtomicBool::new(false));
        let peer: Arc<std::sync::Mutex<Option<SocketAddr>>> = Default::default();
        let (f, b, o, p) = (front.clone(), back.clone(), open.clone(), peer.clone());
        tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            while let Ok((n, from)) = f.recv_from(&mut buf).await {
                *p.lock().unwrap() = Some(from);
                if o.load(Ordering::SeqCst) {
                    let _ = b.send_to(&buf[..n], to).await;
                }
            }
        });
        let (o, p) = (open.clone(), peer);
        tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            while let Ok((n, _)) = back.recv_from(&mut buf).await {
                let peer = *p.lock().unwrap();
                if let (true, Some(peer)) = (o.load(Ordering::SeqCst), peer) {
                    let _ = front.send_to(&buf[..n], peer).await;
                }
            }
        });
        Gate { addr, open }
    }

    fn open(&self) {
        self.open.store(true, Ordering::SeqCst);
    }
}

/// The ExeUnit's ticket with `addr` in place of its addresses.
fn ticket_at(ticket: &str, addr: SocketAddr) -> String {
    let id = decode_ticket(ticket).unwrap().id;
    encode_ticket(&EndpointAddr::from_parts(id, [TransportAddr::Ip(addr)]))
}

struct World {
    db: DbExecutor,
    p: NodeId,
    r: NodeId,
    agreement: Agreement,
    loopback: Loopback,
    /// Calls the activities' handlers got, by `<activity>/<call>`.
    served: Rc<RefCell<HashMap<String, usize>>>,
}

impl World {
    /// The provider `P` and the requestor `R` with an approved agreement,
    /// the provider's service, the net's handlers of calls to `P` over the
    /// loopback, and the net's ExeUnit endpoint settings (on).
    async fn new() -> World {
        let _ = env_logger::builder().is_test(true).try_init();
        // Nothing goes to a router.
        std::env::set_var("GSB_URL", "unix:/nonexistent/exeunit-link-test.sock");
        let signer = TestSigner::new();
        let (p, r) = (signer.generate(), signer.generate());
        let agreement = super::tests::agreement(p, r, AgreementState::Approved);
        let approved = agreement.clone();
        let _ = bus::bind(market::local::BUS_ID, move |_: market::GetAgreement| {
            let agreement = approved.clone();
            async move { Ok(agreement) }
        });
        let _ = bus::bind(identity::BUS_ID, move |msg: identity::Sign| {
            let mut digest = [0u8; 32];
            digest.copy_from_slice(&msg.payload);
            futures::future::ok(signer.sign(msg.node_id, &digest).unwrap())
        });
        let db = DbExecutor::in_memory(&format!("exeunit-link-{}", uuid::Uuid::new_v4())).unwrap();
        db.apply_migration(crate::db::migrations::MIGRATIONS)
            .unwrap();
        super::bind_gsb(&db);
        let loopback = Loopback::default();
        loopback::bind(vec![r], loopback.clone());
        links::bind(&Settings::default());
        World {
            db,
            p,
            r,
            agreement,
            loopback,
            served: Default::default(),
        }
    }

    fn served(&self, activity_id: &str, call: &str) -> usize {
        let key = format!("{activity_id}/{call}");
        self.served.borrow().get(&key).copied().unwrap_or(0)
    }

    /// Calls of `activity_id` that went the old way.
    fn old(&self, activity_id: &str, call: &str) -> usize {
        let suffix = format!("/exeunit/{activity_id}/{call}");
        let calls = self.loopback.calls();
        calls.iter().filter(|a| a.ends_with(&suffix)).count()
    }

    /// `ConnectEndpoint` calls to the provider so far.
    fn asked(&self) -> usize {
        let calls = self.loopback.calls();
        let asked = calls
            .iter()
            .filter(|a| a.ends_with("/activity/ConnectActivityEndpoint"));
        asked.count()
    }

    /// The handlers of the ExeUnit of `activity_id`, which count their
    /// calls. A batch `hang` never ends.
    fn serve_calls(&self, activity_id: &str) {
        let address = activity::exeunit::bus_id(activity_id);
        let count = |call: &str| {
            let (served, key) = (self.served.clone(), format!("{activity_id}/{call}"));
            move || *served.borrow_mut().entry(key.clone()).or_default() += 1
        };
        let exec = count("Exec");
        let _ = bus::bind(&address, move |msg: Exec| {
            exec();
            async move {
                if msg.batch_id == "hang" {
                    futures::future::pending::<()>().await;
                }
                Ok(msg.batch_id)
            }
        });
        let results = count("GetExecBatchResults");
        let _ = bus::bind(&address, move |_: GetExecBatchResults| {
            results();
            async { Ok(Vec::<ExeScriptCommandResult>::new()) }
        });
        let running = count("GetRunningCommand");
        let _ = bus::bind(&address, move |_: GetRunningCommand| {
            running();
            async { Ok(Vec::<ExeScriptCommandState>::new()) }
        });
        let state = count("GetActivityState");
        let _ = bus::bind(&address, move |_: GetState| {
            state();
            async { Ok(ActivityState::from(StatePair(State::Ready, None))) }
        });
        let stream = count("StreamExecBatchResults");
        let _ = bus::bind_stream(&address, move |msg: StreamExecBatchResults| {
            stream();
            let n = match msg.batch_id.as_str() {
                "hang" => 3,
                _ => EVENTS,
            };
            let hang = msg.batch_id == "hang";
            let events = futures::stream::iter((0..n).map(move |i| {
                let out = CommandOutput::Bin(vec![i as u8; EVENT_SIZE]);
                Ok::<_, RpcMessageError>(RuntimeEvent::stdout(msg.batch_id.clone(), i, out))
            }));
            // A batch `hang` has three events, then none for ever.
            let rest = futures::stream::pending().take(usize::from(hang));
            events.chain(rest)
        });
    }

    /// An ExeUnit of a new activity with its endpoint, registered with the
    /// provider and confirmed by `Initialized`, as the ExeUnit does; and
    /// the provider's `Create` answer.
    async fn exeunit(&self, activity_id: &str) -> (ExeUnit, CreateResponseCompat) {
        self.exeunit_with(activity_id, Limits::default()).await
    }

    async fn exeunit_with(
        &self,
        activity_id: &str,
        limits: Limits,
    ) -> (ExeUnit, CreateResponseCompat) {
        let exe_unit = self.start_exeunit(activity_id, limits).await;
        let ticket = exe_unit.endpoint.ticket().await.unwrap();
        let created = self.register(activity_id, &exe_unit, ticket, |t| t).await;
        (exe_unit, created)
    }

    /// The ExeUnit of a new activity, its endpoint bound.
    async fn start_exeunit(&self, activity_id: &str, limits: Limits) -> ExeUnit {
        self.db
            .as_dao::<ActivityDao>()
            .create_if_not_exists(activity_id, "agreement")
            .await
            .unwrap();
        self.serve_calls(activity_id);
        let scope = CallScope {
            requestor: self.r,
            provider: self.p,
            activity_id: activity_id.into(),
        };
        let (server, calls) = CallServer::new(scope, limits);
        tokio::task::spawn_local(dispatch_local(calls));
        let stats = server.stats();
        let endpoint = Arc::new(LinkEndpoint::start(on_loopback(), server).unwrap());
        ExeUnit { endpoint, stats }
    }

    /// Registers the endpoint of `exe_unit` with `ticket` and has the
    /// ExeUnit answer its provider's yagna as the ExeUnit does, with its
    /// ticket through `answer`. The provider's `Create` answer.
    async fn register(
        &self,
        activity_id: &str,
        exe_unit: &ExeUnit,
        ticket: String,
        answer: impl Fn(String) -> String + 'static,
    ) -> CreateResponseCompat {
        let admitting = exe_unit.endpoint.clone();
        let answer = Rc::new(answer);
        let _ = bus::bind(
            &activity::exeunit::local_bus_id(activity_id),
            move |msg: AdmitRequestorEndpoint| {
                let (endpoint, answer) = (admitting.clone(), answer.clone());
                async move {
                    let admitted = endpoint.admit(&msg.ticket).await;
                    admitted
                        .map(|a| answer(a.ticket))
                        .map_err(RpcMessageError::Service)
                }
            },
        );
        let registered = bus::service(activity::local::BUS_ID)
            .send(RegisterEndpoint {
                activity_id: activity_id.into(),
                ticket,
                versions: vec![CALLS_VERSION],
            })
            .await
            .unwrap()
            .unwrap();
        let RegisterEndpointResult::Registered { registration_id } = registered else {
            panic!("not registered");
        };
        on_state(activity_id, State::Initialized, Some(&registration_id));
        let created = CreateResponseCompat::Response(CreateResponse {
            activity_id: activity_id.into(),
            credentials: None,
            endpoint: take_offer(activity_id),
        });
        assert!(created.endpoint().is_some());
        created
    }

    fn exeunit_service(&self, activity_id: &str) -> bus::Endpoint {
        ya_net::from(self.r)
            .to(self.p)
            .service(&activity::exeunit::bus_id(activity_id))
    }

    fn exeunit_transfer(&self, activity_id: &str) -> bus::Endpoint {
        ya_net::from(self.r)
            .to(self.p)
            .service_transfer(&activity::exeunit::bus_id(activity_id))
    }

    /// The requestor's calls, as its activity service makes them.
    async fn exec(&self, activity_id: &str, batch_id: &str) -> Result<String, String> {
        let exec = self.exeunit_service(activity_id).send(Exec {
            activity_id: activity_id.into(),
            batch_id: batch_id.into(),
            exe_script: vec![],
            timeout: None,
        });
        match exec.await {
            Ok(Ok(batch_id)) => Ok(batch_id),
            Ok(Err(e)) => Err(e.to_string()),
            Err(e) => Err(e.to_string()),
        }
    }

    async fn results(&self, activity_id: &str) {
        self.exeunit_transfer(activity_id)
            .send(GetExecBatchResults {
                activity_id: activity_id.into(),
                batch_id: "b1".into(),
                timeout: None,
                command_index: None,
            })
            .await
            .unwrap()
            .unwrap();
    }

    async fn running(&self, activity_id: &str) {
        self.exeunit_service(activity_id)
            .send(GetRunningCommand {
                activity_id: activity_id.into(),
                timeout: None,
            })
            .await
            .unwrap()
            .unwrap();
    }

    async fn state(&self, activity_id: &str) {
        self.exeunit_service(activity_id)
            .send(GetState {
                activity_id: activity_id.into(),
                timeout: None,
            })
            .await
            .unwrap()
            .unwrap();
    }

    async fn stream(&self, activity_id: &str) -> Vec<RuntimeEvent> {
        let stream = self
            .exeunit_transfer(activity_id)
            .call_streaming(StreamExecBatchResults {
                activity_id: activity_id.into(),
                batch_id: "b1".into(),
            });
        stream.map(|item| item.unwrap().unwrap()).collect().await
    }

    /// `ConnectEndpoint` as the requestor, over the net, with `ticket`.
    async fn connect_endpoint(&self, activity_id: &str, ticket: String) -> EndpointAddr {
        let offer = ya_net::from(self.r)
            .to(self.p)
            .service(activity::BUS_ID)
            .send(ConnectEndpoint {
                activity_id: activity_id.into(),
                ticket,
                versions: vec![CALLS_VERSION],
            })
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        decode_ticket(&offer.ticket).unwrap()
    }
}

async fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..400 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {}", what);
}

/// The counters now, less those at `start`.
fn since(start: &LinkCounters) -> LinkCounters {
    let now = link_counters();
    LinkCounters {
        link_calls: now.link_calls - start.link_calls,
        old_path_calls: now.old_path_calls - start.old_path_calls,
        fallbacks: now.fallbacks - start.fallbacks,
        failed_calls: now.failed_calls - start.failed_calls,
        redials: now.redials - start.redials,
        refreshed_offers: now.refreshed_offers - start.refreshed_offers,
        ..now
    }
}

/// The cases of the requestor's links, in an order that leaves each the
/// links it expects. One test: the bus and the links are one for the
/// process.
#[actix_rt::test]
async fn calls_of_linked_activities() {
    let _bus = BUS_TESTS.lock().await;
    let w = World::new().await;
    let start = link_counters();
    assert_eq!((start.links, start.endpoints), (0, 0), "{:?}", start);

    // g. Switched off on the requestor (the provider's side, in the same
    // process, registered the endpoint with it on): nothing is started,
    // nothing asked, every call goes the old way.
    let (g, created) = w.exeunit("g").await;
    links::bind(&Settings {
        exeunit_endpoint: Switch::Off,
        ..Default::default()
    });
    on_created(&w.agreement, &created).await;
    links::bind(&Settings::default());
    assert_eq!(w.exec("g", "b1").await, Ok("b1".into()));
    w.running("g").await;
    assert_eq!(
        (w.old("g", "Exec"), w.old("g", "GetRunningCommand")),
        (1, 1)
    );
    assert_eq!(g.dispatched(), 0);
    assert_eq!(w.asked(), 0);
    assert_eq!(since(&start), LinkCounters::default());

    // e. A provider without the feature: a bare activity ID. Nothing is
    // bound, started or asked either.
    w.db.as_dao::<ActivityDao>()
        .create_if_not_exists("e", "agreement")
        .await
        .unwrap();
    w.serve_calls("e");
    on_created(&w.agreement, &CreateResponseCompat::ActivityId("e".into())).await;
    assert_eq!(w.exec("e", "b1").await, Ok("b1".into()));
    assert_eq!(w.old("e", "Exec"), 1);
    assert_eq!(w.asked(), 0);
    assert_eq!(since(&start), LinkCounters::default());
    // Its destroy revokes a link it never had: nothing is started and
    // nothing goes to another node.
    let sent = w.loopback.calls().len();
    revoke("e").await;
    assert_eq!(since(&start), LinkCounters::default());
    assert_eq!(w.loopback.calls().len(), sent);

    // a. `Create` returns once the link is up: the first call is on it.
    // The allowlisted calls go to the ExeUnit, the others the old way. The
    // ExeUnit takes one call at a time.
    let one = Limits {
        requests: 1,
        ..Default::default()
    };
    let (a, created) = w.exeunit_with("a", one).await;
    on_created(&w.agreement, &created).await;
    assert_eq!(link_counters().connected, 1);
    assert_eq!((link_counters().links, link_counters().endpoints), (1, 1));
    assert_eq!(w.asked(), 1);
    assert_eq!(w.exec("a", "b1").await, Ok("b1".into()));
    assert_eq!((a.dispatched(), since(&start).link_calls), (1, 1));
    w.results("a").await;
    w.running("a").await;
    assert_eq!(a.dispatched(), 3);
    assert_eq!(w.served("a", "Exec"), 1);
    for call in ["Exec", "GetExecBatchResults", "GetRunningCommand"] {
        assert_eq!(w.old("a", call), 0, "{}", call);
    }
    w.state("a").await;
    assert_eq!(w.old("a", "GetActivityState"), 1);
    assert_eq!(w.served("a", "GetActivityState"), 1);
    // The net's session to the provider is direct; so is the link (on
    // loopback): it is still used.
    w.loopback.set_p2p(true);
    w.running("a").await;
    w.loopback.set_p2p(false);
    assert_eq!(a.dispatched(), 4);
    let c = since(&start);
    assert_eq!((c.link_calls, c.old_path_calls, c.fallbacks), (4, 0, 0));
    assert_eq!((c.redials, c.refreshed_offers), (0, 0));

    // b. Streamed results over the link: complete and in order.
    let events = w.stream("a").await;
    assert_eq!(events.len(), EVENTS);
    for (i, event) in events.iter().enumerate() {
        assert_eq!(event.index, i);
        match &event.kind {
            RuntimeEventKind::StdOut(CommandOutput::Bin(out)) => {
                assert_eq!(out, &vec![i as u8; EVENT_SIZE])
            }
            other => panic!("{:?}", other),
        }
    }
    assert_eq!(a.dispatched(), 5);
    assert_eq!(w.old("a", "StreamExecBatchResults"), 0);
    assert_eq!(since(&start).link_calls, 5);

    // A destroy drops the link of its activity whatever the activity
    // service saw: here the net connected it without it.
    let (_x, created) = w.exeunit("x").await;
    let connected = bus::service(net::local::BUS_ID)
        .send(ConnectExeUnitLink {
            activity_id: "x".into(),
            agreement_id: w.agreement.agreement_id.clone(),
            requestor_id: w.r,
            provider_id: w.p,
            versions: created.endpoint().unwrap().versions.clone(),
        })
        .await
        .unwrap()
        .unwrap();
    assert!(connected);
    assert_eq!(link_counters().connected, 2);
    revoke("x").await;
    assert_eq!(link_counters().links, 1);

    // An error in the middle of a stream: the ExeUnit's endpoint goes
    // away after three events. The caller's stream ends there, without the
    // error: this bus drops an error item of a stream handler (the net's
    // handler of the call), on the old path too.
    let (s, created) = w.exeunit("s").await;
    on_created(&w.agreement, &created).await;
    assert_eq!(link_counters().connected, 2);
    let asked = w.asked();
    let mut stream = w
        .exeunit_transfer("s")
        .call_streaming(StreamExecBatchResults {
            activity_id: "s".into(),
            batch_id: "hang".into(),
        });
    for i in 0..3 {
        let event = stream.next().await.unwrap().unwrap().unwrap();
        assert_eq!(event.index, i);
    }
    s.endpoint.close().await;
    let rest = tokio::time::timeout(Duration::from_secs(10), stream.collect::<Vec<_>>()).await;
    assert_eq!(rest.map(|rest| rest.len()), Ok(0));
    assert_eq!(w.old("s", "StreamExecBatchResults"), 0);
    assert_eq!(since(&start).failed_calls, 1);
    // The ExeUnit closed the connection: the link asks the provider again,
    // which finds the endpoint gone; the link is dropped. Waited for, so
    // that no ask is still on its way later.
    wait_for("the link of s dropped", || link_counters().links == 1).await;
    assert_eq!(w.asked(), asked + 1);
    assert_eq!(since(&start).refreshed_offers, 0);
    revoke("s").await;

    // A caller that leaves a silent stream (the output of a batch that
    // prints nothing more): this bus tells the net's handler of the call
    // only when the next event comes, so the call keeps its stream and its
    // request slot at the ExeUnit until then. An ExeUnit with no slot left
    // refuses the next call unread, and it goes the old way.
    let (t, created) = w.exeunit_with("t", one).await;
    on_created(&w.agreement, &created).await;
    assert_eq!(link_counters().connected, 2);
    let mut stream = w
        .exeunit_transfer("t")
        .call_streaming(StreamExecBatchResults {
            activity_id: "t".into(),
            batch_id: "hang".into(),
        });
    for _ in 0..3 {
        stream.next().await.unwrap().unwrap().unwrap();
    }
    drop(stream);
    tokio::time::sleep(Duration::from_secs(1)).await;
    w.running("t").await;
    assert_eq!(w.old("t", "GetRunningCommand"), 1);
    assert_eq!(t.stats.refused.load(Ordering::Relaxed), 1);
    assert_eq!(since(&start).fallbacks, 1);
    // Dropping the link cuts the call off.
    revoke("t").await;
    wait_for("the call cut off", || since(&start).failed_calls == 2).await;

    // d. An ExeUnit that answers its provider with the ticket of another
    // endpoint (here a's): the provider gives no offer, there is no link,
    // and `Create` returns at once; the calls go the old way.
    let a_ticket = a.endpoint.ticket().await.unwrap();
    let d = w.start_exeunit("d", Limits::default()).await;
    let d_ticket = d.endpoint.ticket().await.unwrap();
    let created = w
        .register("d", &d, d_ticket, move |_| a_ticket.clone())
        .await;
    let asked = w.asked();
    let started = Instant::now();
    on_created(&w.agreement, &created).await;
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(w.asked(), asked + 1);
    wait_for("the link of d dropped", || link_counters().links == 1).await;
    assert_eq!(w.exec("d", "b1").await, Ok("b1".into()));
    assert_eq!((w.old("d", "Exec"), d.dispatched()), (1, 0));

    // c. A call the ExeUnit refuses unread (busy with the next one) goes
    // the old way. The ExeUnit's endpoint goes away during a call it
    // dispatched: the caller gets an error and the call is not repeated
    // the old way. Later calls go the old way.
    let hanging = {
        let exec = w.exeunit_service("a").send(Exec {
            activity_id: "a".into(),
            batch_id: "hang".into(),
            exe_script: vec![],
            timeout: None,
        });
        tokio::task::spawn_local(exec)
    };
    wait_for("the call dispatched", || w.served("a", "Exec") == 2).await;
    w.running("a").await;
    assert_eq!(w.old("a", "GetRunningCommand"), 1);
    assert_eq!(a.stats.refused.load(Ordering::Relaxed), 1);
    assert_eq!(since(&start).fallbacks, 2);
    let asked = w.asked();
    a.endpoint.close().await;
    let cut_off = hanging.await.unwrap();
    assert!(
        matches!(&cut_off, Err(e) if e.to_string().contains("from the ExeUnit")),
        "{:?}",
        cut_off
    );
    assert_eq!((w.served("a", "Exec"), w.old("a", "Exec")), (2, 0));
    assert_eq!(since(&start).failed_calls, 3);
    // As for s: the link asks the provider, which has no endpoint now, and
    // the link is dropped; no ask of a is on its way in the cases below.
    wait_for("the link of a dropped", || link_counters().links == 0).await;
    assert_eq!(w.asked(), asked + 1);
    // Not a call of a linked activity any more.
    w.running("a").await;
    assert_eq!(w.old("a", "GetRunningCommand"), 2);
    assert_eq!(since(&start).old_path_calls, 0);
    revoke("a").await;
    assert_eq!(link_counters().links, 0);

    // f. The ExeUnit ends the connection; the link asks the provider
    // again (`ConnectEndpoint`), and comes back.
    let (f, created) = w.exeunit("f").await;
    on_created(&w.agreement, &created).await;
    assert_eq!(link_counters().connected, 1);
    let (before, asked) = (since(&start), w.asked());
    f.close_connections().await;
    wait_for("a current offer", || {
        since(&start).refreshed_offers == before.refreshed_offers + 1
    })
    .await;
    wait_for("the link of f back", || link_counters().connected == 1).await;
    assert_eq!(w.asked(), asked + 1);
    assert_eq!(w.exec("f", "b1").await, Ok("b1".into()));
    assert_eq!((f.dispatched(), w.old("f", "Exec")), (1, 0));

    // h. Another requestor endpoint connects to f (as the requestor, so
    // the provider lets it): the ExeUnit admits it in place of the link's
    // endpoint and closes the link's connection. The link asks again with
    // its own ticket, comes back, and the other endpoint is shut out.
    let other = RequestorEndpoint::bind(&on_loopback()).await.unwrap();
    let (before, asked) = (since(&start), w.asked());
    let f_addr = w.connect_endpoint("f", other.ticket().await).await;
    let conn = other.connect(f_addr.clone()).await.unwrap();
    let reason = tokio::time::timeout(Duration::from_secs(20), conn.closed())
        .await
        .unwrap();
    assert!(
        matches!(&reason, ConnectionError::ApplicationClosed(c) if c.error_code == codes::NOT_ADMITTED),
        "{:?}",
        reason
    );
    wait_for("the link of f back again", || {
        link_counters().connected == 1
            && since(&start).refreshed_offers == before.refreshed_offers + 1
    })
    .await;
    assert_eq!(w.asked(), asked + 2);
    let refused = f.endpoint.refused();
    let again = other.connect(f_addr).await;
    if let Ok(conn) = again {
        tokio::time::timeout(Duration::from_secs(10), conn.closed())
            .await
            .unwrap();
    }
    assert_eq!(f.endpoint.refused(), refused + 1);
    other.close().await;
    assert_eq!(w.exec("f", "b2").await, Ok("b2".into()));
    assert_eq!((f.dispatched(), w.old("f", "Exec")), (2, 0));

    // u. An ExeUnit the requestor cannot reach yet (its ticket lists an
    // address that drops everything): `Create` returns after the bound,
    // the calls go the old way, and the link comes up once the address
    // passes packets, without another `Create`.
    let u = w.start_exeunit("u", Limits::default()).await;
    let ticket = u.endpoint.ticket().await.unwrap();
    let real = *decode_ticket(&ticket).unwrap().ip_addrs().next().unwrap();
    let gate = Gate::new(real).await;
    let at = gate.addr;
    let created = w
        .register("u", &u, ticket_at(&ticket, at), move |t| ticket_at(&t, at))
        .await;
    let started = Instant::now();
    let asked = w.asked();
    on_created(&w.agreement, &created).await;
    let took = started.elapsed();
    let bound = EXEUNIT_LINK_CONNECT_BOUND;
    assert!(took >= bound - Duration::from_millis(100), "{:?}", took);
    assert!(took < bound + Duration::from_secs(1), "{:?}", took);
    assert_eq!(w.asked(), asked + 1);
    assert_eq!(link_counters().connected, 1);
    assert_eq!(w.exec("u", "b1").await, Ok("b1".into()));
    assert_eq!((u.dispatched(), w.old("u", "Exec")), (0, 1));
    assert_eq!(since(&start).old_path_calls, 1);
    gate.open();
    wait_for("the link of u", || link_counters().connected == 2).await;
    assert_eq!(w.exec("u", "b2").await, Ok("b2".into()));
    assert_eq!((u.dispatched(), w.old("u", "Exec")), (1, 1));
    revoke("u").await;
    u.endpoint.close().await;

    // And from a provider that does not know `ConnectEndpoint`: one try,
    // then the link is dropped and the calls go the old way.
    let (f2, created) = w.exeunit("f2").await;
    on_created(&w.agreement, &created).await;
    assert_eq!(link_counters().connected, 2);
    let asked = w.asked();
    bus::unbind(activity::BUS_ID).await.unwrap();
    f2.close_connections().await;
    wait_for("the link of f2 dropped", || link_counters().links == 1).await;
    assert_eq!(w.asked(), asked + 1);
    let dropped = since(&start);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(w.asked(), asked + 1);
    assert_eq!(since(&start).redials, dropped.redials);
    assert_eq!(w.exec("f2", "b1").await, Ok("b1".into()));
    assert_eq!((f2.dispatched(), w.old("f2", "Exec")), (0, 1));
    // The other link is still used.
    assert_eq!(w.exec("f", "b3").await, Ok("b3".into()));
    assert_eq!(f.dispatched(), 3);

    revoke("f").await;
    assert_eq!(link_counters().links, 0);
    let c = since(&start);
    log::info!("Link counters of the test: {:?}", c);
}
