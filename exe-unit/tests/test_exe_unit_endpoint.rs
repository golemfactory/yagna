//! The ExeUnit with its own endpoint, started by the provider's real
//! activity service: the requestor's `Create` answer says the ExeUnit has
//! an endpoint; the requestor's `ConnectEndpoint` gets its offer once the
//! ExeUnit admitted the requestor's endpoint, and a requestor (a plain
//! iroh endpoint, no yagna) dials it from the offer's ticket alone and
//! sends its calls there, where the ExeUnit answers them.

use std::net::SocketAddr;
use std::time::{Duration, SystemTime};

use test_context::test_context;

use ya_client_model::activity::{ExeScriptCommand, ExeScriptCommandResult, ExeScriptCommandState};
use ya_client_model::market::agreement::State as AgreementState;
use ya_client_model::market::Agreement;
use ya_client_model::NodeId;
use ya_core_model::activity::{self, RpcMessageError};
use ya_core_model::{identity, market};
use ya_data_channel::codes;
use ya_data_channel::endpoint::{decode_ticket, Addresses, EndpointConfig, RequestorEndpoint};
use ya_data_channel::exeunit::CALLS_VERSION;
use ya_data_channel::gsb;
use ya_data_channel::iroh::endpoint::{Connection, ConnectionError};
use ya_data_channel::iroh::EndpointAddr;
use ya_data_channel::voucher::testing::TestSigner;
use ya_data_channel::voucher::SignedVoucher;
use ya_framework_basic::async_drop::DroppableTestContext;
use ya_framework_basic::log::enable_logs;
use ya_framework_basic::temp_dir;
use ya_framework_basic::test_dirs::cargo_binary;
use ya_mock_runtime::testing::{create_exe_unit, exe_unit_config};
use ya_persistence::executor::DbExecutor;
use ya_sb_proto::codec::GsbMessage;
use ya_service_bus::{serialization, typed as bus, ResponseChunk, RpcEndpoint};

struct ActivityContext {
    db: DbExecutor,
    tracker: ya_activity::TrackerRef,
}

impl ya_service_api_interfaces::Provider<ya_activity::service::Activity, DbExecutor>
    for ActivityContext
{
    fn component(&self) -> DbExecutor {
        self.db.clone()
    }
}

impl ya_service_api_interfaces::Provider<ya_activity::service::Activity, ya_activity::TrackerRef>
    for ActivityContext
{
    fn component(&self) -> ya_activity::TrackerRef {
        self.tracker.clone()
    }
}

/// The agreement of the test resources, between `provider` and
/// `requestor`.
fn agreement(provider: NodeId, requestor: NodeId) -> serde_json::Value {
    let path = ya_framework_basic::resource!("agreement.json");
    let mut agreement: serde_json::Value =
        serde_json::from_reader(std::fs::File::open(path).unwrap()).unwrap();
    agreement["demand"]["requestorId"] = serde_json::json!(requestor);
    agreement["offer"]["providerId"] = serde_json::json!(provider);
    agreement
}

/// The agreement as the provider's market gives it.
fn market_agreement(agreement_id: &str, provider: NodeId, requestor: NodeId) -> Agreement {
    serde_json::from_value(serde_json::json!({
        "agreementId": agreement_id,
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

/// `ConnectEndpoint` of the requestor `r` with the ticket of `requestor`:
/// the ExeUnit's address, checked against the voucher.
async fn connect_endpoint(
    r: NodeId,
    p: NodeId,
    activity_id: &str,
    requestor: &RequestorEndpoint,
) -> Option<EndpointAddr> {
    let offer = bus::service(activity::BUS_ID)
        .send_as(
            r,
            activity::ConnectEndpoint {
                activity_id: activity_id.into(),
                ticket: requestor.ticket().await,
                versions: vec![CALLS_VERSION],
            },
        )
        .await
        .unwrap()
        .unwrap()?;
    let voucher = SignedVoucher::verify(&offer.voucher, SystemTime::now()).unwrap();
    assert_eq!((voucher.principal(), voucher.counterparty()), (p, r));
    assert_eq!(voucher.activity_id, activity_id);
    let addr = decode_ticket(&offer.ticket).unwrap();
    assert_eq!(addr.id.as_bytes(), &voucher.subject_endpoint);
    Some(addr)
}

/// One call of the requestor `r` on its connection to the ExeUnit's
/// endpoint, as the requestor's yagna sends it; returns the body of its
/// only reply.
async fn call<T: serde::Serialize>(
    conn: &Connection,
    r: NodeId,
    address: String,
    msg: &T,
) -> Vec<u8> {
    let body = serialization::to_vec(msg).unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    let frame = gsb::encode_request(r, address, "1".into(), body, false).unwrap();
    send.write_all(&frame).await.unwrap();
    send.finish().unwrap();
    let buf = recv.read_to_end(1 << 20).await.unwrap();
    match gsb::decode_message(&buf) {
        Ok(Some(GsbMessage::CallReply(reply))) => match gsb::reply_item(reply) {
            (Ok(ResponseChunk::Full(body)), true) => body,
            (Ok(_), _) => panic!("not one full reply"),
            (Err(e), _) => panic!("{}", e),
        },
        _ => panic!("no reply"),
    }
}

#[cfg_attr(not(feature = "system-test"), ignore)]
#[test_context(DroppableTestContext)]
#[serial_test::serial]
async fn test_exe_unit_endpoint(ctx: &mut DroppableTestContext) -> anyhow::Result<()> {
    enable_logs(false);
    let dir = temp_dir!("exe-unit-endpoint")?;
    let temp_dir = dir.path();

    // The requestor `r` and the provider `p`, whose identity service signs
    // here.
    let signer = TestSigner::new();
    let (r, p) = (signer.generate(), signer.generate());
    let agreement_json = agreement(p, r);
    let agreement_path = temp_dir.join("agreement.json");
    std::fs::write(&agreement_path, agreement_json.to_string())?;
    let agreement_id = agreement_json["agreementId"].as_str().unwrap().to_string();
    let approved = market_agreement(&agreement_id, p, r);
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

    // The provider's yagna: its net's answer (no relay, all addresses: the
    // machine may have no public one) and the activity service.
    ya_net::exeunit_endpoint::bind(&ya_net::exeunit_endpoint::Settings {
        exeunit_endpoint_addresses: ya_net::exeunit_endpoint::Addresses::All,
        ..Default::default()
    });
    let db = DbExecutor::in_memory("exe-unit-endpoint")?;
    let mut tracker = ya_activity::TrackerRef::create();
    let (_, mut events) = tracker.subscribe().await?;
    ya_activity::service::Activity::gsb(&ActivityContext { db, tracker }).await?;

    // The requestor creates the activity; the provider starts the ExeUnit
    // for it.
    let create = tokio::task::spawn_local(bus::service(activity::BUS_ID).send_as(
        r,
        activity::Create {
            provider_id: p,
            agreement_id: agreement_id.clone(),
            timeout: Some(60.0),
            requestor_pub_key: None,
        },
    ));
    let activity_id = loop {
        let event = serde_json::to_value(events.recv().await?)?;
        if let Some(id) = event["activities"][0]["id"].as_str() {
            break id.to_string();
        }
    };
    let mut config = exe_unit_config(temp_dir, &agreement_path, cargo_binary("ya-mock-runtime")?);
    config.service_id = Some(activity_id.clone());
    config.report_url = Some(activity::local::BUS_ID.into());
    let exe = create_exe_unit(config, ctx).await?;

    let created = create.await?.unwrap().unwrap();
    assert_eq!(created.activity_id(), activity_id);
    let endpoint = created
        .endpoint()
        .expect("an endpoint in the Create answer");
    assert_eq!(endpoint.versions, vec![CALLS_VERSION]);

    // The requestor connects: the ExeUnit admits its endpoint, which dials
    // from the ticket and calls the ExeUnit.
    let requestor = requestor_endpoint().await;
    let addr = connect_endpoint(r, p, &activity_id, &requestor)
        .await
        .expect("an offer");
    let conn = requestor.connect(addr.clone()).await.unwrap();
    let exeunit = |method: &str| format!("/net/{p}/exeunit/{activity_id}/{method}");
    let running = call(
        &conn,
        r,
        exeunit("GetRunningCommand"),
        &activity::GetRunningCommand {
            activity_id: activity_id.clone(),
            timeout: None,
        },
    )
    .await;
    let running: Result<Vec<ExeScriptCommandState>, RpcMessageError> =
        serialization::from_slice(&running)?;
    // The ExeUnit's answer: nothing runs yet.
    match running {
        Err(RpcMessageError::NotFound(e)) => assert!(e.contains(&activity_id), "{}", e),
        other => panic!("{:?}", other),
    }
    // The ExeUnit's own checks apply: another activity is refused.
    let refused = call(
        &conn,
        r,
        exeunit("GetRunningCommand"),
        &activity::GetRunningCommand {
            activity_id: "another".into(),
            timeout: None,
        },
    )
    .await;
    let refused: Result<Vec<ExeScriptCommandState>, RpcMessageError> =
        serialization::from_slice(&refused)?;
    match refused {
        Err(e) => assert!(e.to_string().contains("Invalid activity id"), "{}", e),
        other => panic!("{:?}", other),
    }

    // The requestor connects again from another endpoint: the ExeUnit
    // takes it in place of the first, whose connection it closes and which
    // it refuses after that.
    let second = requestor_endpoint().await;
    let again = connect_endpoint(r, p, &activity_id, &second)
        .await
        .expect("an offer");
    assert_eq!(again.id, addr.id);
    let reason = tokio::time::timeout(Duration::from_secs(10), conn.closed()).await?;
    assert!(
        matches!(&reason, ConnectionError::ApplicationClosed(c) if c.error_code == codes::NOT_ADMITTED),
        "{:?}",
        reason
    );
    if let Ok(conn) = requestor.connect(addr.clone()).await {
        let reason = tokio::time::timeout(Duration::from_secs(10), conn.closed()).await?;
        assert!(
            matches!(&reason, ConnectionError::ApplicationClosed(c) if c.error_code == codes::NOT_ADMITTED),
            "{:?}",
            reason
        );
    }
    let conn = second.connect(again).await.unwrap();

    // A batch, run and followed on the endpoint.
    let batch = call(
        &conn,
        r,
        exeunit("Exec"),
        &activity::Exec {
            activity_id: activity_id.clone(),
            batch_id: "batch".into(),
            exe_script: vec![ExeScriptCommand::Terminate {}],
            timeout: None,
        },
    )
    .await;
    let batch: Result<String, RpcMessageError> = serialization::from_slice(&batch)?;
    assert_eq!(batch.unwrap(), "batch");
    let results = async {
        loop {
            let results = call(
                &conn,
                r,
                exeunit("GetExecBatchResults"),
                &activity::GetExecBatchResults {
                    activity_id: activity_id.clone(),
                    batch_id: "batch".into(),
                    timeout: Some(1.0),
                    command_index: None,
                },
            )
            .await;
            let results: Result<Vec<ExeScriptCommandResult>, RpcMessageError> =
                serialization::from_slice(&results).unwrap();
            match results.unwrap().last() {
                Some(last) if last.is_batch_finished => return last.clone(),
                _ => tokio::time::sleep(Duration::from_millis(200)).await,
            }
        }
    };
    let last = tokio::time::timeout(Duration::from_secs(30), results).await?;
    assert_eq!(last.index, 0);

    // Ended: no offer any more.
    exe.shutdown().await?;
    assert_eq!(connect_endpoint(r, p, &activity_id, &requestor).await, None);
    requestor.close().await;
    second.close().await;
    Ok(())
}
