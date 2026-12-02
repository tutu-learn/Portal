use crate::domain::{DbDomain, sharding_enabled};
use crate::pool::DatabasePool;
use error::Result;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use tracing::warn;

type SharedPool = Arc<RwLock<sqlx::SqlitePool>>;

/// A bundle of SQLite pools, one per logical domain.
///
/// When sharding is disabled, every non-core domain (built-in or custom)
/// aliases the core pool, so code that requests any domain still works against
/// the single `site.db`. Each pool is behind an `RwLock` so the runtime
/// watchdog can swap a wedged domain pool without disturbing the others.
///
/// Externally registered domains (see [`crate::register_domain`]) live in the
/// `custom` map. They are connected by [`DomainPools::connect`] if registered
/// beforehand, or later via [`DomainPools::ensure_domain`].
#[derive(Debug, Clone)]
pub struct DomainPools {
    core: SharedPool,
    k8s: SharedPool,
    telemetry: SharedPool,
    state: SharedPool,
    history: SharedPool,
    custom: Arc<RwLock<HashMap<&'static str, SharedPool>>>,
    /// Site directory, needed to connect custom domains after startup.
    site_path: Option<PathBuf>,
}

impl DomainPools {
    /// Build a DomainPools bundle where every domain aliases a single core
    /// pool. Useful for tests and for the Python bridge fallback.
    pub fn from_core_pool(pool: DatabasePool) -> Self {
        Self::from_core_pool_inner(pool.into_inner())
    }

    pub(crate) fn from_core_pool_inner(pool: sqlx::SqlitePool) -> Self {
        let shared = Arc::new(RwLock::new(pool));
        Self {
            core: shared.clone(),
            k8s: shared.clone(),
            telemetry: shared.clone(),
            state: shared.clone(),
            history: shared,
            custom: Arc::default(),
            site_path: None,
        }
    }

    /// Connect all domain pools for a site, including every custom domain
    /// registered so far.
    pub async fn connect(site_path: &Path) -> Result<Self> {
        let core = DatabasePool::connect_sqlite_domain(site_path, DbDomain::Core).await?;

        if !sharding_enabled() {
            // All domains alias the core pool so callers can ask for any domain
            // and transparently hit `site.db`.
            let shared = Arc::new(RwLock::new(core));
            return Ok(Self {
                core: shared.clone(),
                k8s: shared.clone(),
                telemetry: shared.clone(),
                state: shared.clone(),
                history: shared,
                custom: Arc::default(),
                site_path: Some(site_path.to_path_buf()),
            });
        }

        let k8s = DatabasePool::connect_sqlite_domain(site_path, DbDomain::K8s).await?;
        let telemetry = DatabasePool::connect_sqlite_domain(site_path, DbDomain::Telemetry).await?;
        let state = DatabasePool::connect_sqlite_domain(site_path, DbDomain::State).await?;
        let history = DatabasePool::connect_sqlite_domain(site_path, DbDomain::History).await?;

        let mut custom = HashMap::new();
        for domain in DbDomain::custom() {
            if let DbDomain::Custom(name) = domain {
                let pool = DatabasePool::connect_sqlite_domain(site_path, domain).await?;
                custom.insert(name, Arc::new(RwLock::new(pool)));
            }
        }

        Ok(Self {
            core: Arc::new(RwLock::new(core)),
            k8s: Arc::new(RwLock::new(k8s)),
            telemetry: Arc::new(RwLock::new(telemetry)),
            state: Arc::new(RwLock::new(state)),
            history: Arc::new(RwLock::new(history)),
            custom: Arc::new(RwLock::new(custom)),
            site_path: Some(site_path.to_path_buf()),
        })
    }

    /// Make sure a domain registered after `connect` has a pool. No-op for
    /// built-ins, already-connected domains, unsharded setups, and bundles
    /// without a site path (tests).
    pub async fn ensure_domain(&self, domain: DbDomain) -> Result<()> {
        let DbDomain::Custom(name) = domain else {
            return Ok(());
        };
        if !sharding_enabled() || self.custom.read().unwrap().contains_key(name) {
            return Ok(());
        }
        let Some(site_path) = self.site_path.as_deref() else {
            return Ok(());
        };
        let pool = DatabasePool::connect_sqlite_domain(site_path, domain).await?;
        self.custom
            .write()
            .unwrap()
            .entry(name)
            .or_insert_with(|| Arc::new(RwLock::new(pool)));
        Ok(())
    }

    /// Site directory this bundle was connected for, if any.
    pub fn site_path(&self) -> Option<&Path> {
        self.site_path.as_deref()
    }

    /// True when `domain` has its own pool (not an alias of core).
    pub(crate) fn has_own_pool(&self, domain: DbDomain) -> bool {
        match domain {
            DbDomain::Core => true,
            DbDomain::Custom(name) => {
                sharding_enabled() && self.custom.read().unwrap().contains_key(name)
            }
            _ => sharding_enabled(),
        }
    }

    /// Connect any registered custom domains that don't have a pool yet.
    pub async fn ensure_all_domains(&self) -> Result<()> {
        for domain in DbDomain::custom() {
            self.ensure_domain(domain).await?;
        }
        Ok(())
    }

    /// Returns a handle to the pool for a given domain. The handle routes
    /// doctype-based operations to the requested domain and stays valid after
    /// a watchdog swap because it resolves the actual `SqlitePool` lazily.
    pub fn pool_for(self: &Arc<Self>, domain: DbDomain) -> DatabasePool {
        DatabasePool::new(Arc::clone(self), domain)
    }

    /// Shorthand for a handle to the core (metadata) pool.
    pub fn core(self: &Arc<Self>) -> DatabasePool {
        self.pool_for(DbDomain::Core)
    }

    /// Returns the underlying `SqlitePool` currently installed for a domain.
    /// Most callers should use `pool_for` so they pick up watchdog swaps.
    ///
    /// A custom domain with no pool of its own falls back to the core pool.
    /// That is the normal unsharded behaviour; when sharding is on it means
    /// the domain was registered but never connected, so it warns.
    pub(crate) fn raw_pool_for(&self, domain: DbDomain) -> sqlx::SqlitePool {
        match domain {
            DbDomain::Core => self.core.read().unwrap().clone(),
            DbDomain::K8s => self.k8s.read().unwrap().clone(),
            DbDomain::Telemetry => self.telemetry.read().unwrap().clone(),
            DbDomain::State => self.state.read().unwrap().clone(),
            DbDomain::History => self.history.read().unwrap().clone(),
            DbDomain::Custom(name) => {
                if let Some(p) = self.custom.read().unwrap().get(name) {
                    return p.read().unwrap().clone();
                }
                if sharding_enabled() && self.site_path.is_some() {
                    warn!(
                        domain = name,
                        "custom domain not connected; falling back to core pool \
                         (call DomainPools::ensure_domain after registering)"
                    );
                }
                self.core.read().unwrap().clone()
            }
        }
    }

    /// Swap a single domain's underlying pool. Used by the watchdog after
    /// healing a wedged domain.
    pub fn swap_pool(&self, domain: DbDomain, new_pool: sqlx::SqlitePool) {
        match domain {
            DbDomain::Core => *self.core.write().unwrap() = new_pool,
            DbDomain::K8s => *self.k8s.write().unwrap() = new_pool,
            DbDomain::Telemetry => *self.telemetry.write().unwrap() = new_pool,
            DbDomain::State => *self.state.write().unwrap() = new_pool,
            DbDomain::History => *self.history.write().unwrap() = new_pool,
            DbDomain::Custom(name) => {
                let existing = self.custom.read().unwrap().get(name).cloned();
                match existing {
                    Some(slot) => *slot.write().unwrap() = new_pool,
                    None => {
                        self.custom
                            .write()
                            .unwrap()
                            .insert(name, Arc::new(RwLock::new(new_pool)));
                    }
                }
            }
        }
    }

    /// Close every pool. Used by the watchdog before reconnecting, or during
    /// shutdown.
    pub async fn close(&self) {
        let core = self.core.read().unwrap().clone();
        core.close().await;
        if sharding_enabled() {
            let (k8s, telemetry, state, history) = (
                self.k8s.read().unwrap().clone(),
                self.telemetry.read().unwrap().clone(),
                self.state.read().unwrap().clone(),
                self.history.read().unwrap().clone(),
            );
            k8s.close().await;
            telemetry.close().await;
            state.close().await;
            history.close().await;
            let customs: Vec<sqlx::SqlitePool> = self
                .custom
                .read()
                .unwrap()
                .values()
                .map(|p| p.read().unwrap().clone())
                .collect();
            for p in customs {
                p.close().await;
            }
        }
    }
}
