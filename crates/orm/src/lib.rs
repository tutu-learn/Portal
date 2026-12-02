pub mod admin_sql;
pub mod backends;
pub mod doctype_sync;
pub mod document;
pub mod domain;
pub mod domain_pools;
pub mod filters;
pub mod hooks;
pub mod migrations;
pub mod password;
pub mod pool;
pub mod query;
pub mod shard_migration;

pub use document::Document;
pub use domain::{
    clear_move_pending, domain_by_name, is_move_pending, mark_move_pending, register_domain, register_from_doctype_json, register_table_domain, DbDomain,
    DomainSpec, sharding_enabled,
};
pub use domain_pools::DomainPools;
pub use filters::FilterCondition;
pub use hooks::{add_hook_runner, clear_hook_runners, set_hook_runner, DocHookRunner};
pub use pool::DatabasePool;
pub use query::QueryBuilder;

#[cfg(test)]
pub(crate) mod test_support {
    use std::ffi::{OsStr, OsString};
    use tokio::sync::{Mutex, MutexGuard};

    /// The ORM tests share process-wide state: the global domain registry and
    /// the `KIFF_*` environment flags (`KIFF_SQLITE_SHARDED`,
    /// `KIFF_MOVE_CHUNK_ROWS`, `KIFF_INDEX_DEFER_ROWS`). Running them in
    /// parallel lets one test observe another test's configuration. Every test
    /// that touches that state holds this guard for its whole body.
    static SERIAL: Mutex<()> = Mutex::const_new(());

    pub(crate) async fn serial() -> MutexGuard<'static, ()> {
        SERIAL.lock().await
    }

    /// Temporarily sets an env var and restores the previous value on drop, so
    /// a panicking test cannot leak its configuration into the next one.
    ///
    /// Callers must hold [`serial`] and declare this *after* the serial guard,
    /// so the env is restored before the lock is released.
    pub(crate) struct EnvVar {
        key: &'static str,
        previous: Option<OsString>,
    }

    impl EnvVar {
        pub(crate) fn set(key: &'static str, value: impl AsRef<OsStr>) -> Self {
            let previous = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, previous }
        }
    }

    impl Drop for EnvVar {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }
}
