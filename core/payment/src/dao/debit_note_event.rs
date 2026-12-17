use crate::error::DbResult;
use crate::models::debit_note_event::{ReadObj, WriteObj};
use crate::schema::pay_debit_note_event::dsl as write_dsl;
use crate::schema::pay_debit_note_event_read::dsl as read_dsl;
use chrono::NaiveDateTime;
use diesel::{BoolExpressionMethods, ExpressionMethods, QueryDsl, RunQueryDsl};
use std::borrow::Cow;
use std::collections::HashSet;
use std::convert::TryInto;
use ya_client_model::payment::{DebitNoteEvent, DebitNoteEventType};
use ya_client_model::NodeId;
use ya_persistence::executor::{
    do_with_transaction, readonly_transaction, AsDao, ConnType, PoolType,
};
use ya_persistence::types::{AdaptTimestamp, Role};

pub fn create(
    debit_note_id: String,
    owner_id: NodeId,
    event_type: DebitNoteEventType,
    conn: &mut ConnType,
) -> DbResult<()> {
    let event = WriteObj::new(debit_note_id, owner_id, event_type)?;
    diesel::insert_into(write_dsl::pay_debit_note_event)
        .values(event)
        .execute(conn)?;
    Ok(())
}

/// Returns whether the document already has an event of the given type.
///
/// Events are unique per (document, event type, owner), so this is how
/// state transitions recorded as events are made idempotent.
pub fn exists(
    debit_note_id: &str,
    owner_id: NodeId,
    event_type: &DebitNoteEventType,
    conn: &mut ConnType,
) -> DbResult<bool> {
    let count: i64 = write_dsl::pay_debit_note_event
        .filter(write_dsl::debit_note_id.eq(debit_note_id))
        .filter(write_dsl::owner_id.eq(owner_id))
        .filter(write_dsl::event_type.eq(event_type.discriminant()))
        .count()
        .get_result(conn)?;
    Ok(count > 0)
}

pub struct DebitNoteEventDao<'c> {
    pool: &'c PoolType,
}

impl<'c> AsDao<'c> for DebitNoteEventDao<'c> {
    fn as_dao(pool: &'c PoolType) -> Self {
        Self { pool }
    }
}

impl DebitNoteEventDao<'_> {
    pub async fn create(
        &self,
        debit_note_id: String,
        owner_id: NodeId,
        event_type: DebitNoteEventType,
    ) -> DbResult<()> {
        do_with_transaction(self.pool, "debit_note_create", move |conn| {
            create(debit_note_id, owner_id, event_type, conn)
        })
        .await
    }

    pub async fn get_for_debit_note_id(
        &self,
        debit_note_id: String,
        after_timestamp: Option<NaiveDateTime>,
        max_events: Option<u32>,
        app_session_id: Option<String>,
        requestor_events: Vec<Cow<'static, str>>,
        provider_events: Vec<Cow<'static, str>>,
    ) -> DbResult<Vec<DebitNoteEvent>> {
        readonly_transaction(self.pool, "debit_note_get_for_debit_note_id", move |conn| {
            let mut query = read_dsl::pay_debit_note_event_read
                .filter(read_dsl::debit_note_id.eq(debit_note_id))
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
    ) -> DbResult<Vec<DebitNoteEvent>> {
        readonly_transaction(self.pool, "debit_note_get_for_node_id", move |conn| {
            let requestor_events: HashSet<_> = requestor_events.into_iter().collect();
            let provider_events: HashSet<_> = provider_events.into_iter().collect();
            let requestor_filter = read_dsl::role
                .eq(Role::Requestor)
                .and(read_dsl::event_type.eq_any(requestor_events));
            let provider_filter = read_dsl::role
                .eq(Role::Provider)
                .and(read_dsl::event_type.eq_any(provider_events));
            let mut query = read_dsl::pay_debit_note_event_read
                .filter(read_dsl::owner_id.eq(node_id))
                .filter(requestor_filter.or(provider_filter))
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
            events.into_iter().map(TryInto::try_into).collect()
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{dao::DebitNoteDao, test_support as fixture};

    #[actix_rt::test]
    async fn filters_events_by_role_before_applying_limit() {
        let db = fixture::database();
        let agreement = fixture::agreement();
        fixture::seed_activity(&db, &agreement, Role::Requestor).await;

        let note = fixture::debit_note(&agreement);
        let note_id = note.debit_note_id.clone();
        db.as_dao::<DebitNoteDao>()
            .insert_received(note)
            .await
            .unwrap();

        let timestamp: NaiveDateTime = "2000-01-01T00:00:00".parse().unwrap();
        let settled = WriteObj {
            timestamp: timestamp.adapt(),
            ..WriteObj::new(
                note_id.clone(),
                fixture::requestor(),
                DebitNoteEventType::DebitNoteSettledEvent,
            )
            .unwrap()
        };
        db.with_transaction("insert_older_debit_note_event", move |conn| {
            diesel::insert_into(write_dsl::pay_debit_note_event)
                .values(settled)
                .execute(conn)?;
            Ok::<_, crate::error::DbError>(())
        })
        .await
        .unwrap();

        let events = db
            .as_dao::<DebitNoteEventDao>()
            .get_for_node_id(
                fixture::requestor(),
                None,
                Some(1),
                None,
                vec!["RECEIVED".into()],
                vec!["SETTLED".into()],
            )
            .await
            .unwrap();

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].debit_note_id, note_id);
        assert_eq!(events[0].event_type.discriminant(), "RECEIVED");
    }
}
