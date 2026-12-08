use crate::error::DbResult;
use crate::models::invoice_event::{ReadObj, WriteObj};
use crate::schema::pay_invoice_event::dsl as write_dsl;
use crate::schema::pay_invoice_event_read::dsl as read_dsl;
use chrono::NaiveDateTime;
use diesel::{ExpressionMethods, QueryDsl, RunQueryDsl};
use std::borrow::Cow;
use std::collections::HashSet;
use std::convert::TryInto;
use ya_client_model::payment::{InvoiceEvent, InvoiceEventType};
use ya_client_model::NodeId;
use ya_persistence::executor::{
    do_with_transaction, readonly_transaction, AsDao, ConnType, PoolType,
};
use ya_persistence::types::{AdaptTimestamp, Role};

pub fn create(
    invoice_id: String,
    owner_id: NodeId,
    event_type: InvoiceEventType,
    conn: &mut ConnType,
) -> DbResult<()> {
    let event = WriteObj::new(invoice_id, owner_id, event_type)?;
    diesel::insert_into(write_dsl::pay_invoice_event)
        .values(event)
        .execute(conn)?;
    Ok(())
}

/// Returns whether the document already has an event of the given type.
///
/// Events are unique per (document, event type, owner), so this is how
/// state transitions recorded as events are made idempotent.
pub fn exists(
    invoice_id: &str,
    owner_id: NodeId,
    event_type: &InvoiceEventType,
    conn: &mut ConnType,
) -> DbResult<bool> {
    let count: i64 = write_dsl::pay_invoice_event
        .filter(write_dsl::invoice_id.eq(invoice_id))
        .filter(write_dsl::owner_id.eq(owner_id))
        .filter(write_dsl::event_type.eq(event_type.discriminant()))
        .count()
        .get_result(conn)?;
    Ok(count > 0)
}

pub struct InvoiceEventDao<'c> {
    pool: &'c PoolType,
}

impl<'c> AsDao<'c> for InvoiceEventDao<'c> {
    fn as_dao(pool: &'c PoolType) -> Self {
        Self { pool }
    }
}

impl InvoiceEventDao<'_> {
    pub async fn create(
        &self,
        invoice_id: String,
        owner_id: NodeId,
        event_type: InvoiceEventType,
    ) -> DbResult<()> {
        do_with_transaction(self.pool, "invoice_event_dao_create", move |conn| {
            create(invoice_id, owner_id, event_type, conn)
        })
        .await
    }

    pub async fn get_for_invoice_id(
        &self,
        invoice_id: String,
        after_timestamp: Option<NaiveDateTime>,
        max_events: Option<u32>,
        app_session_id: Option<String>,
        requestor_events: Vec<Cow<'static, str>>,
        provider_events: Vec<Cow<'static, str>>,
    ) -> DbResult<Vec<InvoiceEvent>> {
        readonly_transaction(self.pool, "invoice_event_get_for_invoice_id", move |conn| {
            let mut query = read_dsl::pay_invoice_event_read
                .filter(read_dsl::invoice_id.eq(invoice_id))
                .order_by(read_dsl::timestamp.asc())
                .into_boxed();
            if let Some(timestamp) = after_timestamp {
                query = query.filter(read_dsl::timestamp.gt(timestamp.adapt()));
            }
            if let Some(app_session_id) = app_session_id {
                query = query.filter(read_dsl::app_session_id.eq(app_session_id));
            }
            if let Some(limit) = max_events {
                query = query.limit(limit.into());
            }
            let events: Vec<ReadObj> = query.load(conn)?;
            let requestor_events: HashSet<Cow<'static, str>> =
                requestor_events.into_iter().collect();
            let provider_events: HashSet<Cow<'static, str>> = provider_events.into_iter().collect();
            events
                .into_iter()
                .filter(|e| match e.role {
                    Role::Requestor => requestor_events.contains(e.event_type.as_str()),
                    Role::Provider => provider_events.contains(e.event_type.as_str()),
                })
                .map(TryInto::try_into)
                .collect()
        })
        .await
    }

    pub async fn get_for_node_id(
        &self,
        node_id: NodeId,
        after_timestamp: Option<NaiveDateTime>,
        max_events: Option<u32>,
        app_session_id: Option<String>,
        requestor_events: Vec<Cow<'static, str>>,
        provider_events: Vec<Cow<'static, str>>,
    ) -> DbResult<Vec<InvoiceEvent>> {
        readonly_transaction(self.pool, "invoice_event_get_for_node_id", move |conn| {
            let mut query = read_dsl::pay_invoice_event_read
                .filter(read_dsl::owner_id.eq(node_id))
                .order_by(read_dsl::timestamp.asc())
                .into_boxed();
            if let Some(timestamp) = after_timestamp {
                query = query.filter(read_dsl::timestamp.gt(timestamp.adapt()));
            }
            if let Some(app_session_id) = app_session_id {
                query = query.filter(read_dsl::app_session_id.eq(app_session_id));
            }
            if let Some(limit) = max_events {
                query = query.limit(limit.into());
            }
            let events: Vec<ReadObj> = query.load(conn)?;
            let requestor_events: HashSet<Cow<'static, str>> =
                requestor_events.into_iter().collect();
            let provider_events: HashSet<Cow<'static, str>> = provider_events.into_iter().collect();
            events
                .into_iter()
                .filter(|e| match e.role {
                    Role::Requestor => requestor_events.contains(e.event_type.as_str()),
                    Role::Provider => provider_events.contains(e.event_type.as_str()),
                })
                .map(TryInto::try_into)
                .collect()
        })
        .await
    }
}
