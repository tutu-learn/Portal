//! Anri runtime library.
//!
//! The `anri-runtime` binary is a thin shell over [`run`]: it registers the
//! in-tree Rust apps generated from `rust_apps/apps.json`. External app repos
//! depend on this crate (usually via the `anri` facade) and call [`run`] or
//! [`run_with_config`] with their own app list to produce their own server
//! binary.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tracing::{error, info, warn};

use rust_apps_core::RustApp;

pub mod executor;
pub mod hooks;
pub mod logging;
pub mod pool_watchdog;
pub mod rust_apps;
pub mod scheduler_backend;
pub mod startup;

/// Start the runtime with the given Rust apps, reading the config path from
/// `ANRI_RUNTIME_CONFIG` (default `runtime.toml`) and initializing tracing.
pub async fn run(apps: Vec<Box<dyn RustApp>>) -> error::Result<()> {
    logging::init_tracing();
    info!("anri runtime starting");

    let config_path =
        std::env::var("ANRI_RUNTIME_CONFIG").unwrap_or_else(|_| "runtime.toml".into());
    let config = config::RuntimeConfig::from_file(&config_path)?;
    run_with_config(config, apps).await
}

/// Start the runtime with an explicit config and app list. Tracing is not
/// initialized here; call [`logging::init_tracing`] first if you want it.
pub async fn run_with_config(
    config: config::RuntimeConfig,
    apps: Vec<Box<dyn RustApp>>,
) -> error::Result<()> {
    let mut site_manager = config::SiteManager::load(&config.runtime.sites_path).await?;

    // Ensure a default site exists so the Python shim and desk frontend can find
    // a real site database (e.g. sites/localhost/site.db).
    if site_manager.sites().is_empty() {
        info!("no sites found, creating default localhost site");
        site_manager.create_site("localhost")?;
    }

    let site_manager = Arc::new(site_manager);

    // Load Rust app registry before DB setup so we can sync DocType fixtures.
    let rust_app_registry = rust_apps::registry_from(apps);
    info!("loaded {} rust app(s)", rust_app_registry.apps().len());

    // Register app-declared DB domains before connecting pools so their files
    // are opened (and migrated) with the rest of the site's domains.
    if let Err(e) = rust_app_registry.register_db_domains() {
        error!("failed to register app db domains: {}", e);
    }

    // Connect DB pools for all sites. Each site gets a DomainPools bundle:
    // core (site.db) plus optional sharded domains (k8s.db, telemetry.db,
    // state.db) when KIFF_SQLITE_SHARDED=1.
    let pools = Arc::new(dashmap::DashMap::new());
    for (name, site) in site_manager.sites() {
        let domain_pools = orm::DomainPools::connect(&site.path).await;
        match domain_pools {
            Ok(p) => {
                let p = Arc::new(p);
                info!("connected domain pools for site {}", name);
                let core = p.core();

                // Run migrations for each site (core tables only for now;
                // domain-aware migrations come in Phase 3).
                if let Err(e) = orm::migrations::Migrator::run(&p).await {
                    error!("migrations failed for site {}: {}", name, e);
                } else {
                    info!("migrations complete for site {}", name);
                }
                // Move any legacy plaintext Password values into __auth,
                // leaving only dummy placeholders in the data tables.
                if let Err(e) = orm::password::migrate_plaintext_password_values(
                    &core,
                    &site.config.encryption_key,
                )
                .await
                {
                    error!(
                        "plaintext password migration failed for site {}: {}",
                        name, e
                    );
                }
                // Sync Frappe doctypes: metadata tables, dynamic data tables, seed data
                let fixtures = rust_app_registry.all_doctypes();
                let workspace_fixtures: Vec<(String, String, String)> = rust_app_registry
                    .all_workspaces()
                    .into_iter()
                    .map(|w| (w.name.to_string(), w.json.to_string(), w.app.to_string()))
                    .collect();
                let module_fixtures = rust_app_registry.all_modules();
                let client_script_fixtures: Vec<(String, String)> = rust_app_registry
                    .all_client_scripts()
                    .into_iter()
                    .map(|c| (c.name.to_string(), c.json.to_string()))
                    .collect();
                let page_fixtures: Vec<(String, String)> = rust_app_registry
                    .all_pages()
                    .into_iter()
                    .map(|p| (p.name.to_string(), p.json.to_string()))
                    .collect();
                if let Err(e) = orm::doctype_sync::sync_all(
                    &core,
                    fixtures,
                    workspace_fixtures,
                    module_fixtures,
                    client_script_fixtures,
                    page_fixtures,
                )
                .await
                {
                    error!("doctype sync failed for site {}: {}", name, e);
                }
                // Always ensure the core users and default roles exist, even if
                // the broader doctype sync failed or roles were deleted.
                if let Err(e) = orm::doctype_sync::ensure_core_users_and_roles(&core).await {
                    error!(
                        "failed to ensure core users and roles for site {}: {}",
                        name, e
                    );
                }
                // Seed framework-wide Property Setters (e.g. make User.home_page
                // visible and default it to the configured custom home path) for
                // every site, independent of any Rust app.
                let home_page_default = config.auth.custom_home_path.as_deref();
                if let Err(e) =
                    rust_apps_core::seed_framework_property_setters(&core, home_page_default).await
                {
                    error!(
                        "failed to seed framework property setters for site {}: {}",
                        name, e
                    );
                }
                if let Err(e) =
                    rust_apps_core::seed_framework_user_home_page_defaults(&core, home_page_default)
                        .await
                {
                    error!(
                        "failed to seed framework user home_page defaults for site {}: {}",
                        name, e
                    );
                }
                if let Err(e) = rust_apps_core::seed_framework_user_permissions(&core).await {
                    error!(
                        "failed to seed framework user permissions for site {}: {}",
                        name, e
                    );
                }
                // E2E runs restart the server with a fresh database. Make sure
                // all doctype-sync writes are checkpointed into the main DB file
                // before the pool watchdog can quarantine the WAL during a heal;
                // otherwise tables that only exist in the WAL can disappear.
                if let Err(e) = core
                    .execute_sql("PRAGMA wal_checkpoint(RESTART)", vec![])
                    .await
                {
                    warn!("WAL checkpoint failed for site {}: {}", name, e);
                }
                pools.insert(name.clone(), p);
            }
            Err(e) => {
                error!("failed to connect domain pools for site {}: {}", name, e);
            }
        }
    }

    // Setup Python path — pass the default site's DB URL so anri_core .so can init
    let default_db_url = site_manager
        .sites()
        .iter()
        .next()
        .map(|(_, site)| site.db_url())
        .unwrap_or_default();
    startup::setup_python_path_with_db(
        &config.runtime.shim_path,
        &config.runtime.frappe_path,
        &config.runtime.erpnext_path,
        Some(&default_db_url),
    )?;

    // Load Python hooks
    let mut hook_registry = hooks::HookRegistry::new();
    if let Err(e) = hook_registry.load_from_path(&config.runtime.erpnext_path) {
        warn!("failed to load hooks: {}", e);
    }
    if let Err(e) = hook_registry.load_from_path(&config.runtime.frappe_path) {
        warn!("failed to load frappe hooks: {}", e);
    }
    let hook_registry = Arc::new(hook_registry);

    // Initialize python-bridge with the default site's core pool and pubsub
    let pubsub = Arc::new(queue::PubSub::new());
    // Bind before the `if let`: temporaries in an `if let` scrutinee live
    // for the whole block, and `DashMap::iter()` holds a shard read guard
    // internally — see the note at the `pool_site` binding below.
    let default_pool = pools.iter().next().map(|e| e.value().core().clone());
    if let Some(pool) = default_pool {
        let py_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("failed to build py runtime");
        anri_core::init(py_rt, pool);
        anri_core::init_pubsub(pubsub.clone());
        if let Err(e) = anri_core::init_whitelist() {
            warn!("failed to load Python method whitelist: {}", e);
        }
    }

    let app_state = http::AppState {
        config: Arc::new(config.clone()),
        site_manager: site_manager.clone(),
        pools: pools.clone(),
        sessions: Arc::new(session::SessionStore::new()),
        permissions: Arc::new(permissions::PermissionEngine::new()),
        metadata: Arc::new(metadata::Meta::new()),
        pubsub,
        translator: Arc::new(sql_translator::SqlTranslator::default()),
        rust_apps: rust_app_registry.clone(),
        logger: Arc::new(std::sync::OnceLock::new()),
        boot_cache: Arc::new(rust_apps_core::BootCache::new()),
        asset_cache: Arc::new(rust_apps_core::AssetCache::default()),
        // No app-specific private-file rules in the bare runtime: private
        // downloads are refused until an app registers a gate.
        private_file_gate: None,
        login_limiter: Arc::new(rust_apps_core::LoginRateLimiter::from_env()),
    };

    // Initialize the shared log engine and start the sink consumer. This used
    // to live in the kiff_logger app; it is now handled by the runtime so
    // that kiff_logger can remain empty while the core crate provides the
    // reusable logging primitives.
    init_log_engine(&config, &app_state).await;

    // Attach runtime state to the registry so document lifecycle hooks can use
    // DB pools and other shared services, then register the hook runner.
    let mut rust_app_registry_for_hooks = rust_app_registry.clone();
    rust_app_registry_for_hooks.set_state(app_state.clone());
    orm::set_hook_runner(Some(Arc::new(rust_app_registry_for_hooks)));

    // Register framework-level sync capture if enabled.
    if config.sync.enabled {
        if let Some(entry) = pools.iter().next() {
            let site_name = entry.key().clone();
            let pool = entry.value().core().clone();
            let node_id = config.sync.effective_node_id();
            kiff_sync::outbox::register(&site_name, &node_id, &pool).await;
            info!(
                "sync outbox capture enabled for site {} as node {}",
                site_name, node_id
            );
        } else {
            warn!("sync enabled but no database pools available");
        }
    }

    // Run Rust app startup hooks.
    for app in rust_app_registry.apps() {
        let ctx = rust_apps_core::AppContext::new(app.name(), app_state.clone());
        if let Err(e) = app.on_startup(&ctx).await {
            warn!("startup hook for app {} failed: {}", app.name(), e);
        }
    }

    // Build HTTP server, allowing Rust apps to mount routes before state is applied.
    let app_state_for_routes = app_state.clone();
    let mut router: axum::Router<rust_apps_core::AppState> = http::router::create_router();
    for app in rust_app_registry.apps() {
        let ctx = rust_apps_core::AppContext::new(app.name(), app_state_for_routes.clone());
        router = app.routes(&ctx, router);
    }
    // App routes were mounted after create_router applied its own pass, so
    // repeat the security-headers layer here to cover them as well.
    if http::middleware::security_headers::enabled() {
        router = router.layer(axum::middleware::from_fn(
            http::middleware::security_headers::security_headers,
        ));
    }
    let mut router = router
        .layer(axum::middleware::from_fn_with_state(
            app_state_for_routes.clone(),
            http::middleware::auth::token_auth_middleware,
        ))
        .layer(http::middleware::security_headers::cors_layer());

    // Optional per-process request concurrency limit. E2E runs set this to 1
    // to work around a SIGBUS under concurrent SQLite/TigerBeetle access on macOS.
    if let Ok(limit_str) = std::env::var("ANRI_HTTP_CONCURRENCY") {
        if let Ok(limit) = limit_str.parse::<usize>() {
            router = router.layer(tower::limit::ConcurrencyLimitLayer::new(limit));
        }
    }

    let router = router.with_state(app_state_for_routes);
    let http_future = http::run_server_with_router(router, &config.server.host, config.server.port);

    // Start background workers and scheduler if we have pools
    //
    // The binding MUST stay out of the `if let` scrutinee: on edition 2021,
    // temporaries in an `if let` scrutinee live until the end of the whole
    // `if let` expression. `DashMap::iter()` keeps a read guard on the shard
    // internally, so `if let Some(pool_site) = pools.iter().next()...` parks
    // that guard for as long as the body runs — here the `tokio::select!`
    // below, i.e. until shutdown — and every `pools.remove`/`insert` in the
    // pool watchdog's heal then blocks forever (observed as a heal deadlock
    // that wedged the whole server).
    let _pool_site = pools.iter().next().map(|e| e.key().clone());
    if let Some(_pool_site) = _pool_site {
        // Watchdog: heals wedged SQLite pools in place (e.g. after external
        // writes to the live site.db), so the portal/API recover without a
        // restart. Runs for every site, not just the worker site.
        pool_watchdog::spawn(pools.clone(), site_manager.clone());

        // Indexes on large tables are postponed during the startup sync (they
        // hold the write lock while building); build them now that the server
        // is taking requests. Bundles are cloned out first so no map guard is
        // held across an await.
        {
            let bundles: Vec<_> = pools.iter().map(|e| e.value().clone()).collect();
            tokio::spawn(async move {
                for b in bundles {
                    orm::doctype_sync::run_deferred_indexes(&b).await;
                }
            });
        }

        let worker_short = queue::Worker::new("short");
        let worker_default = queue::Worker::new("default");
        let worker_long = queue::Worker::new("long");
        let scheduler = queue::Scheduler::new();
        let scheduler_backend = scheduler_backend::RuntimeSchedulerBackend::new(
            app_state.clone(),
            (*hook_registry).clone(),
        );
        let job_executor = executor::RuntimeExecutor::new(app_state.clone());

        // Workers re-read the domain pool bundle from the map on every loop
        // so they follow the watchdog's pool swaps instead of holding a wedged
        // pool forever. `None` while a wedged pool is closed and not yet
        // replaced. No fallback to a startup pool: any long-lived clone of a
        // wedged pool keeps its fds open, which on macOS poisons every new
        // connection from this process and would make the watchdog's heal fail.
        let pool_source = {
            let pools = pools.clone();
            move |site: &str| {
                if site.is_empty() {
                    // Default/fallback site used when the job has no site.
                    pools.iter().next().map(|e| e.value().core().clone())
                } else {
                    pools.get(site).map(|e| e.value().core().clone())
                }
            }
        };

        let pool2 = pool_source.clone();
        let pool3 = pool_source.clone();
        let pool4 = pool_source.clone();

        tokio::select! {
            r = http_future => r?,
            _ = worker_short.run_with_pool_source(pool2, &job_executor) => {},
            _ = worker_default.run_with_pool_source(pool3, &job_executor) => {},
            _ = worker_long.run_with_pool_source(pool4, &job_executor) => {},
            _ = scheduler.run(&scheduler_backend, pool_source.clone()) => {},
        }
    } else {
        http_future.await?;
    }

    Ok(())
}

async fn init_log_engine(_config: &config::RuntimeConfig, app_state: &rust_apps_core::AppState) {
    // Store the log engine data inside the default site's directory, next to
    // the SQLite database file.
    let data_dir = app_state
        .site_manager
        .sites()
        .iter()
        .next()
        .map(|(_, site)| site.path.join("logengine-data"))
        .unwrap_or_else(|| PathBuf::from("./logengine-data"));

    let commit_interval_secs = std::env::var("ANRI_LOG_COMMIT_INTERVAL_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(120u64);
    let commit_interval = Duration::from_secs(commit_interval_secs);

    // Retention backstop: delete logs older than this, checked once per day.
    // A Rust app's scheduled rollup job is the primary path; this loop only
    // guards the case where that job is disabled, keeping the mmap'd Tantivy
    // index from growing unbounded and eventually exhausting RAM on small servers.
    let retention_days = std::env::var("ANRI_LOG_RETENTION_DAYS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(3u64);
    let retention_interval = Duration::from_secs(
        std::env::var("ANRI_LOG_RETENTION_INTERVAL_SECS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(24 * 60 * 60u64),
    );
    let retention_max_age = Duration::from_secs(retention_days * 24 * 60 * 60);

    match log_engine::LogService::open_or_create(&data_dir) {
        Ok((service, mut alerts)) => {
            service.spawn_commit_loop(commit_interval);
            service.spawn_retention_loop(retention_interval, retention_max_age);

            // Start the central log sink consumer. Tracing events and document
            // hooks send records to this sink; we forward them into the async
            // log engine here.
            let log_rx = rust_apps_core::logging::init_log_sink();
            rust_apps_core::logging::spawn_log_sink_consumer(service.clone(), log_rx);

            // Forward trigger alerts to tracing for now.
            tokio::spawn(async move {
                while let Some(alert) = alerts.recv().await {
                    tracing::warn!(
                        target: "kiff_logger.alert",
                        trigger = %alert.trigger,
                        service = %alert.record.service,
                        message = %alert.record.message,
                        "trigger fired"
                    );
                }
            });

            // Make the log engine reachable from the Python shim so that
            // virtual DocTypes like Kiff Log Entry can bypass SQL and query
            // logs directly from the Tantivy index.
            anri_core::init_log_service(service.clone());

            if let Err(_) = app_state.logger.set(service) {
                warn!("log engine already initialized by another task");
            } else {
                info!("log engine ready at {}", data_dir.display());
            }
        }
        Err(e) => {
            warn!("failed to open log engine: {}", e);
        }
    }
}
