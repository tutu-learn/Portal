//! DocType synchronization: Frappe metadata, data tables, seed data, and
//! runtime-injected dynamic fields.

use crate::pool::DatabasePool;
use error::Result;
use tracing::info;

mod data_tables;
mod dynamic_fields;
mod helpers;
pub mod indexes;
mod metadata;
mod permissions;
mod seed_data;

pub use data_tables::add_column_if_missing;
pub use indexes::{reconcile_doctype_indexes, run_deferred_indexes, IndexReport};
pub(crate) use data_tables::data_table_name;
pub use seed_data::{ensure_core_users_and_roles, hash_user_password, insert_workspace};

/// A DocType fixture contributed outside the standard `apps/frappe` tree.
#[derive(Debug, Clone)]
pub struct DoctypeFixture {
    pub module: String,
    pub name: String,
    pub json: String,
    pub app: String,
}

impl DoctypeFixture {
    pub fn new(
        module: impl Into<String>,
        name: impl Into<String>,
        json: impl Into<String>,
    ) -> Self {
        Self {
            module: module.into(),
            name: name.into(),
            json: json.into(),
            app: String::new(),
        }
    }

    pub fn with_app(mut self, app: impl Into<String>) -> Self {
        self.app = app.into();
        self
    }
}

/// A Module fixture contributed by a Rust app.
///
/// Guarantees that the module exists in `module_def` even if the app has no
/// DocType or workspace fixtures for it yet.
#[derive(Debug, Clone)]
pub struct ModuleFixture {
    pub name: String,
    pub app: String,
}

impl ModuleFixture {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            app: String::new(),
        }
    }

    pub fn with_app(mut self, app: impl Into<String>) -> Self {
        self.app = app.into();
        self
    }
}

/// Main entry point: sync metadata tables, create data tables, insert seed data.
pub async fn sync_all(
    pool: &DatabasePool,
    fixtures: Vec<DoctypeFixture>,
    workspace_fixtures: Vec<(String, String, String)>,
    module_fixtures: Vec<ModuleFixture>,
    client_script_fixtures: Vec<(String, String)>,
    page_fixtures: Vec<(String, String)>,
) -> Result<()> {
    sync_all_with_progress(
        pool,
        fixtures,
        workspace_fixtures,
        module_fixtures,
        client_script_fixtures,
        page_fixtures,
        None,
    )
    .await
}

/// Like [`sync_all`], but reports user-facing progress messages through
/// `progress` at each phase boundary (and a running counter during metadata
/// sync, which dominates first boot).
pub async fn sync_all_with_progress(
    pool: &DatabasePool,
    fixtures: Vec<DoctypeFixture>,
    workspace_fixtures: Vec<(String, String, String)>,
    module_fixtures: Vec<ModuleFixture>,
    client_script_fixtures: Vec<(String, String)>,
    page_fixtures: Vec<(String, String)>,
    progress: Option<&(dyn Fn(&str) + Sync)>,
) -> Result<()> {
    let report = |msg: &str| {
        if let Some(cb) = progress {
            cb(msg);
        }
    };

    // Honour `db_domain` on doctype JSON so data tables are created in (and
    // routed to) the right domain. Idempotent with the runtime's earlier pass.
    for f in &fixtures {
        crate::domain::register_from_doctype_json(&f.name, &f.json);
    }
    pool.domain_pools().ensure_all_domains().await?;
    // Any table already sitting in site.db that is now assigned to another
    // domain is moved (schema, rows, indexes) before data tables are synced.
    crate::shard_migration::move_misplaced_tables(&pool.domain_pools()).await?;

    info!("syncing frappe doctypes");
    report("Loading DocType definitions...");
    metadata::sync_metadata(pool, fixtures.clone(), progress).await?;
    // Ensure module definitions exist before dynamic field rules are evaluated,
    // because those rules check `module_def.app_name` to decide whether to
    // inject fields (e.g. the Logger tab on User for sebrus_logger).
    report("Loading modules...");
    seed_data::insert_module_defs(
        pool,
        fixtures.clone(),
        workspace_fixtures.clone(),
        module_fixtures.clone(),
    )
    .await?;
    report("Applying field rules...");
    dynamic_fields::ensure_dynamic_fields(pool).await?;
    report("Creating tables...");
    data_tables::sync_data_tables(pool).await?;
    dynamic_fields::migrate_legacy_log_viewer_service(pool).await?;
    report("Applying permissions...");
    permissions::ensure_docperm_defaults(pool).await?;
    report("Preparing accounts...");
    seed_data::insert_seed_data(pool, workspace_fixtures, page_fixtures).await?;
    report("Loading client scripts...");
    seed_data::insert_client_script_fixtures(pool, client_script_fixtures).await?;
    info!("doctype sync complete");
    Ok(())
}
