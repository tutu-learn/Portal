use error::{Result, RuntimeError};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};

/// Logical database domain. Each domain maps to a separate SQLite file when
/// sharding is enabled; otherwise all domains alias the core `site.db`.
///
/// The five built-in domains are fixed. External code (Rust apps, doctype
/// JSON) can add more through [`register_domain`], which yields a
/// [`DbDomain::Custom`] value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DbDomain {
    Core,
    K8s,
    Telemetry,
    State,
    History,
    /// An externally registered domain. The payload is the interned domain
    /// name (lowercase `[a-z0-9_]`); its file is `<name>.db`.
    Custom(&'static str),
}

/// Declaration of an externally defined domain.
///
/// ```ignore
/// orm::register_domain(
///     DomainSpec::new("billing")
///         .table_prefix("billing_")
///         .table("invoice_cache")
///         .max_connections(10),
/// )?;
/// ```
#[derive(Debug, Clone)]
pub struct DomainSpec {
    pub name: String,
    pub table_prefixes: Vec<String>,
    pub tables: Vec<String>,
    pub max_connections: Option<u32>,
    pub busy_timeout_secs: Option<u64>,
    pub acquire_timeout_secs: Option<u64>,
}

impl DomainSpec {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            table_prefixes: vec![],
            tables: vec![],
            max_connections: None,
            busy_timeout_secs: None,
            acquire_timeout_secs: None,
        }
    }

    /// Route every table whose (lowercase) name starts with `prefix`.
    pub fn table_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.table_prefixes.push(prefix.into().to_lowercase());
        self
    }

    /// Route one exact table name.
    pub fn table(mut self, table: impl Into<String>) -> Self {
        self.tables.push(table.into().to_lowercase());
        self
    }

    pub fn max_connections(mut self, n: u32) -> Self {
        self.max_connections = Some(n);
        self
    }

    pub fn timeouts(mut self, busy_secs: u64, acquire_secs: u64) -> Self {
        self.busy_timeout_secs = Some(busy_secs);
        self.acquire_timeout_secs = Some(acquire_secs);
        self
    }
}

struct CustomEntry {
    domain: DbDomain,
    file_name: &'static str,
    table_prefixes: Vec<String>,
    tables: Vec<String>,
    max_connections: Option<u32>,
    busy_timeout_secs: Option<u64>,
    acquire_timeout_secs: Option<u64>,
}

#[derive(Default)]
struct Registry {
    /// Custom domains in registration order.
    order: Vec<&'static str>,
    entries: HashMap<&'static str, CustomEntry>,
    /// Exact table name (lowercase) -> domain, e.g. from a doctype's
    /// `db_domain` property. Takes priority over prefix rules.
    table_overrides: HashMap<String, DbDomain>,
    /// Tables assigned to another domain whose physical move out of `site.db`
    /// has not completed. They keep routing to core so reads and writes hit
    /// the data where it really is (and the change-tracking triggers see it).
    pending_moves: std::collections::HashSet<String>,
}

/// Mark a table as assigned-but-not-yet-moved: it routes to core until
/// [`clear_move_pending`].
pub fn mark_move_pending(table: &str) {
    registry().write().unwrap().pending_moves.insert(table.to_lowercase());
}

/// The table's move finished; route to its assigned domain.
pub fn clear_move_pending(table: &str) {
    registry().write().unwrap().pending_moves.remove(&table.to_lowercase());
}

/// True while the table's move is outstanding.
pub fn is_move_pending(table: &str) -> bool {
    registry().read().unwrap().pending_moves.contains(&table.to_lowercase())
}

fn registry() -> &'static RwLock<Registry> {
    static REGISTRY: OnceLock<RwLock<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(|| RwLock::new(Registry::default()))
}

const BUILTIN_NAMES: &[&str] = &["core", "site", "k8s", "telemetry", "state", "history"];

fn valid_domain_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 48
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// Register (or extend) an external domain. Idempotent: registering the same
/// name again merges table rules and keeps the first tuning values.
///
/// Must run before `DomainPools::connect` for the domain's file to be
/// connected at startup; later registrations are picked up by
/// `DomainPools::ensure_domain`.
pub fn register_domain(spec: DomainSpec) -> Result<DbDomain> {
    let name = spec.name.trim().to_lowercase();
    if !valid_domain_name(&name) {
        return Err(RuntimeError::Config(format!(
            "invalid domain name '{}': use lowercase letters, digits and '_'",
            spec.name
        )));
    }
    if BUILTIN_NAMES.contains(&name.as_str()) {
        return Err(RuntimeError::Config(format!(
            "domain name '{}' is reserved for a built-in domain",
            name
        )));
    }

    let mut reg = registry().write().unwrap();
    if let Some(entry) = reg.entries.get_mut(name.as_str()) {
        for p in spec.table_prefixes {
            if !entry.table_prefixes.contains(&p) {
                entry.table_prefixes.push(p);
            }
        }
        for t in spec.tables {
            if !entry.tables.contains(&t) {
                entry.tables.push(t);
            }
        }
        return Ok(entry.domain);
    }

    // Names live for the whole process, so interning by leaking is bounded by
    // the number of registered domains.
    let leaked: &'static str = Box::leak(name.clone().into_boxed_str());
    let file_name: &'static str = Box::leak(format!("{}.db", name).into_boxed_str());
    let domain = DbDomain::Custom(leaked);
    reg.order.push(leaked);
    reg.entries.insert(
        leaked,
        CustomEntry {
            domain,
            file_name,
            table_prefixes: spec.table_prefixes,
            tables: spec.tables,
            max_connections: spec.max_connections,
            busy_timeout_secs: spec.busy_timeout_secs,
            acquire_timeout_secs: spec.acquire_timeout_secs,
        },
    );
    Ok(domain)
}

/// Pin one table to a domain, overriding prefix rules.
pub fn register_table_domain(table: &str, domain: DbDomain) {
    registry()
        .write()
        .unwrap()
        .table_overrides
        .insert(table.to_lowercase(), domain);
}

/// Resolve a domain by name: a built-in (`core`, `k8s`, ...) or a registered
/// custom domain.
pub fn domain_by_name(name: &str) -> Option<DbDomain> {
    let lower = name.trim().to_lowercase();
    match lower.as_str() {
        "core" | "site" => Some(DbDomain::Core),
        "k8s" => Some(DbDomain::K8s),
        "telemetry" => Some(DbDomain::Telemetry),
        "state" => Some(DbDomain::State),
        "history" => Some(DbDomain::History),
        other => registry()
            .read()
            .unwrap()
            .entries
            .get(other)
            .map(|e| e.domain),
    }
}

/// Read the optional `db_domain` property of each doctype JSON fixture and pin
/// that doctype's table to the domain. Unknown names are registered as
/// implicit domains (`<name>.db`, default tuning) so a doctype can opt in with
/// no separate declaration.
pub fn register_from_doctype_json(doctype_name: &str, json: &str) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else {
        return;
    };
    let Some(name) = value.get("db_domain").and_then(|v| v.as_str()) else {
        return;
    };
    if name.trim().is_empty() {
        return;
    }
    let domain = match domain_by_name(name) {
        Some(d) => Some(d),
        None => register_domain(DomainSpec::new(name)).ok(),
    };
    match domain {
        Some(d) => register_table_domain(&crate::pool::table_name(doctype_name), d),
        None => tracing::warn!(
            doctype = doctype_name,
            db_domain = name,
            "ignoring invalid db_domain on doctype"
        ),
    }
}

impl DbDomain {
    /// Returns the file name for this domain inside a site directory.
    pub fn file_name(&self) -> &'static str {
        match self {
            DbDomain::Core => "site.db",
            DbDomain::K8s => "k8s.db",
            DbDomain::Telemetry => "telemetry.db",
            DbDomain::State => "state.db",
            DbDomain::History => "history.db",
            DbDomain::Custom(name) => registry()
                .read()
                .unwrap()
                .entries
                .get(name)
                .map(|e| e.file_name)
                .unwrap_or("site.db"),
        }
    }

    /// Returns the full path for this domain's SQLite file.
    pub fn file_path(&self, site_path: &Path) -> PathBuf {
        site_path.join(self.file_name())
    }

    /// Suffix used in per-domain environment variables, e.g.
    /// `KIFF_SQLITE_MAX_CONNECTIONS_<SUFFIX>`.
    pub fn env_suffix(&self) -> String {
        match self {
            DbDomain::Core => "CORE".into(),
            DbDomain::K8s => "K8S".into(),
            DbDomain::Telemetry => "TELEMETRY".into(),
            DbDomain::State => "STATE".into(),
            DbDomain::History => "HISTORY".into(),
            DbDomain::Custom(name) => name.to_uppercase(),
        }
    }

    /// Default `(max_connections, busy_timeout_secs, acquire_timeout_secs)`.
    pub fn default_tuning(&self) -> (u32, u64, u64) {
        match self {
            DbDomain::Core => (8, 10, 30),
            DbDomain::K8s => (12, 30, 60),
            DbDomain::Telemetry => (8, 15, 45),
            DbDomain::State => (6, 10, 30),
            // Append-only audit trail: low write rate, small pool.
            DbDomain::History => (4, 10, 30),
            DbDomain::Custom(name) => {
                let reg = registry().read().unwrap();
                match reg.entries.get(name) {
                    Some(e) => (
                        e.max_connections.unwrap_or(8),
                        e.busy_timeout_secs.unwrap_or(10),
                        e.acquire_timeout_secs.unwrap_or(30),
                    ),
                    None => (8, 10, 30),
                }
            }
        }
    }

    /// Determine the domain for a physical table name.
    ///
    /// This is the single place in code that decides which table lives in
    /// which SQLite file when sharding is enabled. Order: explicit table
    /// overrides, registered custom domains, then the built-in rules.
    pub fn for_table(name: &str) -> Self {
        if is_move_pending(name) {
            return DbDomain::Core;
        }
        Self::for_table_assigned(name)
    }

    /// The domain a table is *assigned* to, ignoring any pending move. Used by
    /// the mover to decide where a table is going.
    pub fn for_table_assigned(name: &str) -> Self {
        let lower = name.to_lowercase();

        {
            let reg = registry().read().unwrap();
            if let Some(d) = reg.table_overrides.get(&lower) {
                return *d;
            }
            for key in &reg.order {
                let e = &reg.entries[key];
                if e.tables.iter().any(|t| *t == lower)
                    || e.table_prefixes.iter().any(|p| lower.starts_with(p.as_str()))
                {
                    return e.domain;
                }
            }
        }

        if lower.starts_with("k8s_")
            || lower == "kubernetes_cluster"
            || lower.starts_with("kubernetes_control_plane_node")
            || lower.starts_with("kubernetes_worker_node")
        {
            DbDomain::K8s
        } else if lower.starts_with("audit_ready_dns_")
            || lower.starts_with("infrastructure_server")
            || lower == "client_machine"
        {
            DbDomain::Telemetry
        } else if lower == "document_history" || lower.starts_with("document_history_") {
            // Durable document lifecycle history (written by the audit hooks).
            // Kept out of the core file so audit writes never queue behind the
            // site.db writer lock.
            DbDomain::History
        } else if lower.starts_with("patch_job") || lower.starts_with("agent_state") {
            DbDomain::State
        } else {
            DbDomain::Core
        }
    }

    /// The five built-in domains in their default order.
    pub fn builtin() -> &'static [DbDomain] {
        &[
            DbDomain::Core,
            DbDomain::K8s,
            DbDomain::Telemetry,
            DbDomain::State,
            DbDomain::History,
        ]
    }

    /// Only the externally registered domains, in registration order.
    pub fn custom() -> Vec<DbDomain> {
        let reg = registry().read().unwrap();
        reg.order.iter().map(|n| reg.entries[n].domain).collect()
    }

    /// Every domain: built-ins first, then registered custom domains.
    pub fn all() -> Vec<DbDomain> {
        let mut v = Self::builtin().to_vec();
        v.extend(Self::custom());
        v
    }
}

/// Returns true when per-domain SQLite sharding is enabled.
///
/// Controlled by the `KIFF_SQLITE_SHARDED` environment variable. When disabled
/// (the default), all domains share the core `site.db` and the system behaves
/// like the original single-database architecture.
pub fn sharding_enabled() -> bool {
    std::env::var("KIFF_SQLITE_SHARDED")
        .ok()
        .map(|s| s == "1" || s.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}
