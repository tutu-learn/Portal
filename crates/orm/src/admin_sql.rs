//! Engine for the admin SQL console (`/admin/sql`).
//!
//! Gives system administrators an SSMS-style view of a site's databases:
//! browse every domain file, inspect tables, and run SQL. Safety rules live
//! here rather than in the UI so they hold for any caller:
//!
//! * [`SqlAccess::Viewer`] can only run read-only statements.
//! * [`SqlAccess::Executor`] may also write; scripts run in one transaction.
//! * Secret-bearing tables (password hashes, sessions, API tokens) are visible
//!   only to [`SqlAccess::Admin`].
//! * `ATTACH`, `DETACH`, `VACUUM` and pragmas that could disturb the shared
//!   WAL / pool (journal mode, checkpoints, ...) are refused for everyone.
//! * Pool connections are never left in `query_only` mode or inside an open
//!   transaction: the script runs in a spawned task, so a dropped HTTP request
//!   cannot skip the cleanup.
//! * Each statement has a timeout enforced with `sqlite3_interrupt`.

use crate::domain::{domain_by_name, sharding_enabled, DbDomain};
use crate::domain_pools::DomainPools;
use error::{Result, RuntimeError};
use futures_util::StreamExt;
use serde::Serialize;
use serde_json::{json, Value};
use sqlx::{Column, Executor, Row, ValueRef};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// What the caller may do. Derived from roles by the HTTP layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SqlAccess {
    /// Role `SQL Viewer`: schema browser + read-only queries.
    Viewer,
    /// Role `SQL Executor`: also write / DDL statements.
    Executor,
    /// `Administrator` or `System Manager`: everything, including secrets.
    Admin,
}

impl SqlAccess {
    pub fn can_write(self) -> bool {
        self >= SqlAccess::Executor
    }
    pub fn sees_restricted(self) -> bool {
        self == SqlAccess::Admin
    }
}

/// Tables holding credentials or live session material. Hidden from, and
/// unqueryable by, everyone below [`SqlAccess::Admin`].
const RESTRICTED_TABLES: &[&str] = &["__auth", "__kiff_sessions", "tabsessions", "__kiff_logger_tokens"];

#[derive(Debug, Clone, Serialize)]
pub struct DatabaseInfo {
    pub name: String,
    pub label: String,
    pub file: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ObjectInfo {
    pub name: String,
    /// `table` or `view`.
    pub kind: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ColumnInfo {
    pub name: String,
    pub data_type: String,
    pub not_null: bool,
    pub default: Option<String>,
    pub pk: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct IndexInfo {
    pub name: String,
    pub unique: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct TableDetails {
    pub columns: Vec<ColumnInfo>,
    pub indexes: Vec<IndexInfo>,
}

#[derive(Debug, Clone)]
pub struct RunOptions {
    /// Run writes (needs [`SqlAccess::Executor`] or above). Off = read-only.
    pub allow_write: bool,
    pub max_rows: usize,
    pub statement_timeout: Duration,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self { allow_write: false, max_rows: 1000, statement_timeout: Duration::from_secs(60) }
    }
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct ResultSet {
    pub statement: String,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    pub rows_affected: Option<u64>,
    /// More rows existed than `max_rows`.
    pub truncated: bool,
    pub elapsed_ms: u64,
    pub error: Option<String>,
}

// ---------------------------------------------------------------------------
// Schema browsing
// ---------------------------------------------------------------------------

/// Databases (domain files) available to browse. With sharding off, every
/// domain lives in `site.db`, so there is just one.
pub fn list_databases(pools: &Arc<DomainPools>) -> Vec<DatabaseInfo> {
    let mut out = Vec::new();
    let site_path = pools.site_path().map(|p| p.to_path_buf());
    for domain in DbDomain::all() {
        let is_core = domain == DbDomain::Core;
        if !is_core && !pools.has_own_pool(domain) {
            continue;
        }
        let (name, label) = match domain {
            DbDomain::Custom(n) => (n.to_string(), format!("{} ({})", n, domain.file_name())),
            d => {
                let n = d.env_suffix().to_lowercase();
                (n.clone(), format!("{} ({})", n, d.file_name()))
            }
        };
        let size_bytes = site_path
            .as_ref()
            .and_then(|p| std::fs::metadata(domain.file_path(p)).ok())
            .map(|m| m.len())
            .unwrap_or(0);
        out.push(DatabaseInfo { name, label, file: domain.file_name().to_string(), size_bytes });
    }
    out
}

fn resolve_database(pools: &Arc<DomainPools>, name: &str) -> Result<DbDomain> {
    let domain = domain_by_name(name)
        .ok_or_else(|| RuntimeError::Config(format!("unknown database '{}'", name)))?;
    if domain != DbDomain::Core && !pools.has_own_pool(domain) {
        // Unsharded: this domain is just part of site.db.
        return Ok(DbDomain::Core);
    }
    Ok(domain)
}

fn is_restricted(name: &str) -> bool {
    let lower = name.to_lowercase();
    RESTRICTED_TABLES.iter().any(|r| lower == *r)
}

/// Tables and views in a database (internal `sqlite_*` objects excluded).
pub async fn list_objects(
    pools: &Arc<DomainPools>,
    database: &str,
    access: SqlAccess,
) -> Result<Vec<ObjectInfo>> {
    let domain = resolve_database(pools, database)?;
    let pool = pools.raw_pool_for(domain);
    let rows = sqlx::query(
        "SELECT name, type FROM sqlite_master WHERE type IN ('table','view') \
         AND name NOT LIKE 'sqlite_%' ORDER BY type DESC, name COLLATE NOCASE",
    )
    .fetch_all(&pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|r| {
            let name: String = r.try_get("name").ok()?;
            let kind: String = r.try_get("type").ok()?;
            if !access.sees_restricted() && is_restricted(&name) {
                return None;
            }
            Some(ObjectInfo { name, kind })
        })
        .collect())
}

/// Columns and indexes of one table or view.
pub async fn table_details(
    pools: &Arc<DomainPools>,
    database: &str,
    table: &str,
    access: SqlAccess,
) -> Result<TableDetails> {
    if !access.sees_restricted() && is_restricted(table) {
        return Err(RuntimeError::Config("permission denied for this table".into()));
    }
    let domain = resolve_database(pools, database)?;
    let pool = pools.raw_pool_for(domain);
    let exists: Option<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE name = ?1 AND type IN ('table','view')",
    )
    .bind(table)
    .fetch_optional(&pool)
    .await?;
    let table = exists.ok_or_else(|| RuntimeError::Config(format!("no such table '{}'", table)))?;

    let cols = sqlx::query("SELECT name, type, \"notnull\", dflt_value, pk FROM pragma_table_info(?1)")
        .bind(&table)
        .fetch_all(&pool)
        .await?;
    let columns = cols
        .into_iter()
        .map(|r| ColumnInfo {
            name: r.try_get("name").unwrap_or_default(),
            data_type: r.try_get("type").unwrap_or_default(),
            not_null: r.try_get::<i64, _>("notnull").unwrap_or(0) != 0,
            default: r.try_get::<Option<String>, _>("dflt_value").unwrap_or(None),
            pk: r.try_get("pk").unwrap_or(0),
        })
        .collect();
    let idx = sqlx::query("SELECT name, \"unique\" FROM pragma_index_list(?1)")
        .bind(&table)
        .fetch_all(&pool)
        .await
        .unwrap_or_default();
    let indexes = idx
        .into_iter()
        .map(|r| IndexInfo {
            name: r.try_get("name").unwrap_or_default(),
            unique: r.try_get::<i64, _>("unique").unwrap_or(0) != 0,
        })
        .collect();
    Ok(TableDetails { columns, indexes })
}

// ---------------------------------------------------------------------------
// Script parsing and safety checks
// ---------------------------------------------------------------------------

/// Split a script into statements on `;`, respecting quotes, comments and
/// `CREATE TRIGGER ... BEGIN ... END` bodies.
pub fn split_statements(sql: &str) -> Vec<String> {
    let chars: Vec<char> = sql.chars().collect();
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\'' | '"' | '`' => {
                cur.push(c);
                i += 1;
                while i < chars.len() {
                    cur.push(chars[i]);
                    if chars[i] == c {
                        // Doubled quote = escaped quote.
                        if i + 1 < chars.len() && chars[i + 1] == c {
                            cur.push(chars[i + 1]);
                            i += 2;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
                i += 1;
            }
            '[' => {
                // [bracket quoted] identifiers.
                cur.push(c);
                i += 1;
                while i < chars.len() {
                    cur.push(chars[i]);
                    if chars[i] == ']' {
                        break;
                    }
                    i += 1;
                }
                i += 1;
            }
            '-' if chars.get(i + 1) == Some(&'-') => {
                while i < chars.len() && chars[i] != '\n' {
                    cur.push(chars[i]);
                    i += 1;
                }
            }
            '/' if chars.get(i + 1) == Some(&'*') => {
                cur.push_str("/*");
                i += 2;
                while i < chars.len() {
                    if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                        cur.push_str("*/");
                        i += 2;
                        break;
                    }
                    cur.push(chars[i]);
                    i += 1;
                }
            }
            ';' => {
                if in_trigger_body(&cur) {
                    cur.push(';');
                } else {
                    push_statement(&mut out, &mut cur);
                }
                i += 1;
            }
            _ => {
                cur.push(c);
                i += 1;
            }
        }
    }
    push_statement(&mut out, &mut cur);
    out
}

fn push_statement(out: &mut Vec<String>, cur: &mut String) {
    if !strip_leading_noise(cur).trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    cur.clear();
}

/// True while inside a `CREATE TRIGGER` whose closing `END` hasn't been seen.
fn in_trigger_body(stmt: &str) -> bool {
    let body = strip_leading_noise(stmt).to_uppercase();
    let words: Vec<&str> = body.split(|c: char| !c.is_alphanumeric() && c != '_').filter(|w| !w.is_empty()).collect();
    if words.first() != Some(&"CREATE") || !words.iter().take(4).any(|w| *w == "TRIGGER") {
        return false;
    }
    let began = words.contains(&"BEGIN");
    began && words.last() != Some(&"END")
}

/// Drop leading whitespace and comments.
fn strip_leading_noise(s: &str) -> &str {
    let mut rest = s;
    loop {
        let t = rest.trim_start();
        if let Some(r) = t.strip_prefix("--") {
            rest = r.split_once('\n').map(|x| x.1).unwrap_or("");
        } else if let Some(r) = t.strip_prefix("/*") {
            rest = r.split_once("*/").map(|x| x.1).unwrap_or("");
        } else {
            return t;
        }
    }
}

fn first_keyword(stmt: &str) -> String {
    strip_leading_noise(stmt)
        .trim_start_matches('(')
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .next()
        .unwrap_or("")
        .to_uppercase()
}

/// `(name, has_assignment_or_args)` of a `PRAGMA` statement.
fn pragma_parts(stmt: &str) -> (String, bool) {
    let body = strip_leading_noise(stmt);
    let after = body[first_keyword(stmt).len()..].trim_start();
    let end = after.find(|c: char| c == '(' || c == '=' || c.is_whitespace() || c == ';').unwrap_or(after.len());
    let full = &after[..end];
    // Optional `schema.` prefix.
    let name = full.rsplit('.').next().unwrap_or(full).to_lowercase();
    let tail = after[end..].trim_start();
    (name, tail.starts_with('=') || tail.starts_with('('))
}

const READ_PRAGMAS: &[&str] = &[
    "table_info", "table_xinfo", "table_list", "index_list", "index_info", "index_xinfo",
    "foreign_key_list", "foreign_key_check", "database_list", "integrity_check", "quick_check",
    "page_count", "page_size", "freelist_count", "compile_options", "schema_version",
    "user_version", "collation_list", "function_list", "module_list", "foreign_keys",
    "encoding", "data_version", "max_page_count",
];

/// Pragmas that could break the shared pools / WAL handling for everyone.
const BLOCKED_PRAGMAS: &[&str] = &[
    "journal_mode", "locking_mode", "query_only", "writable_schema", "wal_checkpoint",
    "wal_autocheckpoint", "journal_size_limit", "synchronous", "temp_store_directory",
    "data_store_directory", "mmap_size", "trusted_schema", "cell_size_check",
];

/// Reject statements the console never runs, then enforce role limits.
fn precheck(stmt: &str, access: SqlAccess, allow_write: bool) -> std::result::Result<bool, String> {
    let kw = first_keyword(stmt);
    match kw.as_str() {
        "ATTACH" | "DETACH" => return Err(format!("{} is not allowed in the SQL console", kw)),
        "VACUUM" => return Err("VACUUM is not allowed in the SQL console (it can write arbitrary files)".into()),
        _ => {}
    }

    // The audit log is append-only for every role, including Administrator.
    if stmt.to_lowercase().contains("__kiff_sql_audit")
        && !matches!(kw.as_str(), "SELECT" | "WITH" | "EXPLAIN" | "VALUES")
    {
        return Err("the SQL audit log is append-only and cannot be modified".into());
    }

    if !access.sees_restricted() {
        let lower = stmt.to_lowercase();
        if let Some(t) = RESTRICTED_TABLES.iter().find(|t| lower.contains(*t)) {
            return Err(format!("permission denied: '{}' is restricted to administrators", t));
        }
    }

    let upper = stmt.to_uppercase();
    let returns_rows = matches!(kw.as_str(), "SELECT" | "WITH" | "EXPLAIN" | "VALUES" | "PRAGMA")
        || upper.contains(" RETURNING ");

    if kw == "PRAGMA" {
        let (name, assigns) = pragma_parts(stmt);
        if BLOCKED_PRAGMAS.contains(&name.as_str()) {
            return Err(format!("PRAGMA {} is not allowed in the SQL console", name));
        }
        if !allow_write && (assigns && !matches!(name.as_str(), "table_info" | "table_xinfo" | "index_list" | "index_info" | "index_xinfo" | "foreign_key_list" | "foreign_key_check")
            || !READ_PRAGMAS.contains(&name.as_str()))
        {
            return Err(format!("PRAGMA {} needs the SQL Executor role", name));
        }
    }

    if !allow_write {
        let readable = matches!(kw.as_str(), "SELECT" | "WITH" | "EXPLAIN" | "VALUES" | "PRAGMA");
        if !readable {
            return Err(format!(
                "{} changes data; switch to write mode (requires the SQL Executor role)",
                if kw.is_empty() { "this statement".into() } else { kw }
            ));
        }
    }
    Ok(returns_rows)
}

// ---------------------------------------------------------------------------
// Execution
// ---------------------------------------------------------------------------

fn cell(row: &sqlx::sqlite::SqliteRow, i: usize) -> Value {
    match row.try_get_raw(i) {
        Ok(raw) if raw.is_null() => return Value::Null,
        Err(_) => return Value::Null,
        _ => {}
    }
    if let Ok(v) = row.try_get::<i64, _>(i) {
        // JS numbers are exact only to 2^53.
        return if v.abs() > 9_007_199_254_740_991 { Value::String(v.to_string()) } else { json!(v) };
    }
    if let Ok(v) = row.try_get::<f64, _>(i) {
        return serde_json::Number::from_f64(v).map(Value::Number).unwrap_or_else(|| Value::String(v.to_string()));
    }
    if let Ok(v) = row.try_get::<String, _>(i) {
        const MAX: usize = 100_000;
        return if v.len() > MAX {
            let mut cut = MAX;
            while !v.is_char_boundary(cut) {
                cut -= 1;
            }
            Value::String(format!("{}… [+{} bytes]", &v[..cut], v.len() - cut))
        } else {
            Value::String(v)
        };
    }
    if let Ok(v) = row.try_get::<Vec<u8>, _>(i) {
        let hex: String = v.iter().take(64).map(|b| format!("{:02x}", b)).collect();
        return Value::String(format!("0x{}{}", hex, if v.len() > 64 { "…" } else { "" }));
    }
    Value::Null
}

async fn run_statement(
    conn: &mut sqlx::SqliteConnection,
    stmt: &str,
    returns_rows: bool,
    opts: &RunOptions,
) -> std::result::Result<ResultSet, String> {
    let started = Instant::now();
    let mut rs = ResultSet { statement: stmt.chars().take(400).collect(), ..Default::default() };

    if returns_rows {
        let mut stream = sqlx::query(stmt).fetch(&mut *conn);
        while let Some(item) = stream.next().await {
            let row = item.map_err(|e| e.to_string())?;
            if rs.columns.is_empty() {
                rs.columns = row.columns().iter().map(|c| c.name().to_string()).collect();
            }
            if rs.rows.len() >= opts.max_rows {
                rs.truncated = true;
                break;
            }
            rs.rows.push((0..row.len()).map(|i| cell(&row, i)).collect());
        }
        drop(stream);
        if rs.columns.is_empty() {
            // Empty result: still show the header, like SSMS.
            if let Ok(d) = (&mut *conn).describe(stmt).await {
                rs.columns = d.columns().iter().map(|c| c.name().to_string()).collect();
            }
        }
    } else {
        let r = sqlx::query(stmt).execute(&mut *conn).await.map_err(|e| e.to_string())?;
        // sqlite3_changes() is stale after DDL, so only report it for DML.
        if matches!(first_keyword(stmt).as_str(), "INSERT" | "UPDATE" | "DELETE" | "REPLACE") {
            rs.rows_affected = Some(r.rows_affected());
        }
    }
    rs.elapsed_ms = started.elapsed().as_millis() as u64;
    Ok(rs)
}

/// After a failed statement, make sure the connection's worker is idle again.
///
/// sqlx's SQLite worker keeps stepping a statement until the result stream
/// closes, and SQLite restarts a statement that errored when stepped again. So
/// an interrupted runaway query would start a *second* full run and every later
/// command on the connection would queue behind it. Interrupting repeatedly
/// until a trivial statement completes breaks that loop.
async fn unblock(conn: &mut sqlx::SqliteConnection, handle: usize) {
    let ping = sqlx::query("SELECT 1").execute(&mut *conn);
    tokio::pin!(ping);
    let deadline = tokio::time::sleep(Duration::from_secs(10));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut ping => return,
            _ = &mut deadline => {
                warn!("sql console: connection did not become idle after interrupt");
                return;
            }
            _ = tokio::time::sleep(Duration::from_millis(20)) => {
                // SAFETY: see the interrupt in `run_script`.
                unsafe { libsqlite3_sys::sqlite3_interrupt(handle as *mut libsqlite3_sys::sqlite3) };
            }
        }
    }
}

/// Run a script against one database. Returns one [`ResultSet`] per statement
/// run; execution stops at the first error (reported in that set's `error`).
/// In write mode the whole script is one transaction: an error rolls back
/// everything before it.
pub async fn run_script(
    pools: &Arc<DomainPools>,
    database: &str,
    sql: &str,
    access: SqlAccess,
    opts: RunOptions,
    user: &str,
) -> Result<Vec<ResultSet>> {
    if sql.len() > 1_000_000 {
        return Err(RuntimeError::Config("script too large (1 MB max)".into()));
    }
    let allow_write = opts.allow_write && access.can_write();
    if opts.allow_write && !access.can_write() {
        return Err(RuntimeError::Config("write mode requires the SQL Executor role".into()));
    }
    let domain = resolve_database(pools, database)?;
    let statements = split_statements(sql);
    if statements.is_empty() {
        return Ok(vec![]);
    }

    // Validate the whole script up front so nothing runs if any statement is
    // refused.
    let mut plan = Vec::with_capacity(statements.len());
    for s in &statements {
        match precheck(s, access, allow_write) {
            Ok(returns_rows) => plan.push((s.clone(), returns_rows)),
            Err(msg) => {
                audit(pools, user, access, database, allow_write, sql, Some(&msg)).await;
                return Ok(vec![ResultSet {
                    statement: s.chars().take(400).collect(),
                    error: Some(msg),
                    ..Default::default()
                }]);
            }
        }
    }

    let pool = pools.raw_pool_for(domain);
    let pools_for_audit = Arc::clone(pools);
    let (user, database, sql_owned) = (user.to_string(), database.to_string(), sql.to_string());

    // Spawned so the cleanup below runs even if the HTTP request is dropped.
    let handle = tokio::spawn(async move {
        let mut conn = pool.acquire().await.map_err(|e| RuntimeError::Config(format!("acquire connection: {}", e)))?;
        let interrupt_handle: usize = {
            let mut lh = conn.lock_handle().await.map_err(|e| RuntimeError::Config(e.to_string()))?;
            lh.as_raw_handle().as_ptr() as usize
        };

        if !allow_write {
            let _ = sqlx::query("PRAGMA query_only = ON").execute(&mut *conn).await;
        }
        // The script manages its own transactions if it contains any.
        let own_tx = plan.iter().any(|(s, _)| matches!(first_keyword(s).as_str(), "BEGIN" | "COMMIT" | "END" | "ROLLBACK" | "SAVEPOINT" | "RELEASE"));
        let auto_tx = allow_write && !own_tx && plan.iter().any(|(s, _)| !matches!(first_keyword(s).as_str(), "SELECT" | "WITH" | "EXPLAIN" | "VALUES"));
        let mut started_tx = false;
        if auto_tx {
            match sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await {
                Ok(_) => started_tx = true,
                Err(e) => warn!("sql console: BEGIN failed: {}", e),
            }
        }

        let mut results: Vec<ResultSet> = Vec::new();
        let mut failed = false;
        for (stmt, returns_rows) in &plan {
            // Scoped so the statement future (which borrows `conn`) is dropped
            // before any cleanup below uses the connection again.
            let outcome = {
                let run = run_statement(&mut conn, stmt, *returns_rows, &opts);
                tokio::pin!(run);
                tokio::select! {
                    r = &mut run => r,
                    _ = tokio::time::sleep(opts.statement_timeout) => {
                        // SAFETY: the handle belongs to `conn`, which is alive and
                        // owned by this task; sqlite3_interrupt is thread-safe.
                        unsafe { libsqlite3_sys::sqlite3_interrupt(interrupt_handle as *mut libsqlite3_sys::sqlite3) };
                        match run.await {
                            Ok(r) => Ok(r),
                            Err(e) => Err(format!("statement timed out after {}s ({})", opts.statement_timeout.as_secs(), e)),
                        }
                    }
                }
            };
            match outcome {
                Ok(rs) => results.push(rs),
                Err(msg) => {
                    results.push(ResultSet {
                        statement: stmt.chars().take(400).collect(),
                        error: Some(msg),
                        ..Default::default()
                    });
                    failed = true;
                    unblock(&mut conn, interrupt_handle).await;
                    break;
                }
            }
        }

        // Cleanup: leave the pooled connection exactly as we found it.
        if started_tx {
            let end = if failed { "ROLLBACK" } else { "COMMIT" };
            if let Err(e) = sqlx::query(end).execute(&mut *conn).await {
                warn!("sql console: {} failed: {}", end, e);
                let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
                if !failed {
                    results.push(ResultSet { error: Some(format!("commit failed: {}", e)), ..Default::default() });
                }
            }
        } else if own_tx {
            // A script that opened its own transaction and didn't close it.
            let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
        }
        if sqlx::query("PRAGMA query_only = OFF").execute(&mut *conn).await.is_err() {
            warn!("sql console: could not reset query_only; discarding connection");
            drop(conn.detach());
        }

        let err = results.iter().find_map(|r| r.error.clone());
        audit(&pools_for_audit, &user, access, &database, allow_write, &sql_owned, err.as_deref()).await;
        Ok::<_, RuntimeError>(results)
    });

    handle.await.map_err(|e| RuntimeError::Config(format!("console task failed: {}", e)))?
}

/// Record who ran what. Every run is logged — reads, writes and refused
/// attempts — to `__kiff_sql_audit` (append-only: triggers reject UPDATE and
/// DELETE) and through `tracing`. An audit failure never blocks a query but is
/// logged loudly.
async fn audit(
    pools: &Arc<DomainPools>,
    user: &str,
    access: SqlAccess,
    database: &str,
    write: bool,
    sql: &str,
    error: Option<&str>,
) {
    info!(
        target: "sql_console",
        user = user, access = ?access, database = database, write = write, ok = error.is_none(),
        sql = %sql.chars().take(2000).collect::<String>(),
        "sql console statement"
    );
    let core = pools.raw_pool_for(DbDomain::Core);
    let setup = [
        "CREATE TABLE IF NOT EXISTS __kiff_sql_audit (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            ts TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            user TEXT NOT NULL, database TEXT NOT NULL, write_mode INTEGER NOT NULL,
            ok INTEGER NOT NULL, error TEXT, sql TEXT NOT NULL, access TEXT
        )",
        "CREATE TRIGGER IF NOT EXISTS __kiff_sql_audit_no_update BEFORE UPDATE ON __kiff_sql_audit
            BEGIN SELECT RAISE(ABORT, 'audit log is append-only'); END",
        "CREATE TRIGGER IF NOT EXISTS __kiff_sql_audit_no_delete BEFORE DELETE ON __kiff_sql_audit
            BEGIN SELECT RAISE(ABORT, 'audit log is append-only'); END",
    ];
    for sql in setup {
        if let Err(e) = sqlx::query(sql).execute(&core).await {
            warn!(target: "sql_console", "audit table setup failed: {}", e);
        }
    }
    // Tables created before the `access` column existed.
    let _ = sqlx::query("ALTER TABLE __kiff_sql_audit ADD COLUMN access TEXT").execute(&core).await;

    let role = format!("{:?}", access).to_lowercase();
    if let Err(e) = sqlx::query(
        "INSERT INTO __kiff_sql_audit(user, access, database, write_mode, ok, error, sql) VALUES (?1,?2,?3,?4,?5,?6,?7)",
    )
    .bind(user)
    .bind(role)
    .bind(database)
    .bind(write as i64)
    .bind(error.is_none() as i64)
    .bind(error)
    .bind(sql.chars().take(20_000).collect::<String>())
    .execute(&core)
    .await
    {
        warn!(target: "sql_console", user = user, "FAILED to write SQL audit record: {}", e);
    }
}

/// Whether the console is enabled (`ANRI_SQL_CONSOLE=off` disables it).
pub fn console_enabled() -> bool {
    !matches!(std::env::var("ANRI_SQL_CONSOLE"), Ok(v) if v.eq_ignore_ascii_case("off") || v == "0")
}

/// True when sharding is on, i.e. there is more than the core database.
pub fn multiple_databases() -> bool {
    sharding_enabled()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_respecting_quotes_comments_and_triggers() {
        let s = split_statements("SELECT 'a;b'; -- c;d\nSELECT \"x;\" ; /* ; */ SELECT 3");
        assert_eq!(s.len(), 3);
        let t = split_statements(
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO l VALUES (1); DELETE FROM l; END; SELECT 1",
        );
        assert_eq!(t.len(), 2);
        assert!(t[0].ends_with("END"));
    }

    async fn pools() -> (
        tempfile::TempDir,
        Arc<DomainPools>,
        tokio::sync::MutexGuard<'static, ()>,
    ) {
        let guard = crate::test_support::serial().await;
        let dir = tempfile::tempdir().unwrap();
        let p = Arc::new(DomainPools::connect(dir.path()).await.unwrap());
        (dir, p, guard)
    }

    async fn run(p: &Arc<DomainPools>, sql: &str, access: SqlAccess, write: bool) -> Vec<ResultSet> {
        let opts = RunOptions { allow_write: write, ..Default::default() };
        run_script(p, "core", sql, access, opts, "tester").await.unwrap()
    }

    #[tokio::test]
    async fn viewer_reads_but_cannot_write_and_pool_is_left_clean() {
        let (_d, p, _serial) = pools().await;
        let w = run(&p, "CREATE TABLE t(a INTEGER, b TEXT); INSERT INTO t VALUES (1,'x'),(2,NULL)", SqlAccess::Executor, true).await;
        assert!(w.iter().all(|r| r.error.is_none()), "{:?}", w);
        assert_eq!(w[1].rows_affected, Some(2));

        let r = run(&p, "SELECT COUNT(*) AS c, SUM(a) AS s, b FROM t GROUP BY b ORDER BY b", SqlAccess::Viewer, false).await;
        assert_eq!(r[0].columns, vec!["c", "s", "b"]);
        assert_eq!(r[0].rows[0], vec![json!(1), json!(2), Value::Null]); // untyped aggregates decode
        assert_eq!(r[0].rows[1][2], json!("x"));

        let bad = run(&p, "DELETE FROM t", SqlAccess::Viewer, false).await;
        assert!(bad[0].error.as_deref().unwrap().contains("changes data"));
        assert!(run_script(&p, "core", "DELETE FROM t", SqlAccess::Viewer, RunOptions { allow_write: true, ..Default::default() }, "t").await.is_err());

        // The pool connection must not be stuck read-only afterwards.
        let again = run(&p, "UPDATE t SET b='y' WHERE a=1", SqlAccess::Executor, true).await;
        assert!(again[0].error.is_none(), "{:?}", again);
    }

    #[tokio::test]
    async fn write_script_is_atomic() {
        let (_d, p, _serial) = pools().await;
        run(&p, "CREATE TABLE t(a INTEGER PRIMARY KEY)", SqlAccess::Executor, true).await;
        let r = run(&p, "INSERT INTO t VALUES (1); INSERT INTO t VALUES (2); INSERT INTO t VALUES (1)", SqlAccess::Executor, true).await;
        assert!(r.last().unwrap().error.is_some());
        let n = run(&p, "SELECT COUNT(*) AS n FROM t", SqlAccess::Viewer, false).await;
        assert_eq!(n[0].rows[0][0], json!(0), "failed script must roll back completely");
        // Not left inside a transaction either.
        let ok = run(&p, "INSERT INTO t VALUES (7)", SqlAccess::Executor, true).await;
        assert!(ok[0].error.is_none());
    }

    #[tokio::test]
    async fn runaway_statement_is_interrupted() {
        let (_d, p, _serial) = pools().await;
        let opts = RunOptions { statement_timeout: Duration::from_millis(300), ..Default::default() };
        let t = Instant::now();
        let r = run_script(&p, "core", "WITH RECURSIVE r(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM r) SELECT COUNT(*) FROM r", SqlAccess::Viewer, opts, "t").await.unwrap();
        assert!(r[0].error.as_deref().unwrap().contains("timed out"), "{:?}", r[0].error);
        assert!(t.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn rows_are_capped() {
        let (_d, p, _serial) = pools().await;
        let opts = RunOptions { max_rows: 10, ..Default::default() };
        let r = run_script(&p, "core", "WITH RECURSIVE r(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM r WHERE i < 1000) SELECT i FROM r", SqlAccess::Viewer, opts, "t").await.unwrap();
        assert_eq!(r[0].rows.len(), 10);
        assert!(r[0].truncated);
    }

    #[tokio::test]
    async fn restricted_tables_hidden_from_non_admins() {
        let (_d, p, _serial) = pools().await;
        run(&p, "CREATE TABLE \"__auth\"(name TEXT); CREATE TABLE ok_t(a INT)", SqlAccess::Admin, true).await;
        let viewer = list_objects(&p, "core", SqlAccess::Viewer).await.unwrap();
        assert!(viewer.iter().any(|o| o.name == "ok_t") && !viewer.iter().any(|o| o.name == "__auth"));
        let admin = list_objects(&p, "core", SqlAccess::Admin).await.unwrap();
        assert!(admin.iter().any(|o| o.name == "__auth"));
        assert!(table_details(&p, "core", "__auth", SqlAccess::Viewer).await.is_err());
        let d = table_details(&p, "core", "ok_t", SqlAccess::Viewer).await.unwrap();
        assert_eq!(d.columns[0].name, "a");
        // Every run is audited.
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM __kiff_sql_audit").fetch_one(&p.raw_pool_for(DbDomain::Core)).await.unwrap();
        assert!(n >= 1);
    }

    #[tokio::test]
    async fn audit_log_is_append_only_and_records_role() {
        let (_d, p, _serial) = pools().await;
        run(&p, "CREATE TABLE t(a)", SqlAccess::Executor, true).await;
        let _ = run(&p, "SELECT 1", SqlAccess::Viewer, false).await;
        let _ = run(&p, "DELETE FROM t", SqlAccess::Viewer, false).await; // refused, still logged

        for stmt in [
            "DELETE FROM __kiff_sql_audit",
            "UPDATE __kiff_sql_audit SET ok = 1",
            "DROP TABLE __kiff_sql_audit",
            "DROP TRIGGER __kiff_sql_audit_no_delete",
        ] {
            for access in [SqlAccess::Executor, SqlAccess::Admin] {
                let r = run(&p, stmt, access, true).await;
                assert!(r[0].error.as_deref().unwrap().contains("append-only"), "{stmt}: {:?}", r[0].error);
            }
        }
        // Even a direct connection cannot rewrite history: the triggers fire.
        let core = p.raw_pool_for(DbDomain::Core);
        assert!(sqlx::query("DELETE FROM __kiff_sql_audit").execute(&core).await.is_err());
        assert!(sqlx::query("UPDATE __kiff_sql_audit SET sql = 'x'").execute(&core).await.is_err());

        // Reads, writes and refusals are all recorded, with the caller's role.
        let rows: Vec<(String, i64, i64)> = sqlx::query_as("SELECT access, write_mode, ok FROM __kiff_sql_audit ORDER BY id")
            .fetch_all(&core).await.unwrap();
        assert!(rows.len() >= 4, "{:?}", rows);
        assert_eq!(rows[0], ("executor".to_string(), 1, 1)); // CREATE TABLE
        assert_eq!(rows[1], ("viewer".to_string(), 0, 1));   // SELECT 1
        assert_eq!(rows[2], ("viewer".to_string(), 0, 0));   // refused DELETE
        assert!(run(&p, "SELECT COUNT(*) FROM __kiff_sql_audit", SqlAccess::Viewer, false).await[0].error.is_none());
    }

    #[test]
    fn prechecks_enforce_roles_and_blocklist() {
        // Viewer: reads ok, writes refused.
        assert!(precheck("SELECT 1", SqlAccess::Viewer, false).unwrap());
        assert!(precheck("DELETE FROM t", SqlAccess::Viewer, false).is_err());
        assert!(precheck("-- hi\n  with x as (select 1) select * from x", SqlAccess::Viewer, false).unwrap());
        assert!(precheck("PRAGMA table_info(t)", SqlAccess::Viewer, false).is_ok());
        assert!(precheck("PRAGMA user_version = 5", SqlAccess::Viewer, false).is_err());
        // Executor in write mode may write, but never the blocked set.
        assert!(!precheck("UPDATE t SET a=1", SqlAccess::Executor, true).unwrap());
        assert!(precheck("INSERT INTO t VALUES (1) RETURNING a", SqlAccess::Executor, true).unwrap());
        assert!(precheck("ATTACH DATABASE 'x' AS y", SqlAccess::Admin, true).is_err());
        assert!(precheck("VACUUM INTO '/tmp/x'", SqlAccess::Admin, true).is_err());
        assert!(precheck("PRAGMA journal_mode = DELETE", SqlAccess::Admin, true).is_err());
        assert!(precheck("pragma main.wal_checkpoint(TRUNCATE)", SqlAccess::Admin, true).is_err());
        // Secrets: admin only.
        assert!(precheck("SELECT * FROM \"__auth\"", SqlAccess::Viewer, false).is_err());
        assert!(precheck("SELECT * FROM tabSessions", SqlAccess::Executor, true).is_err());
        assert!(precheck("SELECT * FROM \"__auth\"", SqlAccess::Admin, false).is_ok());
    }
}
