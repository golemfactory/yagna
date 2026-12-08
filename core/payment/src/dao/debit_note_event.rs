use crate::error::DbResult;
use crate::models::debit_note_event::{ReadObj, WriteObj};
use crate::schema::pay_debit_note_event::dsl as write_dsl;
use crate::schema::pay_debit_note_event_read::dsl as read_dsl;
use chrono::NaiveDateTime;
use diesel::{BoolExpressionMethods, ExpressionMethods, QueryDsl, RunQueryDsl};
use std::borrow::Cow;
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

fn owned(event_types: Vec<Cow<'static, str>>) -> Vec<String> {
    event_types.into_iter().map(Cow::into_owned).collect()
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
            // Event types must be filtered in SQL, before LIMIT. Filtering after LIMIT
            // returns an empty page when `max_events` events of other types follow the
            // cursor, and the client can never move the cursor past them.
            query = query.filter(
                read_dsl::role
                    .eq(Role::Requestor.to_string())
                    .and(read_dsl::event_type.eq_any(owned(requestor_events)))
                    .or(read_dsl::role
                        .eq(Role::Provider.to_string())
                        .and(read_dsl::event_type.eq_any(owned(provider_events)))),
            );
            if let Some(limit) = max_events {
                query = query.limit(limit.into());
            }
            let events: Vec<ReadObj> = query.load(conn)?;
            events.into_iter().map(TryInto::try_into).collect()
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
            let mut query = read_dsl::pay_debit_note_event_read
                .filter(read_dsl::owner_id.eq(node_id))
                .order_by(read_dsl::timestamp.asc())
                .into_boxed();
            if let Some(timestamp) = after_timestamp {
                query = query.filter(read_dsl::timestamp.gt(timestamp.adapt()));
            }
            if let Some(app_session_id) = app_session_id {
                query = query.filter(read_dsl::app_session_id.eq(app_session_id));
            }
            // Event types must be filtered in SQL, before LIMIT. Filtering after LIMIT
            // returns an empty page when `max_events` events of other types follow the
            // cursor, and the client can never move the cursor past them.
            query = query.filter(
                read_dsl::role
                    .eq(Role::Requestor.to_string())
                    .and(read_dsl::event_type.eq_any(owned(requestor_events)))
                    .or(read_dsl::role
                        .eq(Role::Provider.to_string())
                        .and(read_dsl::event_type.eq_any(owned(provider_events)))),
            );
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
    use crate::dao::{DebitNoteDao, DebitNoteEventDao};
    use crate::test_support::{self as fixture, requestor};
    use std::borrow::Cow;
    use ya_client_model::payment::DebitNoteEventType;
    use ya_persistence::types::Role;

    fn types(names: &[&'static str]) -> Vec<Cow<'static, str>> {
        names.iter().copied().map(Cow::Borrowed).collect()
    }

    /// Events of types the client did not ask for must not use up `max_events`:
    /// otherwise the page is empty, and the client cannot move its cursor past them.
    #[actix_rt::test]
    async fn event_types_are_filtered_before_max_events() {
        let db = fixture::database();
        let agreement = fixture::agreement();
        fixture::seed_activity(&db, &agreement, Role::Requestor).await;
        let notes: DebitNoteDao = db.as_dao();
        let events: DebitNoteEventDao = db.as_dao();

        let mut settled = Vec::new();
        for _ in 0..5 {
            let note = fixture::debit_note(&agreement);
            settled.push(note.debit_note_id.clone());
            notes.insert_received(note).await.unwrap();
        }
        let cursor = events
            .get_for_node_id(requestor(), None, None, None, types(&["RECEIVED"]), vec![])
            .await
            .unwrap()
            .last()
            .unwrap()
            .event_date
            .naive_utc();

        // A batch of payments: more SETTLED events than `max_events`, then a new debit note.
        for id in settled {
            events
                .create(id, requestor(), DebitNoteEventType::DebitNoteSettledEvent)
                .await
                .unwrap();
        }
        let new_note = fixture::debit_note(&agreement);
        let new_note_id = new_note.debit_note_id.clone();
        notes.insert_received(new_note).await.unwrap();

        let page = events
            .get_for_node_id(
                requestor(),
                Some(cursor),
                Some(3),
                None,
                types(&["RECEIVED", "CANCELLED"]),
                types(&["ACCEPTED", "REJECTED", "SETTLED", "CANCELLED"]),
            )
            .await
            .unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].debit_note_id, new_note_id);
        assert!(matches!(
            page[0].event_type,
            DebitNoteEventType::DebitNoteReceivedEvent
        ));

        let page = events
            .get_for_debit_note_id(
                new_note_id.clone(),
                None,
                Some(1),
                None,
                types(&["CANCELLED"]),
                vec![],
            )
            .await
            .unwrap();
        assert!(page.is_empty());
    }
}
