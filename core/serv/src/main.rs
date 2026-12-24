#![allow(clippy::obfuscated_if_else)]

use actix_web::{middleware, web, App, HttpResponse, HttpServer, Responder};
use anyhow::{Context, Result};
use futures::prelude::*;
use metrics::{counter, gauge};
use ya_healthcheck::HealthcheckService;
#[cfg(feature = "static-openssl")]
extern crate openssl_probe;

#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use std::sync::Arc;
use std::{
    any::TypeId,
    collections::HashMap,
    convert::{TryFrom, TryInto},
    env,
    fmt::Debug,
    path::{Path, PathBuf},
    time::Duration,
};
use structopt::{clap, StructOpt};
use url::Url;
use ya_activity::service::Activity as ActivityService;
use ya_file_logging::start_logger;
use ya_gsb_api::GsbApiService;
use ya_identity::service::Identity as IdentityService;
use ya_market::MarketService;
use ya_metrics::{MetricsPusherOpts, MetricsService};
use ya_net::Net as NetService;
use ya_ntp::ClockCheckOpts;
use ya_payment::PaymentService;
use ya_persistence::executor::{DbExecutor, DbMixedExecutor};
use ya_persistence::service::Persistence as PersistenceService;
use ya_sb_proto::GSB_URL_ENV_VAR;
use ya_service_api::{CliCtx, CommandOutput, ResponseTable};
use ya_service_api_interfaces::Provider;
use ya_service_api_web::{
    middleware::{auth, cors::CorsConfig, Admin, Identity},
    rest_api_host_port, DEFAULT_YAGNA_API_URL, YAGNA_API_URL_ENV_VAR,
};
use ya_sgx::SgxService;
use ya_utils_path::data_dir::DataDir;
use ya_utils_process::lock::ProcLock;
use ya_version::VersionService;
use ya_vpn::VpnService;

use ya_service_bus::{typed as gsb, RpcEndpoint};

mod admin_token;
mod autocomplete;
mod extension;
mod gsb_endpoint;
mod model;

use crate::admin_token::StartupAdminToken;
use crate::extension::Extension;
use autocomplete::CompleteCommand;

use ya_activity::TrackerRef;
use ya_payment::alloc_release_task::init_allocation_release_tasks;
use ya_payment::api::PaymentApiState;
use ya_service_api_web::middleware::cors::AppKeyCors;
use ya_utils_consent::{
    consent_check_before_startup, set_consent_path_in_yagna_dir, ConsentService,
};

lazy_static::lazy_static! {
    static ref DEFAULT_DATA_DIR: String = DataDir::new(clap::crate_name!()).to_string();
}

const FD_METRICS_INTERVAL: Duration = Duration::from_secs(60);

#[derive(StructOpt, Debug)]
#[structopt(about = clap::crate_description!())]
#[structopt(global_setting = clap::AppSettings::ColoredHelp)]
#[structopt(global_setting = clap::AppSettings::DeriveDisplayOrder)]
#[structopt(version = ya_compile_time_utils::version_describe!())]
/// Golem network server.
///
/// By running this software you declare that you have read,
/// understood and hereby accept the disclaimer and
/// privacy warning found at https://docs.golem.network/docs/golem/terms
///
/// Use RUST_LOG env variable to change log level.
struct CliArgs {
    /// Accept the disclaimer and privacy warning found at
    /// {n}https://docs.golem.network/docs/golem/terms
    #[structopt(long)]
    #[cfg_attr(not(feature = "tos"), structopt(hidden = true))]
    accept_terms: bool,

    /// Service data dir
    #[structopt(
        short,
        long = "datadir",
        env = "YAGNA_DATADIR",
        default_value = &*DEFAULT_DATA_DIR,
        hide_env_values = true,
        set = clap::ArgSettings::Global,
    )]
    data_dir: DataDir,

    /// Service Bus (aka GSB) URL
    #[structopt(
        short,
        long,
        env = GSB_URL_ENV_VAR,
        hide_env_values = true,
        set = clap::ArgSettings::Global,
    )]
    gsb_url: Option<Url>,

    /// Return results in JSON format
    #[structopt(long, set = clap::ArgSettings::Global)]
    json: bool,

    #[structopt(hidden = true)]
    #[structopt(long, set = clap::ArgSettings::Global)]
    quiet: bool,

    #[structopt(subcommand)]
    command: CliCommand,
}

impl CliArgs {
    pub fn get_data_dir(&self) -> Result<PathBuf> {
        self.data_dir.get_or_create()
    }

    pub async fn run_command(self, admin_token: Option<StartupAdminToken>) -> Result<()> {
        let (ctx, gsb_endpoint) = self.resolve_context()?;
        env::set_var(GSB_URL_ENV_VAR, gsb_endpoint.url().as_str());

        ctx.output(
            self.command
                .run_command(&ctx, admin_token, &gsb_endpoint)
                .await?,
        )?;
        Ok(())
    }

    fn resolve_context(&self) -> Result<(CliCtx, gsb_endpoint::ResolvedGsbEndpoint)> {
        let is_default_data_dir = self.data_dir == DataDir::new(clap::crate_name!());
        let data_dir = self.get_data_dir()?;
        let gsb_endpoint =
            gsb_endpoint::resolve(self.gsb_url.clone(), &data_dir, is_default_data_dir)?;

        let ctx = CliCtx {
            data_dir,
            gsb_url: Some(gsb_endpoint.url().clone()),
            json_output: self.json,
            quiet: self.quiet,
            accept_terms: if cfg!(feature = "tos") {
                self.accept_terms
            } else {
                true
            },
            ..CliCtx::default()
        };
        Ok((ctx, gsb_endpoint))
    }
}

impl TryFrom<&CliArgs> for CliCtx {
    type Error = anyhow::Error;

    fn try_from(args: &CliArgs) -> Result<Self, Self::Error> {
        args.resolve_context().map(|(ctx, _)| ctx)
    }
}

#[derive(Clone)]
struct ServiceContext {
    ctx: CliCtx,
    dbs: HashMap<TypeId, DbExecutor>,
    mixed_dbs: HashMap<TypeId, DbMixedExecutor>,
    default_db: DbExecutor,
    default_mixed: DbMixedExecutor,
    activity_tracker: ya_activity::TrackerRef,
    payment_api_state: PaymentApiState,
}

impl<S: 'static> Provider<S, DbExecutor> for ServiceContext {
    fn component(&self) -> DbExecutor {
        match self.dbs.get(&TypeId::of::<S>()) {
            Some(db) => db.clone(),
            None => self.default_db.clone(),
        }
    }
}

impl<S: 'static> Provider<S, DbMixedExecutor> for ServiceContext {
    fn component(&self) -> DbMixedExecutor {
        match self.mixed_dbs.get(&TypeId::of::<S>()) {
            Some(db) => db.clone(),
            None => self.default_mixed.clone(),
        }
    }
}

impl<S: 'static> Provider<S, ya_activity::TrackerRef> for ServiceContext {
    fn component(&self) -> ya_activity::TrackerRef {
        self.activity_tracker.clone()
    }
}

impl Provider<PaymentService, PaymentApiState> for ServiceContext {
    fn component(&self) -> PaymentApiState {
        self.payment_api_state.clone()
    }
}

impl<S: 'static> Provider<S, CliCtx> for ServiceContext {
    fn component(&self) -> CliCtx {
        self.ctx.clone()
    }
}

impl<S: 'static> Provider<S, ()> for ServiceContext {
    fn component(&self) {}
}

impl ServiceContext {
    fn make_entry<S: 'static>(path: &Path, name: &str) -> Result<(TypeId, DbExecutor)> {
        Ok((TypeId::of::<S>(), DbExecutor::from_data_dir(path, name)?))
    }

    fn make_mixed_entry<S: 'static>(path: &Path, name: &str) -> Result<(TypeId, DbMixedExecutor)> {
        let disk_db = DbExecutor::from_data_dir(path, name)?;
        let ram_db = DbExecutor::in_memory(name)?;

        Ok((TypeId::of::<S>(), DbMixedExecutor::new(disk_db, ram_db)))
    }

    fn set_metrics_ctx(&mut self, metrics_opts: &MetricsPusherOpts) {
        self.ctx.metrics_ctx = Some(metrics_opts.into())
    }
}

impl TryFrom<CliCtx> for ServiceContext {
    type Error = anyhow::Error;

    fn try_from(ctx: CliCtx) -> Result<Self, Self::Error> {
        let default_name = clap::crate_name!();
        let default_db = DbExecutor::from_data_dir(&ctx.data_dir, default_name)?;
        let dbs = [
            Self::make_entry::<ActivityService>(&ctx.data_dir, "activity")?,
            Self::make_entry::<PaymentService>(&ctx.data_dir, "payment")?,
        ]
        .iter()
        .cloned()
        .collect();

        let market_db = Self::make_mixed_entry::<MarketService>(&ctx.data_dir, "market")?;
        let mixed_dbs = [market_db.clone()].iter().cloned().collect();
        let activity_tracker = TrackerRef::create();

        Ok(ServiceContext {
            ctx,
            dbs,
            mixed_dbs,
            default_db,
            default_mixed: market_db.1,
            activity_tracker,
            payment_api_state: PaymentApiState::default(),
        })
    }
}

#[ya_service_api_derive::services(ServiceContext)]
enum Services {
    #[enable(gsb, cli)]
    Db(PersistenceService),
    #[enable(rest)]
    Healthcheck(HealthcheckService),
    // Metrics service must be activated before all other services
    // to that will use it. Identity service is used by the Metrics,
    // so must be initialized before.
    #[enable(gsb, cli(flatten))]
    Identity(IdentityService),
    #[enable(gsb, rest)]
    Metrics(MetricsService),
    #[enable(gsb, rest, cli)]
    Version(VersionService),
    #[enable(gsb, rest, cli)]
    Net(NetService),
    //TODO enable VpnService::rest for v2 / or create common scope for v1 and v2
    #[enable(rest)]
    Vpn(VpnService),
    #[enable(gsb, rest, cli)]
    Market(MarketService),
    #[enable(gsb, rest, cli)]
    Activity(ActivityService),
    #[enable(gsb, rest, cli)]
    Payment(PaymentService),
    #[enable(cli)]
    Consent(ConsentService),
    #[enable(gsb)]
    SgxDriver(SgxService),
    #[enable(gsb, rest)]
    GsbApi(GsbApiService),
}

#[cfg(not(any(feature = "dummy-driver", feature = "erc20-driver",)))]
compile_error!("At least one payment driver needs to be enabled in order to make payments.");

async fn start_payment_drivers(data_dir: &Path) -> anyhow::Result<Vec<String>> {
    let mut drivers = vec![];
    #[cfg(feature = "dummy-driver")]
    {
        use ya_dummy_driver::{PaymentDriverService, DRIVER_NAME};
        PaymentDriverService::gsb(&()).await?;
        drivers.push(DRIVER_NAME.to_owned());
    }
    #[cfg(feature = "erc20-driver")]
    {
        use ya_erc20_driver::{PaymentDriverService, DRIVER_NAME};
        PaymentDriverService::gsb(data_dir.to_path_buf()).await?;
        drivers.push(DRIVER_NAME.to_owned());
    }
    Ok(drivers)
}

#[allow(clippy::large_enum_variant)]
#[derive(StructOpt, Debug)]
enum CliCommand {
    #[structopt(flatten)]
    #[structopt(setting = clap::AppSettings::DeriveDisplayOrder)]
    Commands(Services),

    #[structopt(name = "complete")]
    #[structopt(setting = structopt::clap::AppSettings::Hidden)]
    Complete(CompleteCommand),

    /// Core service usage
    #[structopt(setting = clap::AppSettings::DeriveDisplayOrder)]
    Service(ServiceCommand),

    /// Extension management
    #[structopt(setting = clap::AppSettings::DeriveDisplayOrder)]
    Extension(ExtensionCommand),

    #[structopt(external_subcommand)]
    #[structopt(setting = structopt::clap::AppSettings::Hidden)]
    Other(Vec<String>),
}

impl CliCommand {
    pub async fn run_command(
        self,
        ctx: &CliCtx,
        admin_token: Option<StartupAdminToken>,
        gsb_endpoint: &gsb_endpoint::ResolvedGsbEndpoint,
    ) -> Result<CommandOutput> {
        match self {
            CliCommand::Commands(command) => {
                start_logger("warn", None, &[], false)?;
                command.run_command(ctx).await
            }
            CliCommand::Complete(complete) => complete.run_command(ctx),
            CliCommand::Service(service) => {
                service.run_command(ctx, admin_token, gsb_endpoint).await
            }
            CliCommand::Extension(ext) => ext.run_command(ctx).await,
            CliCommand::Other(args) => extension::run::<CliArgs>(ctx, args).await,
        }
    }
}

#[derive(StructOpt, Debug)]
enum ExtensionCommand {
    /// List available extensions
    List {},
    /// Autostart extension
    Register { args: Vec<String> },
    /// Remove extension from autostart
    Unregister { name: String },
}

impl ExtensionCommand {
    pub async fn run_command(self, ctx: &CliCtx) -> Result<CommandOutput> {
        match self {
            ExtensionCommand::List {} => {
                let extensions = Extension::list();

                if ctx.json_output {
                    Self::map(extensions.into_iter())
                } else {
                    Self::table(extensions.into_iter())
                }
            }
            ExtensionCommand::Register { mut args } => {
                let mut ext = Extension::find(args.clone())?;
                args.remove(0);

                ext.conf.args = args;
                ext.conf.autostart = true;
                ext.write_conf().await?;

                Ok(CommandOutput::NoOutput)
            }
            ExtensionCommand::Unregister { name } => {
                let mut ext = Extension::find(vec![name])?;
                ext.conf.autostart = false;
                ext.write_conf().await?;

                Ok(CommandOutput::NoOutput)
            }
        }
    }

    fn map<I: Iterator<Item = Extension>>(extensions: I) -> Result<CommandOutput> {
        CommandOutput::object(
            extensions
                .map(|mut ext| {
                    let name = std::mem::take(&mut ext.name);
                    (name, ext)
                })
                .collect::<HashMap<_, _>>(),
        )
    }

    fn table<I: Iterator<Item = Extension>>(extensions: I) -> Result<CommandOutput> {
        Ok(ResponseTable {
            columns: vec![
                "name".into(),
                "autostart".into(),
                "path".into(),
                "args".into(),
            ],
            values: extensions
                .map(|ext| {
                    serde_json::json! {[
                        ext.name,
                        if ext.conf.autostart { 'x' } else { ' ' },
                        ext.path,
                        ext.conf.args.join(" "),
                    ]}
                })
                .collect(),
        }
        .into())
    }
}

#[allow(clippy::large_enum_variant)]
#[derive(StructOpt, Debug)]
enum ServiceCommand {
    /// Runs server in foreground
    Run(ServiceCommandOpts),
    Shutdown(ShutdownOpts),
    /// Compares the local clock against public NTP servers
    CheckClock(ClockCheckOpts),
}

#[derive(StructOpt, Debug)]
struct ServiceCommandOpts {
    /// Service address
    #[structopt(
        short,
        long,
        env = YAGNA_API_URL_ENV_VAR,
        default_value = DEFAULT_YAGNA_API_URL,
        hide_env_values = true,
    )]
    api_url: Url,

    #[structopt(flatten)]
    metrics_opts: MetricsPusherOpts,

    #[structopt(long, env, default_value = "60")]
    max_rest_timeout: u64,

    ///changes log level from info to debug
    #[structopt(long)]
    debug: bool,

    /// Create logs in this directory. Logs are automatically rotated and compressed.
    /// If unset, then `data_dir` is used.
    /// If set to empty string, then logging to files is disabled.
    #[structopt(long, env = "YAGNA_LOG_DIR")]
    log_dir: Option<PathBuf>,

    #[structopt(flatten)]
    cors: CorsConfig,

    #[structopt(flatten)]
    clock_check: ClockCheckOpts,
}

#[cfg(unix)]
async fn sd_notify(unset_environment: bool, state: &str) -> std::io::Result<()> {
    let addr = match env::var_os("NOTIFY_SOCKET") {
        Some(v) => v,
        None => {
            return Ok(());
        }
    };
    if unset_environment {
        env::remove_var("NOTIFY_SOCKET");
    }
    let socket = tokio::net::UnixDatagram::unbound()?;
    socket.send_to(state.as_ref(), addr).await?;
    Ok(())
}

#[derive(StructOpt, Debug)]
struct ShutdownOpts {
    #[structopt(long)]
    gracefully: bool,
}

#[cfg(not(unix))]
async fn sd_notify(_unset_environment: bool, _state: &str) -> std::io::Result<()> {
    // ignore for windows.
    Ok(())
}

impl ServiceCommand {
    async fn run_command(
        &self,
        ctx: &CliCtx,
        admin_token: Option<StartupAdminToken>,
        gsb_endpoint: &gsb_endpoint::ResolvedGsbEndpoint,
    ) -> Result<CommandOutput> {
        // The clock check reads no state and starts nothing, so it stays usable as a
        // diagnostic without stopping on the terms prompt.
        if !ctx.accept_terms && !matches!(self, Self::CheckClock(_)) {
            prompt_terms()?;
        }

        match self {
            Self::Run(ServiceCommandOpts {
                api_url,
                metrics_opts,
                max_rest_timeout,
                log_dir,
                debug,
                cors,
                clock_check,
            }) => {
                let is_rust_log_default =
                    env::var("RUST_LOG").map(|s| s.is_empty()).unwrap_or(true);
                // workaround to silence middleware logger by default
                // to enable it explicitly set RUST_LOG=info or more verbose
                env::set_var(
                    "RUST_LOG",
                    env::var("RUST_LOG").unwrap_or_else(|_| {
                        "info,actix_web::middleware::logger=warn,sqlx=warn".to_string()
                    }),
                );
                if env::var("YAGNA_TRACE_DB_LOCKS") == Ok("1".to_string()) {
                    env::set_var(
                        "RUST_LOG",
                        env::var("RUST_LOG").unwrap_or("info".to_string())
                            + ",ya_payment::timeout_lock=trace,ya_payment::processor=trace",
                    );
                }

                //this force_debug flag sets default log level to debug
                //if the --debug option is set
                let force_debug = *debug;

                let mut module_filters = vec![
                    ("actix_http::response", log::LevelFilter::Off),
                    ("h2", log::LevelFilter::Off),
                    ("hyper", log::LevelFilter::Info),
                    ("reqwest", log::LevelFilter::Info),
                    ("tokio_core", log::LevelFilter::Info),
                    ("tokio_reactor", log::LevelFilter::Info),
                    ("trust_dns_resolver", log::LevelFilter::Info),
                    ("trust_dns_proto", log::LevelFilter::Info),
                    ("web3", log::LevelFilter::Info),
                    ("tokio_util", log::LevelFilter::Off),
                    ("mio", log::LevelFilter::Off),
                    ("sqlx", log::LevelFilter::Info),
                ];

                // if RUST_LOG is default, then set ya_payment::service to debug (investigating rare deadlocks)
                if is_rust_log_default {
                    module_filters.push(("ya_payment::service", log::LevelFilter::Debug));
                    // iroh logs every packet it sends at info, and its spans
                    // under the name of the tracing crate.
                    module_filters.push(("iroh", log::LevelFilter::Warn));
                    module_filters.push(("tracing::span", log::LevelFilter::Warn));
                }

                let logger_handle = start_logger(
                    "info",
                    log_dir.as_deref().or(Some(&ctx.data_dir)).and_then(|path| {
                        match path.components().count() {
                            0 => None,
                            _ => Some(path),
                        }
                    }),
                    &module_filters,
                    force_debug,
                )?;

                let app_name = clap::crate_name!();
                log::info!(
                    "Starting {} service! Version: {}.",
                    app_name,
                    ya_compile_time_utils::version_describe!()
                );
                log::info!("Data directory: {}", ctx.data_dir.display());

                let _lock = ProcLock::new(app_name, &ctx.data_dir)?.lock(std::process::id())?;

                //before running yagna check consents
                consent_check_before_startup(false)?;

                gsb_endpoint::prepare_private_default_parent(gsb_endpoint)
                    .context("preparing private service bus endpoint")?;
                ya_sb_router::bind_gsb_router(ctx.gsb_url.clone())
                    .await
                    .context("binding service bus router")?;
                gsb_endpoint::finalize_private_default_socket(gsb_endpoint)
                    .context("securing private service bus endpoint")?;

                let mut context: ServiceContext = ctx.clone().try_into()?;
                context.set_metrics_ctx(metrics_opts);
                Services::gsb(&context).await?;

                // Only now, with the net service connected to the relay, is outbound
                // UDP known to work; before this a blocked check says nothing about the
                // clock. Bounded by the per-server timeout, as all servers are asked at
                // once, and never fatal - it only reports.
                ya_ntp::check_clock_on_startup(clock_check).await;

                ya_compile_time_utils::report_version_to_metrics();

                start_payment_drivers(&ctx.data_dir).await?;

                let api_host_port = rest_api_host_port(api_url.clone());
                let rest_address = api_host_port.clone();
                let admin = match admin_token {
                    Some(token) => {
                        let default_identity = gsb::service(ya_core_model::identity::BUS_ID)
                            .send(ya_core_model::identity::Get::ByDefault)
                            .await
                            .context("querying the default identity for administrator bootstrap")??
                            .context("Default identity not found for administrator bootstrap")?;
                        Some(auth::AdminCredential::new(
                            token.into_inner(),
                            default_identity.node_id,
                        )?)
                    }
                    None => None,
                };
                let cors = AppKeyCors::new_with_admin(cors, admin).await?;

                let number_of_workers = env::var("YAGNA_HTTP_WORKERS")
                    .ok()
                    .and_then(|x| x.parse().ok())
                    .unwrap_or_else(num_cpus::get)
                    .clamp(1, 256);
                let count_started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let server = HttpServer::new(move || {
                    let app = App::new()
                        .wrap(middleware::Logger::default())
                        .wrap(auth::Auth::new(cors.cache()))
                        .wrap(cors.cors())
                        .wrap(middleware::from_fn(auth::sanitize_query_auth))
                        .route("/dashboard", web::get().to(redirect_to_dashboard))
                        .route("/dashboard/{_:.*}", web::get().to(dashboard_serve))
                        .route("/me", web::get().to(me))
                        .service(forward_gsb);
                    let rest = Services::rest(app, &context);
                    if count_started.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                        == number_of_workers - 1
                    {
                        log::info!(
                            "All {} http workers started - listening on {}",
                            number_of_workers,
                            rest_address
                        );

                        counter!("yagna.service.up", 1);

                        tokio::task::spawn_local(async move {
                            ya_net::hybrid::send_bcast_new_neighbour().await
                        });
                    }
                    rest
                })
                .workers(number_of_workers)
                // this is maximum supported timeout for our REST API
                .keep_alive(std::time::Duration::from_secs(*max_rest_timeout))
                .bind(api_host_port.clone())
                .context(format!("Failed to bind http server on {:?}", api_host_port))?
                .run();

                let _ = extension::autostart(&ctx.data_dir, api_url, &ctx.gsb_url)
                    .await
                    .map_err(|e| log::warn!("Failed to autostart extensions: {e}"));

                {
                    let server_handle = server.handle();
                    gsb::bind(model::BUS_ID, move |request: model::ShutdownRequest| {
                        log::info!(
                            "ShutdownRequest {}",
                            request.graceful.then_some("graceful").unwrap_or("")
                        );
                        let server_handle = server_handle.clone();
                        async move {
                            server_handle.stop(request.graceful).await;
                            Ok(())
                        }
                    });
                }

                tokio::spawn(async {
                    loop {
                        for (fd_type, count) in ya_fd_metrics::fd_metrics() {
                            gauge!(format!("yagna.fds.{fd_type}"), count as i64);
                        }

                        tokio::time::sleep(FD_METRICS_INTERVAL).await;
                    }
                });

                future::try_join(server, sd_notify(false, "READY=1")).await?;

                log::info!("{} service successfully finished!", app_name);

                PaymentService::shut_down().await;
                NetService::shutdown()
                    .await
                    .map_err(|e| log::error!("Error shutting down NET: {}", e))
                    .ok();

                logger_handle.shutdown();
                Ok(CommandOutput::NoOutput)
            }
            Self::Shutdown(opts) => {
                let result = gsb::service(model::BUS_ID)
                    .call(model::ShutdownRequest {
                        graceful: opts.gracefully,
                    })
                    .await?;
                CommandOutput::object(result)
            }
            Self::CheckClock(opts) => {
                start_logger("warn", None, &[], false)?;
                clock_check_output(opts, ctx.json_output).await
            }
        }
    }
}

/// Runs the NTP check on demand and renders it for the CLI.
async fn clock_check_output(opts: &ClockCheckOpts, json_output: bool) -> Result<CommandOutput> {
    let check = ya_ntp::check_clock(opts).await;

    if json_output {
        return CommandOutput::object(serde_json::json!({
            "offsetMs": check.offset_micros().map(|micros| micros as f64 / 1000.),
            "localTime": ya_ntp::local_time_description(),
            "maxOffsetMs": opts.max_offset().as_millis(),
            "verdict": format!("{:?}", check.verdict(opts)).to_lowercase(),
            "withinTolerance": !check.exceeds(opts.max_offset()),
            "servers": check
                .samples
                .iter()
                .map(|sample| serde_json::json!({
                    "server": sample.server,
                    "address": sample.addr.to_string(),
                    "stratum": sample.stratum,
                    "offsetMs": sample.offset_micros() as f64 / 1000.,
                    "roundTripMs": sample.delay.as_micros() as f64 / 1000.,
                }))
                .collect::<Vec<_>>(),
            "failures": check
                .failures
                .iter()
                .map(|(server, error)| serde_json::json!({ "server": server, "error": error }))
                .collect::<Vec<_>>(),
        }));
    }

    println!("Local time: {}", ya_ntp::local_time_description());
    println!("{check}");
    Ok(ResponseTable {
        columns: vec![
            "server".into(),
            "address".into(),
            "stratum".into(),
            "offset".into(),
            "round trip".into(),
        ],
        values: check
            .samples
            .iter()
            .map(|sample| {
                serde_json::json! {[
                    sample.server,
                    sample.addr.to_string(),
                    sample.stratum,
                    ya_ntp::format_offset(sample.offset_micros()),
                    format!("{:.1}ms", sample.delay.as_micros() as f64 / 1000.),
                ]}
            })
            .chain(check.failures.iter().map(|(server, error)| {
                serde_json::json! {[server, "", "", "failed", error]}
            }))
            .collect(),
    }
    .into())
}

fn prompt_terms() -> Result<()> {
    use std::io::Write;

    let header = r#"
By running this software you declare that you have read, understood
and hereby accept the disclaimer and privacy warning found at
https://docs.golem.network/docs/golem/terms

"#;

    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();

    let _ = stdout.write(header.as_bytes())?;
    stdout.flush()?;

    loop {
        let _ = stdout.write("Do you accept the terms and conditions? [yes/no]: ".as_bytes())?;
        stdout.flush()?;

        let mut buffer = String::new();
        stdin.read_line(&mut buffer)?;
        match buffer.to_lowercase().trim() {
            "yes" => return Ok(()),
            "no" => std::process::exit(1),
            _ => (),
        }
    }
}

async fn me(id: Identity) -> impl Responder {
    web::Json(id)
}

#[actix_web::post("/_gsb/{service:.*}")]
async fn forward_gsb(
    admin: Admin,
    service: web::Path<String>,
    data: web::Json<serde_json::Value>,
) -> impl Responder {
    use ya_service_bus::untyped as bus;
    let principal = admin.into_principal();
    let service = format!("/{}", service.into_inner().trim_start_matches('/'));
    let source = format!("/local/{}", principal.identity);

    log::debug!(
        target: "gsb-bridge",
        "subject={} called: {}",
        principal.subject,
        service
    );

    let inner_data = data.into_inner();
    let data = ya_service_bus::serialization::to_vec(&inner_data)
        .map_err(actix_web::error::ErrorBadRequest)?;
    let r = bus::send(&service, &source, &data)
        .await
        .map_err(actix_web::error::ErrorInternalServerError)?;

    let json_resp: serde_json::Value = ya_service_bus::serialization::from_slice(&r)
        .map_err(actix_web::error::ErrorInternalServerError)?;
    Ok::<_, actix_web::Error>(web::Json(json_resp))
}

#[cfg(feature = "dashboard")]
#[derive(rust_embed::RustEmbed)]
#[folder = "dashboard"]
struct Asset;

pub async fn redirect_to_dashboard() -> impl Responder {
    #[cfg(feature = "dashboard")]
    {
        let target = "/dashboard/";
        log::debug!("Redirecting to endpoint: {target}");
        HttpResponse::Ok()
            .status(actix_web::http::StatusCode::PERMANENT_REDIRECT)
            .append_header((actix_web::http::header::LOCATION, target))
            .finish()
    }
    #[cfg(not(feature = "dashboard"))]
    HttpResponse::NotFound().body("404 Not Found")
}

pub async fn dashboard_serve(path: web::Path<String>) -> impl Responder {
    #[cfg(feature = "dashboard")]
    {
        let mut path = path.as_str();
        let mut content = Asset::get(path);
        if content.is_none() && !path.contains('.') {
            path = "index.html";
            content = Asset::get(path);
        }
        log::debug!("Serving frontend file: {path}");
        match content {
            Some(content) => HttpResponse::Ok()
                .content_type(mime_guess::from_path(path).first_or_octet_stream().as_ref())
                .body(content.data.into_owned()),
            None => HttpResponse::NotFound().body("404 Not Found"),
        }
    }
    #[cfg(not(feature = "dashboard"))]
    HttpResponse::NotFound().body(format!("404 Not Found: {}", path))
}

#[actix_rt::main]
async fn main() -> Result<()> {
    let admin_token = admin_token::take_from_environment()?;
    let had_inherited_admin_token = admin_token.is_some();
    dotenv::dotenv().ok();
    admin_token::clear_after_dotenv(had_inherited_admin_token)?;
    init_allocation_release_tasks();

    #[cfg(feature = "static-openssl")]
    unsafe {
        openssl_probe::init_openssl_env_vars();
    }
    let args = CliArgs::from_args();

    set_consent_path_in_yagna_dir()?;
    match args.run_command(admin_token).await {
        Ok(()) => Ok(()),
        Err(err) => {
            //this way runtime/command error is at least possibly visible in yagna logs
            log::error!("Exiting..., error details: {:?}", err);
            Err(err)
        }
    }
}
