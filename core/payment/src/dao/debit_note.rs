use crate::dao::{activity, debit_note_event};
use crate::error::{DbError, DbResult};
use crate::models::debit_note::{DebitNoteForApi, ReadObj, WriteObj};
use crate::schema::pay_activity::dsl as activity_dsl;
use crate::schema::pay_agreement::dsl as agreement_dsl;
use crate::schema::pay_debit_note::dsl;
use bigdecimal::BigDecimal;
use chrono::NaiveDateTime;
use diesel::{
    self, BoolExpressionMethods, ExpressionMethods, JoinOnDsl, OptionalExtension, QueryDsl,
    RunQueryDsl,
};
use std::collections::HashMap;
use std::convert::TryInto;
use ya_client_model::payment::{DebitNote, DebitNoteEventType, DocumentStatus, NewDebitNote};
use ya_client_model::NodeId;
use ya_persistence::executor::{
    do_with_transaction, readonly_transaction, AsDao, ConnType, PoolType,
};
use ya_persistence::types::{BigDecimalField, Role};

pub struct DebitNoteDao<'c> {
    pool: &'c PoolType,
}

impl<'c> AsDao<'c> for DebitNoteDao<'c> {
    fn as_dao(pool: &'c PoolType) -> Self {
        Self { pool }
    }
}

// FIXME: This could probably be a function
macro_rules! query {
    () => {
        dsl::pay_debit_note
            .inner_join(
                activity_dsl::pay_activity.on(dsl::owner_id
                    .eq(activity_dsl::owner_id)
                    .and(dsl::activity_id.eq(activity_dsl::id))),
            )
            .inner_join(
                agreement_dsl::pay_agreement.on(dsl::owner_id
                    .eq(agreement_dsl::owner_id)
                    .and(activity_dsl::agreement_id.eq(agreement_dsl::id))),
            )
            .select((
                dsl::id,
                dsl::owner_id,
                dsl::role,
                dsl::previous_debit_note_id,
                dsl::activity_id,
                dsl::status,
                dsl::timestamp,
                dsl::total_amount_due,
                dsl::usage_counter_vector,
                dsl::payment_due_date,
                dsl::debit_nonce,
                activity_dsl::agreement_id,
                agreement_dsl::peer_id,
                agreement_dsl::payee_addr,
                agreement_dsl::payer_addr,
                agreement_dsl::payment_platform,
            ))
    };
}

pub fn update_status(
    debit_note_ids: &Vec<String>,
    owner_id: NodeId,
    status: DocumentStatus,
    conn: &mut ConnType,
) -> DbResult<()> {
    diesel::update(
        dsl::pay_debit_note
            .filter(dsl::id.eq_any(debit_note_ids))
            .filter(dsl::owner_id.eq(owner_id)),
    )
    .set(dsl::status.eq(status.to_string()))
    .execute(conn)?;
    Ok(())
}

pub fn get_paid_amount_per_activity(
    debit_note_ids: &Vec<String>,
    owner_id: &NodeId,
    conn: &mut ConnType,
) -> DbResult<HashMap<String, BigDecimalField>> {
    // This method is equivalent to the following query:
    // SELECT (activity_id, MAX(amount))
    // FROM pay_debit_note
    // GROUP BY activity_id
    // WHERE id IN debit_note_ids
    // Cannot be done by SQL because amounts are stored as text.

    let debit_note_amounts: Vec<(String, BigDecimalField)> = dsl::pay_debit_note
        .filter(
            dsl::id
                .eq_any(debit_note_ids)
                .and(dsl::owner_id.eq(owner_id)),
        )
        .select((dsl::activity_id, dsl::total_amount_due))
        .load(conn)?;
    let activity_amounts =
        debit_note_amounts
            .into_iter()
            .fold(HashMap::new(), |mut map, (activity_id, amount)| {
                let current_amount = map.entry(activity_id).or_default();
                if &amount > current_amount {
                    *current_amount = amount;
                }
                map
            });
    Ok(activity_amounts)
}

fn check_amount_not_negative(total_amount_due: &BigDecimal) -> DbResult<()> {
    if total_amount_due < &BigDecimal::from(0) {
        return Err(DbError::Query(format!(
            "Debit note amount cannot be negative: {}",
            total_amount_due
        )));
    }
    Ok(())
}

impl DebitNoteDao<'_> {
    pub async fn create_new(
        &self,
        debit_note: NewDebitNote,
        issuer_id: NodeId,
    ) -> DbResult<String> {
        check_amount_not_negative(&debit_note.total_amount_due)?;
        do_with_transaction(self.pool, "debit_note_dao_create_new", move |conn| {
            let (previous_debit_note_id, debit_nonce) = match dsl::pay_debit_note
                .select((dsl::id, dsl::debit_nonce))
                .filter(dsl::activity_id.eq(&debit_note.activity_id))
                .filter(dsl::owner_id.eq(&issuer_id))
                .order_by(dsl::debit_nonce.desc())
                .first::<(String, i32)>(conn)
                .optional()?
            {
                Some((id, nonce)) => (Some(id), Some(nonce)),
                None => (None, None),
            };

            let next_nonce = debit_nonce.map(|nonce| nonce + 1).unwrap_or(0);
            let debit_note =
                WriteObj::issued(debit_note, next_nonce, previous_debit_note_id, issuer_id);
            let debit_note_id = debit_note.id.clone();
            let owner_id = debit_note.owner_id;
            activity::set_amount_due(
                &debit_note.activity_id,
                &debit_note.owner_id,
                &debit_note.total_amount_due,
                conn,
            )?;
            diesel::insert_into(dsl::pay_debit_note)
                .values(debit_note)
                .execute(conn)?;
            debit_note_event::create(
                debit_note_id.clone(),
                owner_id,
                DebitNoteEventType::DebitNoteReceivedEvent,
                conn,
            )?;
            Ok(debit_note_id)
        })
        .await
    }

    pub async fn insert_received(&self, debit_note: DebitNote) -> DbResult<()> {
        check_amount_not_negative(&debit_note.total_amount_due)?;
        do_with_transaction(self.pool, "debit_note_dao_insert_received", move |conn| {
            let (previous_debit_note_id, debit_nonce) = match dsl::pay_debit_note
                .select((dsl::id, dsl::debit_nonce))
                .filter(dsl::activity_id.eq(&debit_note.activity_id))
                .order_by(dsl::debit_nonce.desc())
                .first::<(String, i32)>(conn)
                .optional()?
            {
                Some((id, nonce)) => (Some(id), Some(nonce)),
                None => (None, None),
            };
            let debit_note = WriteObj::received(
                debit_note,
                debit_nonce.map(|n| n + 1).unwrap_or(0),
                previous_debit_note_id,
            );
            let debit_note_id = debit_note.id.clone();
            let owner_id = debit_note.owner_id;
            activity::set_amount_due(
                &debit_note.activity_id,
                &debit_note.owner_id,
                &debit_note.total_amount_due,
                conn,
            )?;
            let activity_id = debit_note.activity_id.clone();
            diesel::insert_into(dsl::pay_debit_note)
                .values(debit_note)
                .execute(conn)?;
            debit_note_event::create(
                debit_note_id,
                owner_id,
                DebitNoteEventType::DebitNoteReceivedEvent,
                conn,
            )?;
            // Payments for earlier debit notes may already cover this one.
            activity::settle_paid_debit_notes(&activity_id, owner_id, conn)?;
            Ok(())
        })
        .await
    }

    pub async fn get(
        &self,
        debit_note_id: String,
        owner_id: Option<NodeId>,
    ) -> DbResult<Option<DebitNote>> {
        readonly_transaction(self.pool, "debit_note_dao_get", move |conn| {
            let mut query = query!().into_boxed();

            query = query.filter(dsl::id.eq(debit_note_id));
            if let Some(owner_id) = owner_id {
                query = query.filter(dsl::owner_id.eq(owner_id))
            }

            let debit_notes: Vec<ReadObj> = query.load(conn)?;
            if let Some(debit_note) = debit_notes.into_iter().next() {
                let debit_note: DebitNote = debit_note.try_into()?;
                Ok(Some(debit_note))
            } else {
                Ok(None)
            }
        })
        .await
    }

    pub async fn list(
        &self,
        role: Option<Role>,
        status: Option<DocumentStatus>,
        payable: Option<bool>,
        activity_id: Option<String>,
    ) -> DbResult<Vec<DebitNoteForApi>> {
        readonly_transaction(self.pool, "debit_note_dao_list", move |conn| {
            let mut query = query!().into_boxed();
            if let Some(role) = role {
                query = query.filter(dsl::role.eq(role.to_string()));
            }
            if let Some(status) = status {
                query = query.filter(dsl::status.eq(status.to_string()));
            }
            if let Some(payable) = payable {
                // Payable debit notes have not-null payment_due_date.
                if payable {
                    query = query.filter(dsl::payment_due_date.is_not_null());
                } else {
                    query = query.filter(dsl::payment_due_date.is_null());
                }
            }
            if let Some(activity_id) = activity_id {
                query = query.filter(dsl::activity_id.eq(activity_id));
            }

            let debit_notes: Vec<ReadObj> = query.order_by(dsl::timestamp.desc()).load(conn)?;
            debit_notes.into_iter().map(TryInto::try_into).collect()
        })
        .await
    }

    pub async fn get_for_node_id(
        &self,
        node_id: NodeId,
        after_timestamp: Option<NaiveDateTime>,
        max_items: Option<u32>,
    ) -> DbResult<Vec<DebitNote>> {
        readonly_transaction(self.pool, "debit_note_dao_get_for_node_id", move |conn| {
            let mut query = query!().filter(dsl::owner_id.eq(node_id)).into_boxed();
            if let Some(date) = after_timestamp {
                query = query.filter(dsl::timestamp.gt(date))
            }
            query = query.order_by(dsl::timestamp.asc());
            if let Some(items) = max_items {
                query = query.limit(items.into())
            }
            let debit_notes: Vec<ReadObj> = query.load(conn)?;
            debit_notes.into_iter().map(TryInto::try_into).collect()
        })
        .await
    }

    /// Marks an issued debit note as delivered to the requestor.
    ///
    /// Only `Issued` debit notes change status, so a repeated call never moves
    /// a debit note back from a later status. A delivered debit note that is
    /// already paid for becomes `Settled`.
    pub async fn mark_received(&self, debit_note_id: String, owner_id: NodeId) -> DbResult<()> {
        do_with_transaction(self.pool, "debit_note_dao_mark_received", move |conn| {
            let activity_id: String = dsl::pay_debit_note
                .find((&debit_note_id, &owner_id))
                .select(dsl::activity_id)
                .first(conn)?;
            diesel::update(
                dsl::pay_debit_note
                    .find((&debit_note_id, &owner_id))
                    .filter(dsl::status.eq(DocumentStatus::Issued.to_string())),
            )
            .set(dsl::status.eq(DocumentStatus::Received.to_string()))
            .execute(conn)?;
            activity::settle_paid_debit_notes(&activity_id, owner_id, conn)
        })
        .await
    }

    /// Records the acceptance of a debit note.
    ///
    /// Acceptance is independent of payment: a debit note that is already
    /// `Settled` (paid before it was accepted) keeps its status, but the
    /// acceptance is still recorded, so that it is reported to the provider
    /// (`send_accept`) and the provider emits `DebitNoteAcceptedEvent`.
    /// A debit note that is covered by the amount already paid becomes `Settled`.
    ///
    /// Idempotent: returns `Ok(false)` without changing anything when the
    /// acceptance has already been recorded, `Ok(true)` otherwise.
    pub async fn accept(&self, debit_note_id: String, owner_id: NodeId) -> DbResult<bool> {
        do_with_transaction(self.pool, "debit_note_dao_accept", move |conn| {
            let (activity_id, amount, role, status): (String, BigDecimalField, Role, String) =
                dsl::pay_debit_note
                    .find((&debit_note_id, &owner_id))
                    .select((
                        dsl::activity_id,
                        dsl::total_amount_due,
                        dsl::role,
                        dsl::status,
                    ))
                    .first(conn)?;
            let status: DocumentStatus = status.try_into()?;

            if debit_note_event::exists(
                &debit_note_id,
                owner_id,
                &DebitNoteEventType::DebitNoteAcceptedEvent,
                conn,
            )? {
                return Ok(false);
            }

            // Accept called on provider is invoked by the requestor, meaning the status must by synchronized.
            // For requestor, a separate `mark_accept_sent` call is required to mark synchronization when the information
            // is delivered to the Provider.
            if role == Role::Requestor {
                diesel::update(
                    dsl::pay_debit_note
                        .filter(dsl::id.eq(debit_note_id.clone()))
                        .filter(dsl::owner_id.eq(owner_id)),
                )
                .set(dsl::send_accept.eq(true))
                .execute(conn)?;
            }

            if status != DocumentStatus::Settled {
                update_status(
                    &vec![debit_note_id.clone()],
                    owner_id,
                    DocumentStatus::Accepted,
                    conn,
                )?;
            }
            activity::set_amount_accepted(&activity_id, &owner_id, &amount, conn)?;
            debit_note_event::create(
                debit_note_id.clone(),
                owner_id,
                DebitNoteEventType::DebitNoteAcceptedEvent,
                conn,
            )?;
            // Settles the debit note if it is already paid for, including zero-amount debit notes.
            activity::settle_paid_debit_notes(&activity_id, owner_id, conn)?;

            Ok(true)
        })
        .await
    }

    /// Returns whether the acceptance of the document has been recorded,
    /// independently of its status (a paid document can be `Settled` without
    /// having been accepted).
    pub async fn is_accepted(&self, debit_note_id: String, owner_id: NodeId) -> DbResult<bool> {
        readonly_transaction(self.pool, "debit_note_dao_is_accepted", move |conn| {
            debit_note_event::exists(
                &debit_note_id,
                owner_id,
                &DebitNoteEventType::DebitNoteAcceptedEvent,
                conn,
            )
        })
        .await
    }

    /// Mark the debit-note as synchronized with the other side.
    ///
    /// Automatically marks all previous debit notes as accept-sent if that's not already the case.
    ///
    /// Err(_) is only produced by DB issues.
    pub async fn mark_accept_sent(
        &self,
        mut debit_note_id: String,
        owner_id: NodeId,
    ) -> DbResult<()> {
        do_with_transaction(self.pool, "debit_note_mark_accept_sent", move |conn| loop {
            // Mark debit note as accept-sent
            let n = diesel::update(
                dsl::pay_debit_note
                    .filter(dsl::id.eq(debit_note_id.clone()))
                    .filter(dsl::owner_id.eq(owner_id))
                    .filter(dsl::send_accept.eq(true)),
            )
            .set(dsl::send_accept.eq(false))
            .execute(conn)
            .map_err(DbError::from)?;

            // Debit note was already marked as accept-sent
            if n == 0 {
                break Ok(());
            }

            // Get id of previous debit note
            let previous = dsl::pay_debit_note
                .select(dsl::previous_debit_note_id)
                .filter(dsl::id.eq(debit_note_id))
                .filter(dsl::owner_id.eq(owner_id))
                .load::<Option<String>>(conn)?;

            // Continue with the previous debit-note
            if let Some(Some(id)) = previous.first() {
                debit_note_id = id.into();
            } else {
                break Ok(());
            }
        })
        .await
    }

    /// Lists debit notes with send_accept
    pub async fn unsent_accepted(
        &self,
        owner_id: NodeId,
        peer_id: NodeId,
    ) -> DbResult<Vec<DebitNote>> {
        readonly_transaction(self.pool, "debit_note_unsent_accepted", move |conn| {
            let read: Vec<ReadObj> = query!()
                .filter(dsl::owner_id.eq(owner_id))
                .filter(dsl::send_accept.eq(true))
                // A debit note paid before it was accepted is `Settled`, but its acceptance
                // still has to be delivered.
                .filter(dsl::status.eq_any([
                    DocumentStatus::Accepted.to_string(),
                    DocumentStatus::Settled.to_string(),
                ]))
                .filter(agreement_dsl::peer_id.eq(peer_id))
                .order_by(dsl::timestamp.desc())
                .load(conn)?;
            let mut debit_notes = Vec::new();
            for obj in read {
                debit_notes.push(obj.try_into()?);
            }

            Ok(debit_notes)
        })
        .await
    }

    /// All debit notes with status Issued or Accepted and provider role
    pub async fn dangling(&self, owner_id: NodeId) -> DbResult<Vec<DebitNote>> {
        readonly_transaction(self.pool, "debit_note_dangling", move |conn| {
            let read: Vec<ReadObj> = query!()
                .filter(dsl::owner_id.eq(owner_id))
                .filter(dsl::role.eq(Role::Provider.to_string()))
                .filter(
                    dsl::status
                        .eq(&DocumentStatus::Issued.to_string())
                        .or(dsl::status.eq(&DocumentStatus::Accepted.to_string())),
                )
                .load(conn)?;

            let mut debit_notes = Vec::new();
            for obj in read {
                debit_notes.push(obj.try_into()?);
            }

            Ok(debit_notes)
        })
        .await
    }

    // TODO: Implement reject debit note
    // pub async fn reject(&self, debit_note_id: String, owner_id: NodeId) -> DbResult<()> {
    //     do_with_transaction(self.pool, move |conn| {
    //         let (activity_id, role): (String, Role) = dsl::pay_debit_note
    //             .find((&debit_note_id, &owner_id))
    //             .select((dsl::activity_id, dsl::role))
    //             .first(conn)?;
    //         update_status(
    //             &vec![debit_note_id.clone()],
    //             &owner_id,
    //             &DocumentStatus::Rejected,
    //             conn,
    //         )?;
    //         if let Role::Provider = role {
    //             debit_note_event::create::<()>(
    //                 debit_note_id,
    //                 owner_id,
    //                 DebitNoteEventType::DebitNoteRejectedEvent,
    //                 None,
    //                 conn,
    //             )?;
    //         }
    //         Ok(())
    //     })
    //     .await
    // }
}
