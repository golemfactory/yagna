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
    let queued_at = Utc::now().adapt();
    diesel::insert_into(dsl::pay_sync_needed_notifs)
        .values((
            dsl::id.eq(peer_id),
            dsl::last_ping.eq(&queued_at),
            dsl::retries.eq(0),
        ))
        .on_conflict(dsl::id)
        .do_update()
        .set((dsl::last_ping.eq(&queued_at), dsl::retries.eq(0)))
        .execute(conn)?;
    Ok(())
}

pub(super) fn retry(peer_id: NodeId, conn: &mut ConnType) -> DbResult<()> {
    // Repeated REST calls must not keep delaying the first sync attempt.
    let already_queued: bool = diesel::select(diesel::dsl::exists(
        dsl::pay_sync_needed_notifs
            .find(peer_id)
            .filter(dsl::retries.eq(0)),
    ))
    .get_result(conn)?;
    if !already_queued {
        upsert(peer_id, conn)?;
    }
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

    /// Bump retry by 1 and update timestamp
    pub async fn increment_retry(&self, peer_id: NodeId, ts: NaiveDateTime) -> DbResult<()> {
        do_with_transaction(self.pool, "sync_notifs_dao_increment_retry", move |conn| {
            diesel::update(
                dsl::pay_sync_needed_notifs
                    .find(peer_id)
                    .filter(dsl::last_ping.lt(ts.adapt())),
            )
            .set((
                dsl::last_ping.eq(ts.adapt()),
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

    /// Remove the entry only if no new work was queued during delivery.
    pub async fn drop_before(&self, peer_id: NodeId, cutoff: NaiveDateTime) -> DbResult<()> {
        do_with_transaction(self.pool, "sync_notifs_dao_drop_before", move |conn| {
            diesel::delete(
                dsl::pay_sync_needed_notifs
                    .find(peer_id)
                    .filter(dsl::last_ping.lt(cutoff.adapt())),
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
