use ya_persistence::executor::DbExecutor;
use ya_service_api_interfaces::{Provider, Service};

use crate::{api, db::migrations, exeunit_endpoint, provider, TrackerRef};

pub struct Activity;

impl Service for Activity {
    type Cli = crate::cli::ActivityCli;
}

impl Activity {
    pub async fn gsb<Context: Provider<Self, DbExecutor> + Provider<Self, TrackerRef>>(
        ctx: &Context,
    ) -> anyhow::Result<()> {
        let db: DbExecutor = ctx.component();
        let tracker_ref: TrackerRef = ctx.component();
        db.apply_migration(migrations::MIGRATIONS)?;
        provider::service::bind_gsb(&db, tracker_ref);
        exeunit_endpoint::bind_gsb(&db);
        Ok(())
    }

    pub fn rest<Context: Provider<Self, DbExecutor> + Provider<Self, TrackerRef>>(
        ctx: &Context,
    ) -> actix_web::Scope {
        api::web_scope(&ctx.component(), ctx.component())
    }
}
