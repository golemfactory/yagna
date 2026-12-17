use crate::error::DbResult;
use crate::models::sync_notifs::ReadObj;
use crate::schema::pay_sync_needed_notifs::dsl;

use chrono::{NaiveDateTime, Utc};
use diesel::{self, ExpressionMethods, QueryDsl, RunQueryDsl};

use ya_client_model::NodeId;
use ya_persistence::executor::{
    do_with_transaction, readonly_transaction, AsDao, ConnType, PoolType,
};
use ya_persistence::types::AdaptTimestamp;

pub(super) fn upsert(peer_id: NodeId, conn: &mut ConnType) -> DbResult<()> {
    // Keep the first enqueue time (or the start of the last attempt). More
    // work for this peer may shorten the backoff, but must never delay it.
    diesel::insert_into(dsl::pay_sync_needed_notifs)
        .values((
            dsl::id.eq(peer_id),
            dsl::last_ping.eq(Utc::now().adapt()),
            dsl::retries.eq(0),
        ))
        .on_conflict(dsl::id)
        .do_update()
        .set(dsl::retries.eq(0))
        .execute(conn)?;
    Ok(())
}

pub struct SyncNotifsDao<'c> {
    pool: &'c PoolType,
}

impl<'c> AsDao<'c> for SyncNotifsDao<'c> {
    fn as_dao(pool: &'c PoolType) -> Self {
        Self { pool }
    }
}

impl SyncNotifsDao<'_> {
    /// Creates a new sync notif tracking entry for given node-id
    pub async fn upsert(&self, peer_id: NodeId) -> DbResult<()> {
        do_with_transaction(self.pool, "sync_notifs_dao_upsert", move |conn| {
            upsert(peer_id, conn)
        })
        .await
    }

    /// Count the attempt before reading pending documents. An enqueue during
    /// delivery resets the counter to zero, protecting the new work from cleanup.
    pub async fn begin_attempt(&self, peer_id: NodeId, started: NaiveDateTime) -> DbResult<()> {
        do_with_transaction(self.pool, "sync_notifs_dao_begin_attempt", move |conn| {
            diesel::update(dsl::pay_sync_needed_notifs.find(peer_id))
                .set((
                    dsl::last_ping.eq(started.adapt()),
                    dsl::retries.eq(dsl::retries + 1),
                ))
                .execute(conn)?;
            Ok(())
        })
        .await
    }

    /// Remove the entry.
    pub async fn drop(&self, peer_id: NodeId) -> DbResult<()> {
        do_with_transaction(self.pool, "sync_notifs_dao_drop", move |conn| {
            diesel::delete(dsl::pay_sync_needed_notifs.find(peer_id)).execute(conn)?;
            Ok(())
        })
        .await
    }

    /// Only the attempt that delivered all outstanding work may remove the entry.
    pub async fn finish_attempt(&self, peer_id: NodeId, started: NaiveDateTime) -> DbResult<()> {
        do_with_transaction(self.pool, "sync_notifs_dao_finish_attempt", move |conn| {
            diesel::delete(
                dsl::pay_sync_needed_notifs
                    .find(peer_id)
                    .filter(dsl::last_ping.eq(started.adapt()))
                    .filter(dsl::retries.gt(0)),
            )
            .execute(conn)?;
            Ok(())
        })
        .await
    }

    /// List all planned syncs
    pub async fn list(&self) -> DbResult<Vec<ReadObj>> {
        readonly_transaction(self.pool, "sync_notifs_dao_list", move |conn| {
            let sync_notif = dsl::pay_sync_needed_notifs.load(conn)?;

            Ok(sync_notif)
        })
        .await
    }
}
