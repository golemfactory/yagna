// External crates
use actix_web::web::{get, post, Data, Json, Path, Query};
use actix_web::{HttpResponse, Scope};
use serde_json::value::Value::Null;
use std::borrow::Cow;
use std::time::Instant;
// Workspace uses
use metrics::{counter, timing};
use ya_client_model::payment::*;
use ya_core_model::payment::public::{
    AcceptInvoice, AcceptRejectError, CancelError, CancelInvoice, RejectInvoiceV2, SendError,
    SendInvoice, BUS_ID as PUBLIC_SERVICE,
};
use ya_core_model::payment::RpcMessageError;
use ya_net::RemoteEndpoint;
use ya_persistence::executor::DbExecutor;
use ya_persistence::types::Role;
use ya_service_api_web::middleware::Identity;
use ya_service_bus::timeout::IntoTimeoutFuture;

// Local uses
use super::PaymentApiState;
use crate::dao::*;
use crate::error::{DbError, Error};
use crate::payment_sync::SYNC_NOTIFS_NOTIFY;
use crate::utils::provider::get_agreement_id;
use crate::utils::*;

pub fn register_endpoints(scope: Scope) -> Scope {
    scope
        // Shared
        .route("/invoices", get().to(get_invoices))
        .route("/invoices/{invoice_id}", get().to(get_invoice))
        .route(
            "/invoices/{invoice_id}/payments",
            get().to(get_invoice_payments),
        )
        .route("/invoiceEvents", get().to(get_invoice_events))
        // Provider
        .route("/invoices", post().to(issue_invoice))
        .route("/invoices/{invoice_id}/send", post().to(send_invoice))
        .route("/invoices/{invoice_id}/cancel", post().to(cancel_invoice))
        // Requestor
        .route("/invoices/{invoice_id}/accept", post().to(accept_invoice))
        .route("/invoices/{invoice_id}/reject", post().to(reject_invoice))
}

async fn get_invoices(
    db: Data<DbExecutor>,
    query: Query<params::FilterParams>,
    id: Identity,
) -> HttpResponse {
    let node_id = id.identity;
    let after_timestamp = query.after_timestamp.map(|d| d.naive_utc());
    let max_items = query.max_items;
    let dao: InvoiceDao = db.as_dao();
    match dao
        .get_for_node_id(node_id, after_timestamp, max_items)
        .await
    {
        Ok(invoices) => response::ok(invoices),
        Err(e) => response::server_error(&e),
    }
}

async fn get_invoice(
    db: Data<DbExecutor>,
    path: Path<params::InvoiceId>,
    id: Identity,
) -> HttpResponse {
    let invoice_id = path.invoice_id.clone();
    let node_id = id.identity;
    let dao: InvoiceDao = db.as_dao();
    match dao.get(invoice_id, node_id).await {
        Ok(Some(invoice)) => response::ok(invoice),
        Ok(None) => response::not_found(),
        Err(e) => response::server_error(&e),
    }
}

async fn get_invoice_payments(
    db: Data<DbExecutor>,
    path: Path<params::InvoiceId>,
    id: Identity,
) -> HttpResponse {
    let invoice_id = path.invoice_id.clone();
    let node_id = id.identity;

    let dao: PaymentDao = db.as_dao();
    let payments = match dao
        .get_for_node_id(node_id, None, None, None, None, None)
        .await
    {
        Ok(payments) => payments,
        Err(e) => return response::server_error(&e),
    };

    let dao: InvoiceDao = db.as_dao();
    let invoice = dao.get(invoice_id.clone(), node_id).await;

    match invoice {
        Ok(Some(invoice)) => match dao.get(invoice_id, node_id).await {
            Ok(Some(invoice)) => {
                let invoice_payments: Vec<Signed<Payment>> = payments
                    .iter()
                    .filter(|p| {
                        p.payload
                            .activity_payments
                            .iter()
                            .any(|p| invoice.activity_ids.contains(&p.activity_id))
                            || p.payload
                                .agreement_payments
                                .iter()
                                .any(|p| invoice.agreement_id == p.agreement_id)
                    })
                    .cloned()
                    .collect();

                response::ok(invoice_payments)
            }
            Ok(None) => response::not_found(),
            Err(e) => response::server_error(&e),
        },
        Err(e) => response::server_error(&e),
        Ok(None) => response::not_found(),
    }
}

async fn get_invoice_events(
    db: Data<DbExecutor>,
    query: Query<params::EventParams>,
    req: actix_web::HttpRequest,
    id: Identity,
) -> HttpResponse {
    counter!("payment.invoices.events.query", 1);

    let requestor_events: Vec<Cow<'static, str>> = req
        .headers()
        .get("X-Requestor-Events")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.split(',').map(|s| Cow::Owned(s.to_owned())).collect())
        .unwrap_or_else(|| vec!["RECEIVED".into(), "CANCELLED".into()]);

    let provider_events: Vec<Cow<'static, str>> = req
        .headers()
        .get("X-Provider-Events")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.split(',').map(|s| Cow::Owned(s.to_owned())).collect())
        .unwrap_or_else(|| {
            vec![
                "ACCEPTED".into(),
                "REJECTED".into(),
                "SETTLED".into(),
                "CANCELLED".into(),
            ]
        });
    let node_id = id.identity;
    let timeout_secs = query.timeout.unwrap_or(params::DEFAULT_EVENT_TIMEOUT);
    let after_timestamp = query.after_timestamp.map(|d| d.naive_utc());
    let max_events = query.max_events;
    let app_session_id = &query.app_session_id;

    let dao: InvoiceEventDao = db.as_dao();
    let getter = || async {
        dao.get_for_node_id(
            node_id,
            after_timestamp,
            max_events,
            app_session_id.clone(),
            requestor_events.clone(),
            provider_events.clone(),
        )
        .await
    };

    match listen_for_events(getter, timeout_secs).await {
        Ok(events) => response::ok(events),
        Err(e) => response::server_error(&e),
    }
}

// Provider

async fn issue_invoice(db: Data<DbExecutor>, body: Json<NewInvoice>, id: Identity) -> HttpResponse {
    let invoice = body.into_inner();
    let agreement_id = invoice.agreement_id.clone();
    let activity_ids = invoice.activity_ids.clone().unwrap_or_default();

    let agreement = match get_agreement(
        agreement_id.clone(),
        ya_client_model::market::Role::Provider,
    )
    .await
    {
        Ok(Some(agreement)) => agreement,
        Ok(None) => return response::bad_request(&format!("Agreement not found: {agreement_id}")),
        Err(e) => return response::server_error(&e),
    };

    for activity_id in activity_ids.iter() {
        match get_agreement_id(activity_id.clone(), ya_client_model::market::Role::Provider).await {
            Ok(Some(id)) if id != agreement_id => {
                return response::bad_request(&format!(
                    "Activity {activity_id} belongs to agreement {id} not {agreement_id}"
                ));
            }
            Ok(None) => {
                return response::bad_request(&format!("Activity not found: {activity_id}"))
            }
            Err(e) => return response::server_error(&e),
            _ => (),
        }
    }

    let node_id = id.identity;
    if &node_id != agreement.provider_id() {
        return response::unauthorized();
    }

    match async move {
        db.as_dao::<AgreementDao>()
            .create_if_not_exists(agreement, node_id, Role::Provider)
            .await?;

        let dao: ActivityDao = db.as_dao();
        for activity_id in activity_ids {
            dao.create_if_not_exists(activity_id, node_id, Role::Provider, agreement_id.clone())
                .await?;
        }

        let dao: InvoiceDao = db.as_dao();
        let invoice_id = dao.create_new(invoice, node_id).await?;
        let invoice = dao.get(invoice_id.clone(), node_id).await?;

        log::info!("Invoice [{invoice_id}] for Agreement [{agreement_id}] issued.");
        counter!("payment.invoices.provider.issued", 1);
        Ok(invoice)
    }
    .await
    {
        Ok(Some(invoice)) => response::created(invoice),
        Ok(None) => response::server_error(&"Database error"),
        Err(DbError::Query(e)) => response::bad_request(&e),
        Err(e) => response::server_error(&e),
    }
}

async fn send_invoice(
    db: Data<DbExecutor>,
    path: Path<params::InvoiceId>,
    query: Query<params::Timeout>,
    id: Identity,
) -> HttpResponse {
    let start = Instant::now();

    let invoice_id = path.invoice_id.clone();
    let node_id = id.identity;
    let dao: InvoiceDao = db.as_dao();

    log::debug!("Requested send invoice [{invoice_id}]");
    counter!("payment.invoices.provider.sent.call", 1);

    let invoice = match dao.get(invoice_id.clone(), node_id).await {
        Ok(Some(invoice)) => invoice,
        Ok(None) => return response::not_found(),
        Err(e) => return response::server_error(&e),
    };

    if invoice.status != DocumentStatus::Issued {
        return response::ok(Null); // Invoice has been already sent
    }
    let timeout = query.timeout.unwrap_or(params::DEFAULT_ACK_TIMEOUT);
    let agreement_id = invoice.agreement_id.clone();
    let recipient_id = invoice.recipient_id;

    let result = async move {
        match async move {
            let invoice_id = invoice.invoice_id.clone();
            log::debug!(
                "Sending invoice [{}] to [{}].",
                invoice_id,
                invoice.recipient_id
            );

            ya_net::from(node_id)
                .to(invoice.recipient_id)
                .service(PUBLIC_SERVICE)
                .call(SendInvoice(invoice))
                .await??;
            dao.mark_received(invoice_id, node_id).await?;
            Ok(())
        }
        .timeout(Some(timeout))
        .await
        {
            Ok(Ok(_)) => {
                log::info!(
                    "Invoice [{invoice_id}] for Agreement [{agreement_id}] sent to [{recipient_id}]."
                );
                counter!("payment.invoices.provider.sent", 1);
                response::ok(Null)
            }
            Ok(Err(Error::Rpc(RpcMessageError::Send(SendError::BadRequest(e))))) => {
                response::bad_request(&e)
            }
            Ok(Err(e)) => response::server_error(&e),
            Err(_) => response::timeout(&"Timeout sending Invoice to remote Node."),
        }
    }
    .await;

    timing!("payment.invoices.provider.sent.time", start, Instant::now());
    result
}

async fn cancel_invoice(
    db: Data<DbExecutor>,
    path: Path<params::InvoiceId>,
    query: Query<params::Timeout>,
    id: Identity,
) -> HttpResponse {
    let start = Instant::now();

    let invoice_id = path.invoice_id.clone();
    let node_id = id.identity;
    let dao: InvoiceDao = db.as_dao();

    log::debug!("Requested cancel invoice [{}]", invoice_id);
    counter!("payment.invoices.provider.cancelled.call", 1);

    let invoice = match dao.get(invoice_id.clone(), node_id).await {
        Ok(Some(invoice)) => invoice,
        Ok(None) => return response::not_found(),
        Err(e) => return response::server_error(&e),
    };

    match invoice.status {
        DocumentStatus::Issued => (),
        DocumentStatus::Received => (),
        DocumentStatus::Rejected => (),
        DocumentStatus::Cancelled => return response::ok(Null),
        DocumentStatus::Accepted | DocumentStatus::Settled | DocumentStatus::Failed => {
            return response::conflict(&"Invoice already accepted by requestor")
        }
    }

    let timeout = query.timeout.unwrap_or(params::DEFAULT_ACK_TIMEOUT);
    let agreement_id = invoice.agreement_id.clone();

    let result = async move {
        match async move {
            log::debug!(
                "Canceling invoice [{}] sent to [{}].",
                invoice.invoice_id,
                invoice.recipient_id
            );

            ya_net::from(node_id)
                .to(invoice.recipient_id)
                .service(PUBLIC_SERVICE)
                .call(CancelInvoice {
                    invoice_id: invoice.invoice_id.clone(),
                    recipient_id: invoice.recipient_id,
                })
                .await??;
            dao.cancel(invoice.invoice_id, node_id).await?;
            Ok(())
        }
        .timeout(Some(timeout))
        .await
        {
            Ok(Ok(_)) => {
                counter!("payment.invoices.provider.cancelled", 1);
                log::info!("Invoice [{invoice_id}] for Agreement [{agreement_id}] cancelled.");
                response::ok(Null)
            }
            Ok(Err(Error::Rpc(RpcMessageError::Cancel(CancelError::Conflict)))) => {
                response::conflict(&"Invoice already accepted by requestor")
            }
            Ok(Err(e)) => response::server_error(&e),
            Err(_) => response::timeout(&"Timeout canceling Invoice on remote Node."),
        }
    }
    .await;

    timing!(
        "payment.invoices.provider.cancelled.time",
        start,
        Instant::now()
    );
    result
}

// Requestor

async fn accept_invoice(
    db: Data<DbExecutor>,
    state: Data<PaymentApiState>,
    path: Path<params::InvoiceId>,
    query: Query<params::Timeout>,
    body: Json<Acceptance>,
    id: Identity,
) -> HttpResponse {
    let start = Instant::now();

    let invoice_id = path.invoice_id.clone();
    let node_id = id.identity;
    let acceptance = body.into_inner();
    let allocation_id = acceptance.allocation_id.clone();

    log::debug!("Requested accept invoice [{}]", invoice_id);
    counter!("payment.invoices.requestor.accepted.call", 1);

    let dao: InvoiceDao = db.as_dao();

    log::trace!("Querying DB for Invoice [{}]", invoice_id);
    let invoice = match dao.get(invoice_id.clone(), node_id).await {
        Ok(Some(invoice)) => invoice,
        Ok(None) => return response::not_found(),
        Err(e) => return response::server_error(&e),
    };

    // Required to serialize complex DB access patterns related to debit note / invoice acceptances.
    let _agreement_lock = state.lock_agreement(invoice.agreement_id.clone()).await;

    if invoice.amount != acceptance.total_amount_accepted {
        return response::bad_request(&"Invalid amount accepted");
    }

    match invoice.status {
        DocumentStatus::Received => (),
        DocumentStatus::Rejected => (),
        DocumentStatus::Failed => (),
        // An invoice covered by debit note payments is already `Settled`, but its
        // acceptance still has to be recorded and delivered to the provider.
        DocumentStatus::Accepted | DocumentStatus::Settled => {
            match dao.requeue_acceptance(invoice_id.clone(), node_id).await {
                Ok(true) => {
                    SYNC_NOTIFS_NOTIFY.notify_one();
                    return response::ok(Null);
                }
                Ok(false) => (),
                Err(e) => return response::server_error(&e),
            }
        }
        DocumentStatus::Cancelled => return response::bad_request(&"Invoice cancelled"),
        DocumentStatus::Issued => return response::server_error(&"Illegal status: issued"),
    }

    let agreement_id = invoice.agreement_id.clone();
    log::trace!(
        "Querying DB for Agreement [{}] for Invoice [{}]",
        agreement_id,
        invoice_id
    );
    let agreement = match db
        .as_dao::<AgreementDao>()
        .get(agreement_id.clone(), node_id)
        .await
    {
        Ok(Some(agreement)) => agreement,
        Ok(None) => {
            return response::server_error(&format!("Agreement {} not found", agreement_id))
        }
        Err(e) => return response::server_error(&e),
    };
    // OK when invoice.amount is greater than or equal to agreement.amount_accepted
    if invoice.amount < agreement.total_amount_accepted.0 {
        let msg = format!(
            "Invoice is smaller than agreement.total_amount_accepted. \
            invoice_id={}, invoice_amount={}, total_amount_accepted={}",
            &invoice_id, &invoice.amount, &agreement.total_amount_accepted
        );
        log::warn!("{}", msg);
        return response::bad_request(&msg);
    }
    let amount_to_pay = &invoice.amount - &agreement.total_amount_accepted.0;

    // The allocation is only needed to fund an expenditure. A document that is already
    // covered (e.g. `Settled` before it was accepted) or has nothing left to pay must be
    // acceptable even when its allocation has since been released.
    if amount_to_pay > 0 {
        log::trace!(
            "Querying DB for Allocation [{}] for Invoice [{}]",
            allocation_id,
            invoice_id
        );
        let allocation = match db
            .as_dao::<AllocationDao>()
            .get(allocation_id.clone(), node_id)
            .await
        {
            Ok(AllocationStatus::Active(allocation)) => allocation,
            Ok(AllocationStatus::Gone) => {
                return response::gone(&format!(
                    "Allocation {} has been already released",
                    allocation_id
                ))
            }
            Ok(AllocationStatus::NotFound) => {
                return response::bad_request(&format!("Allocation {} not found", allocation_id))
            }
            Err(e) => return response::server_error(&e),
        };

        // The invoice's platform comes from the agreement; the allocation's is chosen by
        // the caller. Accepting across a mismatch strands the obligation permanently:
        // batch resolution advances the agreement's scheduled amount for the invoice, but
        // looks for covering expenditures only among allocations on the batch's own
        // platform, and the scheduled amount is never decreased. Reject before any state
        // is written.
        if allocation.payment_platform != invoice.payment_platform {
            let msg = format!(
                "Allocation {} is on payment platform {}, but invoice {} is on {}",
                allocation_id, allocation.payment_platform, invoice_id, invoice.payment_platform
            );
            log::warn!("{}", msg);
            return response::bad_request(&msg);
        }

        if amount_to_pay > allocation.remaining_amount {
            let msg = format!(
                "Not enough funds. Allocated: {} Needed: {}",
                allocation.remaining_amount, amount_to_pay
            );

            counter!("payment.invoices.requestor.not-enough-funds", 1);
            return response::bad_request(&msg);
        }
    }

    let expenditure = (amount_to_pay > 0).then(|| SpendFromAllocationArgs {
        owner_id: node_id,
        allocation_id,
        agreement_id: agreement_id.clone(),
        activity_id: None,
        amount: amount_to_pay,
    });
    match dao
        .accept_with_expenditure(invoice_id.clone(), node_id, expenditure)
        .await
    {
        Ok(true) => SYNC_NOTIFS_NOTIFY.notify_one(),
        Ok(false) => return response::ok(Null),
        Err(e) => return response::server_error(&e),
    }

    let timeout = query.timeout.unwrap_or(params::DEFAULT_ACK_TIMEOUT);
    let result = async move {
        let issuer_id = invoice.issuer_id;
        let accept_msg = AcceptInvoice::new(invoice_id.clone(), acceptance, issuer_id);
        match async move {
            log::debug!("Sending AcceptInvoice [{}] to [{}]", invoice_id, issuer_id);
            let send_result = ya_net::from(node_id)
                .to(issuer_id)
                .service(PUBLIC_SERVICE)
                .call(accept_msg)
                .await;

            if let Ok(response) = send_result {
                response?;
                log::debug!("AcceptInvoice delivered for [{invoice_id}]");
                dao.mark_accept_sent(invoice_id.clone(), node_id).await?;
            } else {
                log::debug!("AcceptInvoice not delivered for [{invoice_id}]");
            }

            Ok(())
        }
        .timeout(Some(timeout))
        .await
        {
            Ok(Ok(_)) => {
                counter!("payment.invoices.requestor.accepted", 1);
                log::info!(
                    "Invoice [{}] for Agreement [{}] accepted.",
                    path.invoice_id,
                    agreement_id
                );
                response::ok(Null)
            }
            Ok(Err(Error::Rpc(RpcMessageError::AcceptReject(AcceptRejectError::BadRequest(
                e,
            ))))) => response::bad_request(&e),
            Ok(Err(e)) => response::server_error(&e),
            Err(_) => response::timeout(&"Timeout accepting Invoice on remote Node."),
        }
    }
    .await;

    timing!(
        "payment.invoices.requestor.accepted.time",
        start,
        Instant::now()
    );
    result
}

async fn reject_invoice(
    db: Data<DbExecutor>,
    path: Path<params::InvoiceId>,
    query: Query<params::Timeout>,
    body: Json<Rejection>,
    id: Identity,
) -> HttpResponse {
    let start = Instant::now();

    let invoice_id = path.invoice_id.clone();
    let node_id = id.identity;
    let rejection = body.into_inner();

    log::debug!("Requested reject invoice [{}]", invoice_id);
    counter!("payment.invoices.requestor.rejected.call", 1);

    let dao: InvoiceDao = db.as_dao();
    let sync_dao: SyncNotifsDao = db.as_dao();

    log::trace!("Querying DB for Invoice [{}]", invoice_id);
    let invoice = match dao.get(invoice_id.clone(), node_id).await {
        Ok(Some(invoice)) => invoice,
        Ok(None) => return response::not_found(),
        Err(e) => return response::server_error(&e),
    };

    match invoice.status {
        DocumentStatus::Received => (),
        DocumentStatus::Rejected => return response::ok(Null),
        DocumentStatus::Failed => (),
        DocumentStatus::Accepted => return response::bad_request(&"Invoice accepted"),
        DocumentStatus::Settled => return response::bad_request(&"Invoice settled"),
        DocumentStatus::Cancelled => return response::bad_request(&"Invoice cancelled"),
        DocumentStatus::Issued => return response::server_error(&"Illegal status: issued"),
    }

    let timeout = query.timeout.unwrap_or(params::DEFAULT_ACK_TIMEOUT);
    let result = async move {
        let issuer_id = invoice.issuer_id;
        let reject_msg = RejectInvoiceV2::new(invoice_id.clone(), rejection.clone(), issuer_id);
        match async move {
            log::trace!("Rejecting Invoice [{}] in DB", invoice_id);
            dao.reject(invoice_id.clone(), node_id, rejection).await?;
            log::trace!("Invoice rejected successfully for [{}]", invoice_id);

            log::debug!(
                "Sending RejectInvoiceV2 [{}] to [{}]",
                invoice_id,
                issuer_id
            );
            let send_result = ya_net::from(node_id)
                .to(issuer_id)
                .service(PUBLIC_SERVICE)
                .call(reject_msg)
                .await;

            if let Ok(response) = send_result {
                log::debug!("RejectInvoiceV2 delivered");
                dao.mark_reject_sent(invoice_id.clone(), node_id).await?;
                response?;
            } else {
                log::debug!("RejectInvoiceV2 not delivered");
                sync_dao.upsert(issuer_id).await?;
                SYNC_NOTIFS_NOTIFY.notify_one();
            }

            Ok(())
        }
        .timeout(Some(timeout))
        .await
        {
            Ok(Ok(_)) => {
                counter!("payment.invoices.requestor.rejected", 1);
                log::info!("Invoice [{}] rejected.", path.invoice_id);
                response::ok(Null)
            }
            Ok(Err(Error::Rpc(RpcMessageError::AcceptReject(AcceptRejectError::BadRequest(
                e,
            ))))) => response::bad_request(&e),
            Ok(Err(e)) => response::server_error(&e),
            Err(_) => response::timeout(&"Timeout rejecting Invoice on remote Node."),
        }
    }
    .await;

    timing!(
        "payment.invoices.requestor.rejected.time",
        start,
        Instant::now()
    );
    result
}

#[cfg(test)]
mod security_tests {
    use super::*;
    use crate::test_support as fixture;
    use actix_web::http::StatusCode;

    #[actix_rt::test]
    async fn acceptance_rejects_platform_mismatch_without_writing_state() {
        let _guard = crate::test_support::BUS_LOCK.lock().await;
        let _net = fixture::bind_acceptance_receiver();
        for (platform, accepted) in [(fixture::OTHER_PLATFORM, false), (fixture::PLATFORM, true)] {
            let db = fixture::database();
            let agreement = fixture::agreement();
            fixture::seed_activity(&db, &agreement, Role::Requestor).await;
            let document = fixture::invoice(&agreement);
            db.as_dao::<InvoiceDao>()
                .insert_received(document.clone())
                .await
                .unwrap();
            let allocation_id = fixture::allocation(&db, platform).await;
            let response = accept_invoice(
                Data::new(db.clone()),
                Data::new(PaymentApiState::default()),
                Path::from(params::InvoiceId {
                    invoice_id: document.invoice_id.clone(),
                }),
                Query(params::Timeout { timeout: Some(1.0) }),
                Json(Acceptance {
                    total_amount_accepted: 10.into(),
                    allocation_id: allocation_id.clone(),
                }),
                Identity::admin(fixture::requestor()),
            )
            .await;
            assert_eq!(
                response.status(),
                if accepted {
                    StatusCode::OK
                } else {
                    StatusCode::BAD_REQUEST
                }
            );
            fixture::assert_acceptance_state(
                &db,
                &agreement.agreement_id,
                &allocation_id,
                accepted,
            )
            .await;
            let stored = db
                .as_dao::<InvoiceDao>()
                .get(document.invoice_id, fixture::requestor())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                stored.status,
                if accepted {
                    DocumentStatus::Accepted
                } else {
                    DocumentStatus::Received
                }
            );
            let activity = db
                .as_dao::<ActivityDao>()
                .get(fixture::ACTIVITY.into(), fixture::requestor())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                activity.total_amount_scheduled.0,
                bigdecimal::BigDecimal::from(0)
            );
        }
    }

    /// A document with nothing left to pay must be accepted without an active allocation,
    /// e.g. when it was covered by debit-note payments and the allocation was released.
    #[actix_rt::test]
    async fn acceptance_without_amount_to_pay_does_not_need_allocation() {
        let _guard = crate::test_support::BUS_LOCK.lock().await;
        let _net = fixture::bind_acceptance_receiver();
        let db = fixture::database();
        let agreement = fixture::agreement();
        fixture::seed_activity(&db, &agreement, Role::Requestor).await;
        let mut document = fixture::invoice(&agreement);
        document.amount = 0.into();
        db.as_dao::<InvoiceDao>()
            .insert_received(document.clone())
            .await
            .unwrap();
        let response = accept_invoice(
            Data::new(db.clone()),
            Data::new(PaymentApiState::default()),
            Path::from(params::InvoiceId {
                invoice_id: document.invoice_id.clone(),
            }),
            Query(params::Timeout { timeout: Some(1.0) }),
            Json(Acceptance {
                total_amount_accepted: 0.into(),
                allocation_id: "released-allocation".into(),
            }),
            Identity::admin(fixture::requestor()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        // `accept` is a no-op once the acceptance has been recorded.
        assert!(!db
            .as_dao::<InvoiceDao>()
            .accept(document.invoice_id, fixture::requestor())
            .await
            .unwrap());
    }
}
