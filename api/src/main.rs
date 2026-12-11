use crate::auth::{DebugJwksClient, DeviceJwtSigner};
use crate::event::PublicEvent;
use crate::sentry::Sentry;
use crate::user::CurrentUser;
use ::sentry::integrations::tower::{NewSentryLayer, SentryHttpLayer};
use axum::body::Body;
use axum::error_handling::HandleErrorLayer;
use axum::extract::{DefaultBodyLimit, MatchedPath};
use axum::http::{Request, StatusCode};
use axum::response::Redirect;
use axum::{Extension, Router, middleware, routing::get};
use config::Config;
use futures::future::BoxFuture;
use middlewares::authorization::{AccountsConfig, AuthorizationConfig};
use sqlx::pool::PoolConnectionMetadata;
use sqlx::postgres::{PgConnection, PgPool, PgPoolOptions};
use sqlx::{Connection, Executor, Row};
use std::env;
use std::fs::File;
use std::future::ready;
use std::io::Read;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::broadcast::Sender;
use tokio::sync::{Mutex, Semaphore, broadcast};
use tower::ServiceBuilder;
use tower_http::cors::CorsLayer;
use tower_http::decompression::RequestDecompressionLayer;
use tower_http::{sensitive_headers::SetSensitiveRequestHeadersLayer, trace::TraceLayer};
use tracing::info;
use utoipa::openapi::security::{Http, HttpAuthScheme, SecurityScheme};
use utoipa::{Modify, OpenApi};
use utoipa_axum::{
    router::{OpenApiRouter, UtoipaMethodRouterExt},
    routes,
};
use utoipa_swagger_ui::SwaggerUi;

mod auth;
mod command;
mod config;
mod dashboard;
mod deployment;
mod device;
mod distribution;
mod error;
mod event;
mod files;
mod handlers;
mod health;
mod holder;
mod home;
mod ip_address;
mod lan;
mod logging;
mod logstream;
mod mcp;
mod metric;
mod middlewares;
mod modem;
pub mod network;
mod os;
mod package;
mod relay;
mod release;
mod restart;
mod rollout;
mod sentry;
pub mod slack;
mod smith;
mod storage;
mod telemetry;
mod upload_token;
mod user;

#[derive(Clone, Debug)]
pub struct State {
    pg_pool: PgPool,
    config: &'static Config,
    public_events: Arc<Mutex<Sender<PublicEvent>>>,
    authorization: Arc<AuthorizationConfig>,
    accounts: Arc<AccountsConfig>,
    jwks_client: DebugJwksClient,
    device_jwt_signer: DeviceJwtSigner,
    upload_permits: Arc<Semaphore>,
    home_permits: Arc<Semaphore>,
    home_queue_permits: Arc<Semaphore>,
    home_cache: Arc<smith::HomeCache>,
}

#[cfg(test)]
impl State {
    pub(crate) fn test_state(pool: PgPool) -> anyhow::Result<Self> {
        Self::test_state_with_cdn(pool, None)
    }

    pub(crate) fn test_state_with_cdn(pool: PgPool, cdn: Option<&str>) -> anyhow::Result<Self> {
        Self::test_state_with_config(pool, |config| {
            config.device_upload_cdn_url = cdn.map(str::to_string);
        })
    }

    pub(crate) fn test_state_with_config(
        pool: PgPool,
        configure: impl FnOnce(&mut Config),
    ) -> anyhow::Result<Self> {
        use ed25519_dalek::pkcs8::EncodePrivateKey;
        use std::collections::HashMap;

        let pem =
            ed25519_dalek::SigningKey::from_bytes(&[7; 32]).to_pkcs8_pem(Default::default())?;
        let signer = DeviceJwtSigner::new(pem.as_str(), "upload-test".into(), 3600)?;
        let mut config = Config {
            database_url: String::new(),
            packages_bucket_name: "packages".into(),
            assets_bucket_name: "upload-assets".into(),
            data_engine_bucket_name: "upload-sensitive".into(),
            aws_region: "us-east-1".into(),
            sentry_url: None,
            slack_hook_url: None,
            deployment_slack_hook_url: None,
            victoria_metrics_client: None,
            victoria_metrics_read_client: None,
            ip_api_key: None,
            registration_ip_allowlist: config::RegistrationIpAllowlist::parse(None)?,
            auth0_issuer: "http://127.0.0.1".into(),
            auth0_audience: "upload-test".into(),
            cloudfront: config::CloudFrontConfig {
                package_domain_name: String::new(),
                package_key_pair_id: String::new(),
                package_private_key: String::new(),
            },
            dashboard_excluded_labels: vec![],
            device_jwt_private_key_pem: pem.to_string(),
            device_jwt_issuer: "upload-test".into(),
            device_jwt_ttl_seconds: 3600,
            known_holders: HashMap::new(),
            network_gc_interval_seconds: 3600,
            mcp: None,
            max_concurrent_uploads: 4,
            device_upload_cdn_url: None,
            upload_token_key: upload_token::UploadTokenKey::new(&"test-key".repeat(8))?,
        };
        configure(&mut config);
        Ok(Self {
            pg_pool: pool,
            config: Box::leak(Box::new(config)),
            public_events: Arc::new(Mutex::new(broadcast::channel(1).0)),
            authorization: Arc::new(AuthorizationConfig {
                roles: HashMap::new(),
            }),
            accounts: Arc::new(AccountsConfig::default()),
            jwks_client: DebugJwksClient::init("http://127.0.0.1")
                .map_err(|e| anyhow::anyhow!(e.to_string()))?,
            device_jwt_signer: signer,
            upload_permits: Arc::new(Semaphore::new(4)),
            home_permits: Arc::new(Semaphore::new(4)),
            home_queue_permits: Arc::new(Semaphore::new(16)),
            home_cache: Arc::new(smith::HomeCache::new()),
        })
    }
}

// Below the pool's max_connections, so /home posts alone cannot exhaust the pool.
const HOME_PERMITS: usize = 80;
// Bounds queued /home waiters during reconnect bursts before instant 503 shedding.
const HOME_MAX_WAITERS: usize = 320;

/// False when an idle pooled connection still has a transaction open; the pool
/// then closes it. sqlx sends `BEGIN` before it counts the transaction, so a
/// `begin()` future dropped mid-flight leaves one behind. Every "autocommit"
/// statement that later draws that connection then joins it and keeps its row
/// locks (the 2026-12-09 /home 503s).
///
/// Must use the simple query protocol: only there does `now()` equal
/// `statement_timestamp()` outside a transaction.
fn has_no_open_transaction(
    conn: &mut PgConnection,
    _meta: PoolConnectionMetadata,
) -> BoxFuture<'_, Result<bool, sqlx::Error>> {
    Box::pin(async move {
        let row = conn
            .fetch_one(sqlx::raw_sql("SELECT now() = statement_timestamp()"))
            .await?;
        let clean: bool = row.try_get(0)?;
        if !clean {
            tracing::error!("Closing a pooled connection that was idle with an open transaction");
        }
        Ok(clean)
    })
}

fn main() {
    logging::init_logging();

    let roles_path =
        env::var("ROLES_PATH").unwrap_or_else(|_| "/workspace/api/roles.toml".to_string());

    let mut roles = File::open(&roles_path)
        .unwrap_or_else(|_| panic!("Failed to open roles file at {}", roles_path));

    let mut roles_toml = String::new();
    roles
        .read_to_string(&mut roles_toml)
        .expect("Failed to read roles file");

    let authorization =
        AuthorizationConfig::new(&roles_toml).expect("Failed to load authorization config");

    // Email→role assignments are delivered as the TOML *content* of ACCOUNTS_CONFIG
    // (Fargate has no file to point a path at). When unset or blank the whole
    // feature is off: no reconciliation runs and existing roles are left alone.
    let accounts = env::var("ACCOUNTS_CONFIG")
        .ok()
        .filter(|content| !content.trim().is_empty())
        .map(|content| AccountsConfig::new(&content).expect("Failed to parse ACCOUNTS_CONFIG"));

    let config: &'static Config = Box::leak(Box::new(
        Config::new().expect("error: failed to construct config"),
    ));

    let _sentry_guard = Sentry::init(config);

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("error: failed to initialize tokio runtime")
        .block_on(async { start_main_server(config, authorization, accounts).await });
}

struct SecurityAddon;

impl Modify for SecurityAddon {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        if let Some(components) = openapi.components.as_mut() {
            components.add_security_scheme(
                "auth_token",
                SecurityScheme::Http({
                    let mut http = Http::new(HttpAuthScheme::Bearer);
                    http.description = Some("Auth Token for authentication".to_string());
                    http
                }),
            );
            components.add_security_scheme(
                "device_token",
                SecurityScheme::Http({
                    let mut http = Http::new(HttpAuthScheme::Bearer);
                    http.description = Some("Device token for authentication".to_string());
                    http
                }),
            )
        }
    }
}

#[derive(OpenApi)]
#[openapi(
    modifiers(&SecurityAddon),
    info(
        title = "API",
        contact(name = "Smith Security Team", email = "security@teton.ai")
    )
)]
struct ApiDoc;

#[derive(OpenApi)]
#[openapi(
    modifiers(&SecurityAddon),
    info(
        title = "Smith API",
        contact(name = "Smith Security Team", email = "security@teton.ai")
    )
)]
struct SmithApiDoc;

async fn start_main_server(
    config: &'static Config,
    authorization: AuthorizationConfig,
    accounts: Option<AccountsConfig>,
) {
    info!("Starting Smith API v{}", env!("CARGO_PKG_VERSION"));

    // Its own connection, so migrations are not cut by the pool's statement_timeout.
    let mut migration_conn = PgConnection::connect(&config.database_url)
        .await
        .expect("can't connect to database.");
    sqlx::migrate!()
        .run(&mut migration_conn)
        .await
        .expect("sqlx migration failed");
    if let Err(err) = migration_conn.close().await {
        tracing::error!("Failed to close the migration connection: {err:?}");
    }

    // set up connection pool
    // A short acquire timeout fails a request fast when the pool is exhausted,
    // well before smithd's 10 s client timeout on /home.
    let pool = PgPoolOptions::new()
        .max_connections(100)
        .min_connections(10)
        .acquire_timeout(Duration::from_secs(3))
        .after_connect(|conn, _meta| {
            Box::pin(async move {
                // Bound each statement and lock wait on pooled connections.
                conn.execute("SET statement_timeout = '60s'; SET lock_timeout = '10s'")
                    .await?;
                Ok(())
            })
        })
        // The check below is also the liveness test, so skip sqlx's own ping.
        .test_before_acquire(false)
        .before_acquire(has_no_open_transaction)
        .connect(&config.database_url)
        .await
        .expect("can't connect to database.");

    // When ACCOUNTS_CONFIG is provided, make the database match it before serving
    // any request; otherwise the feature is off and roles are left untouched. An
    // entry referencing an undefined role is logged and skipped (it would grant
    // no permissions) rather than aborting startup over a typo.
    let accounts = match accounts {
        Some(accounts) => {
            for (email, role) in accounts.unknown_roles(&authorization) {
                tracing::error!(
                    "accounts config assigns unknown role '{}' to {}; ignoring",
                    role,
                    email
                );
            }
            CurrentUser::reconcile_roles(&pool, &authorization, &accounts)
                .await
                .expect("failed to reconcile roles from ACCOUNTS_CONFIG");
            accounts
        }
        None => {
            info!("ACCOUNTS_CONFIG not set; skipping role reconciliation");
            AccountsConfig::default()
        }
    };

    let (tx_message, _rx_message) = broadcast::channel::<PublicEvent>(1);
    let tx_message = Arc::new(Mutex::new(tx_message));

    // Create JwksClient once at startup
    let jwks_client =
        DebugJwksClient::init(&config.auth0_issuer).expect("Failed to initialize JWKS client");

    let device_jwt_signer = DeviceJwtSigner::new(
        &config.device_jwt_private_key_pem,
        config.device_jwt_issuer.clone(),
        config.device_jwt_ttl_seconds,
    )
    .expect("Failed to initialize device JWT signer");

    let state = State {
        pg_pool: pool,
        config,
        public_events: tx_message,
        authorization: Arc::new(authorization),
        accounts: Arc::new(accounts),
        jwks_client,
        device_jwt_signer,
        upload_permits: Arc::new(Semaphore::new(config.max_concurrent_uploads)),
        home_permits: Arc::new(Semaphore::new(HOME_PERMITS)),
        home_queue_permits: Arc::new(Semaphore::new(HOME_MAX_WAITERS)),
        home_cache: Arc::new(smith::HomeCache::new()),
    };

    // An unreachable device cannot report its own absence, so downtime has to be
    // inferred by polling for silence. Runs on its own task, off the request path.
    device::spawn_downtime_sweeper(state.pg_pool.clone());
    deployment::spawn_completion_sweeper(state.pg_pool.clone());

    // Staged device files are removed within the hour; S3 lifecycle rules only
    // go down to a day, so the real cleanup has to run here.
    files::spawn_sweeper(state.pg_pool.clone(), &config.assets_bucket_name);
    os::spawn_sweeper(state.pg_pool.clone(), &config.packages_bucket_name);

    // Every pre-existing network has zero ledger references until App API
    // seeds it, so this only runs once seeding is confirmed (network::gc).
    network::gc::spawn_sweeper(state.pg_pool.clone(), config.network_gc_interval_seconds);

    let recorder_handle = metric::setup_metrics_recorder();
    metric::spawn_upload_permits_reporter(
        state.upload_permits.clone(),
        config.max_concurrent_uploads,
    );

    let mut api_doc = ApiDoc::openapi();

    let (device_router, device_api) = OpenApiRouter::with_openapi(ApiDoc::openapi())
        .routes(routes!(device::route::get_device))
        .split_for_parts();
    api_doc.merge(device_api);

    let (public_router, public_api) = OpenApiRouter::with_openapi(ApiDoc::openapi())
        .routes(routes!(command::route::available_commands))
        .split_for_parts();

    api_doc.merge(public_api);

    #[allow(deprecated)]
    let (protected_router, protected_api) = OpenApiRouter::with_openapi(ApiDoc::openapi())
        .routes(routes!(dashboard::route::get_dashboard))
        .routes(routes!(dashboard::route::get_registration_counts))
        .routes(routes!(dashboard::route::get_registration_access))
        .routes(routes!(dashboard::route::get_unhealthy_services))
        .routes(routes!(auth::route::verify_token))
        .routes(routes!(
            network::route::get_networks,
            network::route::create_network
        ))
        .routes(routes!(network::route::get_network_by_id))
        .routes(routes!(
            network::ledger::acquire_reference,
            network::ledger::release_reference
        ))
        .routes(routes!(network::ledger::reconcile_references))
        .routes(routes!(network::route::start_extended_network_test))
        .routes(routes!(network::route::get_extended_test_status))
        .routes(routes!(network::route::list_extended_test_sessions))
        .routes(routes!(network::route::find_sessions_by_devices))
        .routes(routes!(network::route::cancel_extended_test))
        .routes(routes!(device::route::get_devices))
        .routes(routes!(
            device::route::get_device_info,
            device::route::delete_device,
            device::route::update_device
        ))
        .routes(routes!(
            device::route::get_labels,
            device::route::delete_label
        ))
        .routes(routes!(device::route::update_device_labels))
        .routes(routes!(device::route::get_health_for_device))
        .routes(routes!(device::route::get_uptime_for_device))
        .routes(routes!(telemetry::route::get_telemetry_for_device))
        .routes(routes!(telemetry::route::get_telemetry_for_devices))
        .routes(routes!(
            package::route::get_packages,
            package::route::release_package
        ))
        .routes(routes!(package::route::get_package_latest))
        .routes(routes!(modem::route::get_modem_list))
        .routes(routes!(modem::route::get_modem_by_id))
        .routes(routes!(
            distribution::route::get_distributions,
            distribution::route::create_distribution
        ))
        .routes(routes!(
            distribution::route::get_distribution_by_id,
            distribution::route::delete_distribution_by_id
        ))
        .routes(routes!(distribution::route::update_distribution_archived))
        .routes(routes!(
            distribution::route::get_distribution_releases,
            distribution::route::create_distribution_release,
        ))
        .routes(routes!(
            distribution::route::get_distribution_latest_release
        ))
        .routes(routes!(distribution::route::get_distribution_lts_release))
        .routes(routes!(ip_address::route::get_ip_addresses,))
        .routes(routes!(lan::route::get_lans_for_device))
        .routes(routes!(lan::route::get_lans))
        .routes(routes!(lan::route::get_lan))
        .routes(routes!(
            ip_address::route::get_ip_address_info,
            ip_address::route::update_ip_address
        ))
        .routes(routes!(ip_address::route::update_download_limit))
        .routes(routes!(release::route::get_releases))
        .routes(routes!(
            release::route::get_release,
            release::route::update_release
        ))
        .routes(routes!(
            release::route::get_distribution_release_packages,
            release::route::add_package_to_release
        ))
        .routes(routes!(
            release::route::update_package_for_release,
            release::route::delete_package_for_release
        ))
        .routes(routes!(
            release::route::get_release_services,
            release::route::create_release_service
        ))
        .routes(routes!(release::route::delete_release_service))
        .routes(routes!(release::route::promote_release))
        .routes(routes!(
            os::route::get_os,
            os::route::create_os_upload,
            os::route::delete_os
        ))
        .routes(routes!(os::route::report_os_part))
        .routes(routes!(os::route::complete_os_upload))
        .routes(routes!(os::route::download_os))
        .routes(routes!(
            device::route::get_network_for_device,
            device::route::update_device_network
        ))
        .routes(routes!(device::route::update_devices_network))
        .routes(routes!(
            device::route::issue_commands_to_device,
            device::route::get_all_commands_for_device
        ))
        .routes(routes!(device::route::get_command_for_device))
        .routes(routes!(device::route::get_services_for_device))
        .routes(routes!(device::route::get_audit_for_device))
        .routes(routes!(
            device::settings::get_settings_for_device,
            device::settings::update_settings_for_device
        ))
        .routes(routes!(device::settings::update_settings_for_devices))
        .routes(routes!(device::settings::apply_settings_for_device))
        .routes(routes!(device::settings::apply_settings_for_devices))
        .routes(routes!(device::route::get_configured_networks_for_device))
        .routes(routes!(device::route::get_wifi_scan_for_device))
        .routes(routes!(
            device::route::get_device_intent,
            device::route::create_device_intent,
        ))
        .routes(routes!(
            device::route::update_device_intent,
            device::route::delete_device_intent,
        ))
        .routes(routes!(device::route::apply_device_intent))
        .routes(routes!(rollout::route::api_rollout,))
        .routes(routes!(rollout::route::get_distribution_rollouts))
        .routes(routes!(deployment::route::api_get_deployment_devices))
        .routes(routes!(
            deployment::route::api_release_deployment,
            deployment::route::api_get_release_deployment,
        ))
        .routes(routes!(deployment::route::api_confirm_full_rollout))
        .routes(routes!(deployment::route::api_rollback_release))
        .routes(routes!(deployment::route::api_get_stagger_policy))
        .routes(routes!(deployment::route::api_finish_now))
        .routes(routes!(deployment::route::api_get_rollout_progress))
        .routes(routes!(deployment::route::api_get_deployment_waves))
        .routes(routes!(deployment::route::api_get_distribution_deployments))
        .routes(routes!(
            deployment::route::api_get_deployment_service_health
        ))
        .nest_service(
            "/packages/:package_id",
            get(handlers::packages::get_package_by_id)
                .delete(handlers::packages::delete_package_by_id),
        )
        .routes(routes!(package::route::download_package))
        .routes(routes!(package::route::get_signed_package_link))
        .routes(routes!(
            device::route::get_variables_for_device,
            device::route::add_variable_to_device
        ))
        .routes(routes!(
            device::route::delete_variable_from_device,
            device::route::update_variable_for_device
        ))
        .routes(routes!(device::route::update_note_for_device))
        .routes(routes!(
            device::route::get_device_release,
            device::route::update_device_target_release
        ))
        .routes(routes!(device::route::get_ledger_for_device))
        .routes(routes!(
            device::route::approve_device,
            device::route::revoke_device_approval
        ))
        .routes(routes!(device::route::revoke_device))
        .routes(routes!(device::route::update_devices_target_release))
        .routes(routes!(device::route::update_devices_follow_latest))
        .routes(routes!(device::route::get_variables))
        .routes(routes!(
            command::route::get_bundle_commands,
            command::route::issue_commands_to_devices
        ))
        .routes(routes!(command::route::get_bundle))
        .routes(routes!(
            command::route::get_recipes,
            command::route::create_recipe,
            command::route::update_recipe,
            command::route::delete_recipe
        ))
        .routes(routes!(command::route::trigger_recipe))
        .routes(routes!(event::route::sse_handler))
        .routes(routes!(user::route::get_users))
        .routes(routes!(user::route::get_roles))
        .route_layer(middleware::from_fn(middlewares::authentication::check))
        // TODO: Check why we have this, not good for all routes
        .layer(DefaultBodyLimit::max(891289600))
        .split_for_parts();
    api_doc.merge(protected_api);

    let (smith_router, smith_api) = OpenApiRouter::with_openapi(SmithApiDoc::openapi())
        .routes(routes!(smith::route::register_device))
        .routes(routes!(smith::route::home))
        .routes(routes!(smith::route::restart_poll))
        .routes(routes!(telemetry::route::modem))
        .routes(routes!(telemetry::route::victoria))
        .routes(routes!(smith::route::upload_file))
        .routes(routes!(smith::uploads::open).layer(DefaultBodyLimit::max(16 * 1024)))
        .routes(routes!(smith::uploads::put_part))
        .routes(routes!(smith::uploads::complete))
        .routes(routes!(smith::uploads::status))
        .routes(routes!(smith::route::download_file))
        .routes(routes!(smith::route::fetch_package))
        .routes(routes!(smith::route::list_release_packages))
        .routes(routes!(smith::route::test_file))
        .routes(routes!(smith::route::test_upload))
        .routes(routes!(files::route::upload_file))
        .routes(routes!(auth::route::session))
        .split_for_parts();

    let smith_router = smith_router
        .layer(
            ServiceBuilder::new()
                .layer(HandleErrorLayer::new(|_| async move {
                    (StatusCode::INTERNAL_SERVER_ERROR, "Unhandled server error")
                }))
                .layer(RequestDecompressionLayer::new()),
        )
        .layer(DefaultBodyLimit::max(512000000))
        .layer(middleware::from_fn(middlewares::server_timing::record));

    let (ws_router, _ws_api) = OpenApiRouter::with_openapi(ApiDoc::openapi())
        .routes(routes!(logstream::dashboard_logs_ws))
        .routes(routes!(logstream::device_logs_ws))
        .routes(routes!(files::route::dashboard_files_ws))
        .routes(routes!(files::route::device_files_ws))
        .split_for_parts();

    let app = Router::new()
        .route("/", get(|| async { Redirect::temporary("/docs") }))
        .merge(public_router)
        .merge(device_router)
        .merge(protected_router)
        .merge(smith_router)
        .merge(ws_router)
        .merge(mcp::router(state.clone()))
        .route("/metrics", get(move || ready(recorder_handle.render())))
        .route("/health", get(health::check))
        .route("/.well-known/jwks.json", get(auth::route::jwks_well_known))
        .merge(SwaggerUi::new("/docs").url("/openapi.json", api_doc))
        .merge(SwaggerUi::new("/smith/docs").url("/smith/openapi.json", smith_api))
        .layer(CorsLayer::permissive())
        .route_layer(middleware::from_fn(metric::track_metrics))
        .layer(middleware::from_fn(Sentry::capture_errors_middleware))
        .layer(
            ServiceBuilder::new()
                .layer(NewSentryLayer::<Request<Body>>::new_from_top())
                .layer(SentryHttpLayer::new().enable_transaction()),
        )
        .layer(
            TraceLayer::new_for_http().make_span_with(|request: &Request<Body>| {
                let path = if let Some(path) = request.extensions().get::<MatchedPath>() {
                    path.as_str()
                } else {
                    request.uri().path()
                };
                tracing::info_span!(
                    "http-request",
                    "http.request.method" = %request.method(),
                    "http.route" = path
                )
            }),
        )
        .layer(SetSensitiveRequestHeadersLayer::new([
            axum::http::HeaderName::from_static("x-upload-token"),
        ]))
        .layer(Extension(state));

    let listener = TcpListener::bind("0.0.0.0:8080")
        .await
        .expect("error: failed to bind to port");
    info!(
        "Smith API running on http://{} (Press Ctrl+C to quit)",
        listener.local_addr().unwrap().to_string()
    );
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await
    .expect("error: failed to initialize axum server");
}

#[cfg(test)]
mod migration_tests {
    use std::collections::HashMap;

    #[test]
    fn migration_versions_are_unique() {
        let migrator = sqlx::migrate!();
        let mut seen: HashMap<(i64, bool), &str> = HashMap::new();
        for migration in migrator.iter() {
            let key = (
                migration.version,
                migration.migration_type.is_down_migration(),
            );
            let previous = seen.insert(key, migration.description.as_ref());
            assert!(
                previous.is_none(),
                "duplicate SQLx migration version {}: {:?} and {:?}",
                migration.version,
                previous,
                migration.description.as_ref(),
            );
        }
    }
}

#[cfg(test)]
mod pool_tests {
    use super::has_no_open_transaction;
    use futures::FutureExt;
    use sqlx::Connection;
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

    // The 2026-12-09 outage: a `begin()` dropped before Postgres answers leaves
    // `BEGIN` open on a connection that goes back to the pool as idle.
    #[sqlx::test(migrations = false)]
    #[ignore = "needs the compose Postgres; run with --test-threads=1"]
    async fn pool_closes_a_connection_left_in_a_transaction(
        pool_options: PgPoolOptions,
        connect_options: PgConnectOptions,
    ) -> anyhow::Result<()> {
        let pool = pool_options
            .max_connections(1)
            .test_before_acquire(false)
            .before_acquire(has_no_open_transaction)
            .connect_with(connect_options)
            .await?;

        let mut conn = pool.acquire().await?;
        let leaked: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *conn)
            .await?;
        // One poll sends `BEGIN`, then the future is dropped before the answer.
        assert!(
            conn.begin().now_or_never().is_none(),
            "begin() finished before it was dropped"
        );
        drop(conn);

        let mut conn = pool.acquire().await?;
        let next: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *conn)
            .await?;
        assert_ne!(next, leaked, "the pool handed out the leaked connection");
        Ok(())
    }
}
