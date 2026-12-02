use crate::domain::{DbDomain, sharding_enabled};
use crate::pool::DatabasePool;
use error::{Result, RuntimeError};
use sqlx::{Connection, Row};
use std::path::Path;
use tracing::{info, warn};

/// Migrate an existing single-DB site to per-domain SQLite files.
///
/// When `KIFF_SQLITE_SHARDED=1` is set on a site that previously lived in a
/// single `site.db`, the heavy tables are still in `site.db`. This helper
/// attaches each domain DB, copies the schema and data for tables that belong
/// in that domain, drops the originals from `site.db`, and detaches.
///
/// The site should be offline while this runs. A WAL checkpoint is issued
/// before and after so the resulting files are self-contained.
pub async fn migrate_site_to_sharded(site_path: &Path) -> Result<()> {
    if !sharding_enabled() {
        return Err(RuntimeError::Config(
            "sharding is disabled; set KIFF_SQLITE_SHARDED=1 to migrate".into(),
        ));
    }

    info!("migrating site at {:?} to sharded SQLite", site_path);

    let core_pool = DatabasePool::from_raw(
        DatabasePool::connect_sqlite_domain(site_path, DbDomain::Core).await?,
        DbDomain::Core,
    );

    // Ensure everything is in the main DB file before we start moving tables.
    core_pool
        .execute_sql("PRAGMA wal_checkpoint(RESTART)", vec![])
        .await?;

    let tables = core_pool
        .execute_sql(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
            vec![],
        )
        .await?;

    for mut row in tables {
        let table = row
            .remove("name")
            .and_then(|v| v.as_str().map(String::from))
            .unwrap_or_default();
        if table.is_empty() {
            continue;
        }
        let domain = DbDomain::for_table_assigned(&table);
        if domain == DbDomain::Core {
            continue;
        }

        migrate_table_to_domain(&core_pool, site_path, &table, domain).await?;
    }

    core_pool
        .execute_sql("PRAGMA wal_checkpoint(RESTART)", vec![])
        .await?;

    info!("sharded migration complete for {:?}", site_path);
    Ok(())
}

async fn migrate_table_to_domain(
    core_pool: &DatabasePool,
    site_path: &Path,
    table: &str,
    domain: DbDomain,
) -> Result<()> {
    // Use a single dedicated SQLite connection for the whole ATTACH/copy/drop
    // dance (offline CLI path). Pools can make ATTACH of another WAL-mode file
    // fail with "database is locked" inside a transaction.
    let domain_path = domain.file_path(site_path);
    let mut conn = connect_direct(&domain_path).await?;
    move_table_on_conn(&mut conn, site_path, table, domain).await?;
    drop(conn);
    core_pool
        .execute_sql("PRAGMA wal_checkpoint(RESTART)", vec![])
        .await?;
    Ok(())
}

/// Primary-key shape of a table. `pk` empty means "use rowid".
struct TableShape {
    cols: Vec<String>,
    pk: Vec<String>,
    /// WITHOUT ROWID tables can't be copied in rowid ranges.
    without_rowid: bool,
}

impl TableShape {
    /// SQL expression (as TEXT) uniquely identifying a row, used for the
    /// change log. `prefix` is e.g. `NEW.`, `c.` or empty. Composite keys are
    /// joined with the ASCII unit separator. NULL parts become '' so a trigger
    /// can never fail a writer's statement.
    fn pk_expr(&self, prefix: &str) -> String {
        if self.pk.is_empty() {
            return format!("CAST({}rowid AS TEXT)", prefix);
        }
        self.pk
            .iter()
            .map(|c| format!("IFNULL(CAST({}\"{}\" AS TEXT), '')", prefix, c))
            .collect::<Vec<_>>()
            .join(" || char(31) || ")
    }

    /// Index-friendly equality against bound parameters `?1..?n` (one per key
    /// column). Comparing the bare column lets SQLite use the PK index, which
    /// `CAST(col AS TEXT) = ?` would not.
    fn pk_eq(&self, prefix: &str) -> String {
        if self.pk.is_empty() {
            return format!("{}rowid = ?1", prefix);
        }
        self.pk
            .iter()
            .enumerate()
            .map(|(i, c)| format!("{}\"{}\" = ?{}", prefix, c, i + 1))
            .collect::<Vec<_>>()
            .join(" AND ")
    }

    /// Column-to-column key equality, e.g. `c."name" = "t"."name"`.
    fn pk_join(&self, left: &str, right: &str) -> String {
        if self.pk.is_empty() {
            return format!("{l}rowid = {r}rowid", l = left, r = right);
        }
        self.pk
            .iter()
            .map(|c| format!("{l}\"{c}\" = {r}\"{c}\"", l = left, r = right, c = c))
            .collect::<Vec<_>>()
            .join(" AND ")
    }

    /// Split a logged key back into one value per key column.
    fn split_key<'a>(&self, key: &'a str) -> Vec<&'a str> {
        if self.pk.len() <= 1 {
            vec![key]
        } else {
            key.split('\u{1f}').collect()
        }
    }
}

async fn table_shape(
    conn: &mut sqlx::SqliteConnection,
    table: &str,
    schema: &str,
) -> Result<TableShape> {
    let rows = sqlx::query("SELECT name, pk FROM pragma_table_info(?1, ?2)")
        .bind(table)
        .bind(schema)
        .fetch_all(&mut *conn)
        .await
        .map_err(|e| RuntimeError::Config(format!("table_info {}.{}: {}", schema, table, e)))?;
    let mut cols = Vec::new();
    let mut keyed: Vec<(i64, String)> = Vec::new();
    for r in rows {
        let name: String = r.try_get("name").unwrap_or_default();
        let pk: i64 = r.try_get("pk").unwrap_or(0);
        if pk > 0 {
            keyed.push((pk, name.clone()));
        }
        cols.push(name);
    }
    keyed.sort();
    let mut pk: Vec<String> = keyed.into_iter().map(|(_, n)| n).collect();
    // Doctype tables always identify rows by `name`, even if it was created
    // without an explicit PRIMARY KEY.
    if pk.is_empty() && cols.iter().any(|c| c == "name") {
        pk.push("name".into());
    }
    let sql: Option<String> = sqlx::query_scalar(&format!(
        "SELECT sql FROM {}.sqlite_master WHERE type = 'table' AND name = ?",
        schema
    ))
    .bind(table)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|e| RuntimeError::Config(format!("read schema {}.{}: {}", schema, table, e)))?;
    let without_rowid = sql
        .map(|s| s.to_uppercase().replace(char::is_whitespace, " ").contains("WITHOUT ROWID"))
        .unwrap_or(false);
    Ok(TableShape { cols, pk, without_rowid })
}

/// Rows copied per transaction. Small chunks keep every write lock short so
/// other traffic is never starved while a big table moves.
fn chunk_rows() -> i64 {
    std::env::var("KIFF_MOVE_CHUNK_ROWS")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|n: &i64| *n > 0)
        .unwrap_or(20_000)
}

/// Create the bookkeeping tables.
///
/// The change log and move state live in `site.db` (attached as `core_db`)
/// because core writers' triggers write to them. The key snapshot and the
/// copy-progress marker live in the *domain* file (`main`) so that recording
/// hundreds of thousands of keys never takes the `site.db` write lock.
async fn ensure_tracking_tables(conn: &mut sqlx::SqliteConnection) -> Result<()> {
    for sql in [
        "CREATE TABLE IF NOT EXISTS core_db.__kiff_table_moves (
            table_name TEXT PRIMARY KEY,
            domain TEXT NOT NULL,
            status TEXT NOT NULL,
            started_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            finished_at TEXT
        )",
        "CREATE TABLE IF NOT EXISTS core_db.__kiff_move_log (
            seq INTEGER PRIMARY KEY AUTOINCREMENT,
            table_name TEXT NOT NULL,
            pk TEXT NOT NULL
        )",
        "CREATE INDEX IF NOT EXISTS core_db.__kiff_move_log_tbl ON __kiff_move_log(table_name, seq)",
        // Keys of rows copied from core. At cutover, any of these no longer in
        // core were removed without a DELETE trigger firing (e.g. by an
        // INSERT OR REPLACE conflict) and must go from the domain copy too.
        "CREATE TABLE IF NOT EXISTS main.__kiff_move_seen (
            table_name TEXT NOT NULL,
            pk TEXT NOT NULL,
            PRIMARY KEY (table_name, pk)
        ) WITHOUT ROWID",
        // Resume point of the chunked copy.
        "CREATE TABLE IF NOT EXISTS main.__kiff_move_state (
            table_name TEXT PRIMARY KEY,
            last_rowid INTEGER NOT NULL
        )",
    ] {
        sqlx::query(sql)
            .execute(&mut *conn)
            .await
            .map_err(|e| RuntimeError::Config(format!("create move tracking tables: {}", e)))?;
    }
    Ok(())
}

/// Install triggers on the core table that log the key of every changed row.
/// They stay until the table is dropped by the final cutover, so a move that
/// fails or is interrupted keeps accumulating changes.
async fn install_tracking_triggers(
    conn: &mut sqlx::SqliteConnection,
    table: &str,
    shape: &TableShape,
) -> Result<()> {
    let log = |row: &str| {
        format!(
            "INSERT INTO __kiff_move_log(table_name, pk) VALUES ('{}', {});",
            table.replace('\'', "''"),
            shape.pk_expr(row)
        )
    };
    let trigs = [
        ("i", "AFTER INSERT", log("NEW.")),
        ("u", "AFTER UPDATE", format!("{} {}", log("OLD."), log("NEW."))),
        ("d", "AFTER DELETE", log("OLD.")),
    ];
    for (suffix, when, body) in trigs {
        let sql = format!(
            "CREATE TRIGGER IF NOT EXISTS core_db.\"__kiff_mv_{t}_{s}\" {w} ON \"{t}\" BEGIN {b} END",
            t = table,
            s = suffix,
            w = when,
            b = body
        );
        sqlx::query(&sql)
            .execute(&mut *conn)
            .await
            .map_err(|e| RuntimeError::Config(format!("install tracking trigger on {}: {}", table, e)))?;
    }
    Ok(())
}

/// SQL fragments shared by the bulk copy and per-row replay.
struct CopyPlan {
    table: String,
    shape: TableShape,
    /// Quoted, comma-separated columns present in both copies.
    cols: String,
    /// Extra WHERE clause making a *newer* domain row win over core's copy.
    keep_newer: String,
}

impl CopyPlan {
    fn upsert_sql(&self, filter: &str) -> String {
        format!(
            "INSERT OR REPLACE INTO main.\"{t}\" ({c}) SELECT {c} FROM core_db.\"{t}\" c WHERE 1=1{f}{k}",
            t = self.table,
            c = self.cols,
            f = filter,
            k = self.keep_newer
        )
    }
}

async fn build_plan(conn: &mut sqlx::SqliteConnection, table: &str) -> Result<CopyPlan> {
    let core = table_shape(conn, table, "core_db").await?;
    let dom = table_shape(conn, table, "main").await?;
    let mut common: Vec<String> = core
        .cols
        .iter()
        .filter(|c| dom.cols.contains(c))
        .map(|c| format!("\"{}\"", c))
        .collect();
    // Preserve rowids for key-less tables so rows keep their identity.
    if core.pk.is_empty() {
        common.insert(0, "rowid".to_string());
    }
    let has_mod = core.cols.iter().any(|c| c == "modified") && dom.cols.iter().any(|c| c == "modified");
    let keep_newer = if has_mod {
        format!(
            " AND NOT EXISTS (SELECT 1 FROM main.\"{t}\" d WHERE {j} AND d.modified > c.modified)",
            t = table,
            j = core.pk_join("d.", "c.")
        )
    } else {
        String::new()
    };
    Ok(CopyPlan { table: table.to_string(), shape: core, cols: common.join(", "), keep_newer })
}

/// Copy core's rows into the domain table in rowid-range chunks, each in its
/// own short transaction. Progress is saved after every chunk, so a retry
/// resumes where the last attempt stopped instead of starting over. Rows
/// changed behind the cursor, or after the copy, are handled by the change log.
async fn copy_in_chunks(conn: &mut sqlx::SqliteConnection, plan: &CopyPlan) -> Result<()> {
    let table = plan.table.as_str();
    let wrap = |e: sqlx::Error, what: &str| RuntimeError::Config(format!("{} {}: {}", what, table, e));

    if plan.shape.without_rowid {
        // No rowid to range over: single pass.
        sqlx::query(&format!(
            "INSERT OR IGNORE INTO main.__kiff_move_seen(table_name, pk) SELECT ?1, {} FROM core_db.\"{}\" c",
            plan.shape.pk_expr("c."),
            table
        ))
        .bind(table)
        .execute(&mut *conn)
        .await
        .map_err(|e| wrap(e, "snapshot keys of"))?;
        sqlx::query(&plan.upsert_sql(""))
            .execute(&mut *conn)
            .await
            .map_err(|e| wrap(e, "copy data for"))?;
        return Ok(());
    }

    let chunk = chunk_rows();
    let mut last: i64 = sqlx::query_scalar("SELECT last_rowid FROM main.__kiff_move_state WHERE table_name = ?")
        .bind(table)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| wrap(e, "read copy progress of"))?
        .unwrap_or(i64::MIN);
    if last != i64::MIN {
        info!("resuming copy of {} after rowid {}", table, last);
    }

    let seen_sql = format!(
        "INSERT OR IGNORE INTO main.__kiff_move_seen(table_name, pk) \
         SELECT ?1, {} FROM core_db.\"{}\" c WHERE c.rowid > ?2 AND c.rowid <= ?3",
        plan.shape.pk_expr("c."),
        table
    );
    let copy_sql = plan.upsert_sql(" AND c.rowid > ?1 AND c.rowid <= ?2");
    let hi_sql = format!(
        "SELECT MAX(rowid) FROM (SELECT rowid FROM core_db.\"{}\" WHERE rowid > ?1 ORDER BY rowid LIMIT ?2)",
        table
    );

    let mut copied: i64 = 0;
    loop {
        let hi: Option<i64> = sqlx::query_scalar(&hi_sql)
            .bind(last)
            .bind(chunk)
            .fetch_one(&mut *conn)
            .await
            .map_err(|e| wrap(e, "find next chunk of"))?;
        let Some(hi) = hi else { break };

        sqlx::query("SAVEPOINT kiff_chunk").execute(&mut *conn).await.map_err(|e| wrap(e, "begin chunk of"))?;
        let r: Result<()> = async {
            sqlx::query(&seen_sql)
                .bind(table).bind(last).bind(hi)
                .execute(&mut *conn).await.map_err(|e| wrap(e, "snapshot keys of"))?;
            sqlx::query(&copy_sql)
                .bind(last).bind(hi)
                .execute(&mut *conn).await.map_err(|e| wrap(e, "copy chunk of"))?;
            sqlx::query(
                "INSERT INTO main.__kiff_move_state(table_name, last_rowid) VALUES (?1, ?2) \
                 ON CONFLICT(table_name) DO UPDATE SET last_rowid = ?2",
            )
            .bind(table).bind(hi)
            .execute(&mut *conn).await.map_err(|e| wrap(e, "save copy progress of"))?;
            Ok(())
        }
        .await;
        match r {
            Ok(()) => {
                sqlx::query("RELEASE kiff_chunk").execute(&mut *conn).await.map_err(|e| wrap(e, "commit chunk of"))?;
            }
            Err(e) => {
                let _ = sqlx::query("ROLLBACK TO kiff_chunk").execute(&mut *conn).await;
                let _ = sqlx::query("RELEASE kiff_chunk").execute(&mut *conn).await;
                return Err(e);
            }
        }
        last = hi;
        copied += chunk;
        if copied % (chunk * 10).max(100_000) < chunk {
            info!("copying {}: ~{} rows so far", table, copied);
        }
        // Let other tasks (and the OS) breathe between chunks.
        tokio::task::yield_now().await;
    }
    Ok(())
}

/// Apply every logged change after `*last_seq` to the domain copy: re-copy the
/// row from core if it still exists there, else delete it from the domain.
/// Idempotent, so replaying entries already covered by the bulk copy is safe.
/// All lookups use the key columns directly so they hit the PK index, and
/// work is batched in savepoints. Returns the number of distinct rows applied.
async fn replay_log(
    conn: &mut sqlx::SqliteConnection,
    plan: &CopyPlan,
    last_seq: &mut i64,
) -> Result<usize> {
    let rows = sqlx::query(
        "SELECT pk, MAX(seq) AS seq FROM core_db.__kiff_move_log \
         WHERE table_name = ?1 AND seq > ?2 GROUP BY pk ORDER BY MAX(seq)",
    )
    .bind(&plan.table)
    .bind(*last_seq)
    .fetch_all(&mut *conn)
    .await
    .map_err(|e| RuntimeError::Config(format!("read move log for {}: {}", plan.table, e)))?;

    let exists_sql = format!(
        "SELECT COUNT(*) FROM core_db.\"{t}\" c WHERE {k}",
        t = plan.table,
        k = plan.shape.pk_eq("c.")
    );
    let upsert_sql = plan.upsert_sql(&format!(" AND {}", plan.shape.pk_eq("c.")));
    let delete_sql = format!(
        "DELETE FROM main.\"{t}\" WHERE {k}",
        t = plan.table,
        k = plan.shape.pk_eq("")
    );
    let err = |e: sqlx::Error, what: &str| RuntimeError::Config(format!("{} {}: {}", what, plan.table, e));

    let mut applied = 0usize;
    for batch in rows.chunks(1000) {
        sqlx::query("SAVEPOINT kiff_replay").execute(&mut *conn).await.map_err(|e| err(e, "begin replay of"))?;
        let r: Result<()> = async {
            for r in batch {
                let key: String = r.try_get("pk").unwrap_or_default();
                let parts = plan.shape.split_key(&key);
                let mut exists_q = sqlx::query_scalar::<_, i64>(&exists_sql);
                for p in &parts {
                    exists_q = exists_q.bind(*p);
                }
                let exists = exists_q.fetch_one(&mut *conn).await.map_err(|e| err(e, "replay check"))?;
                let sql = if exists > 0 { &upsert_sql } else { &delete_sql };
                let mut q = sqlx::query(sql);
                for p in &parts {
                    q = q.bind(*p);
                }
                q.execute(&mut *conn).await.map_err(|e| err(e, "replay apply"))?;
            }
            Ok(())
        }
        .await;
        match r {
            Ok(()) => {
                sqlx::query("RELEASE kiff_replay").execute(&mut *conn).await.map_err(|e| err(e, "commit replay of"))?;
            }
            Err(e) => {
                let _ = sqlx::query("ROLLBACK TO kiff_replay").execute(&mut *conn).await;
                let _ = sqlx::query("RELEASE kiff_replay").execute(&mut *conn).await;
                return Err(e);
            }
        }
        for r in batch {
            let seq: i64 = r.try_get("seq").unwrap_or(0);
            if seq > *last_seq {
                *last_seq = seq;
            }
        }
        applied += batch.len();
    }
    Ok(applied)
}

/// Move one table from `site.db` into `domain`'s file using a connection that
/// is already open on the domain database.
///
/// Change tracking: triggers on the core table log every modified row from
/// before the first byte is copied until the table is dropped. The move is:
///  1. install tracking, record `pending` in `__kiff_table_moves`;
///  2. create/merge the table in the domain, copying in resumable rowid chunks
///     (rows only in the domain are kept; when both sides have a row, the
///     newer `modified` wins, else core);
///  3. replay logged changes until the log is drained (writers keep running);
///  4. under one short write lock on both files, replay the tail, remove
///     copied rows that vanished from core without a trigger, drop the core
///     table, clear its tracking and mark the move `done`.
///
/// If any step fails the table stays in core with tracking still active and
/// the move is retried on the next sync, so no change is lost.
async fn move_table_on_conn(
    conn: &mut sqlx::SqliteConnection,
    site_path: &Path,
    table: &str,
    domain: DbDomain,
) -> Result<()> {
    let db_url = domain.file_path(site_path).to_string_lossy().to_string();
    let q = |e: sqlx::Error, what: &str| RuntimeError::Config(format!("{} {}: {}", what, table, e));
    let started = std::time::Instant::now();

    // Detach first in case a previous interrupted run left it attached.
    let _ = sqlx::query("DETACH DATABASE core_db").execute(&mut *conn).await;
    let core_path = DbDomain::Core.file_path(site_path);
    sqlx::query(&format!("ATTACH DATABASE '{}' AS core_db", core_path.display()))
        .execute(&mut *conn)
        .await
        .map_err(|e| q(e, "attach site.db for"))?;

    ensure_tracking_tables(conn).await?;
    let core_shape = table_shape(conn, table, "core_db").await?;
    install_tracking_triggers(conn, table, &core_shape).await?;
    sqlx::query(
        "INSERT INTO core_db.__kiff_table_moves(table_name, domain, status) VALUES (?1, ?2, 'pending') \
         ON CONFLICT(table_name) DO UPDATE SET domain = ?2, status = 'pending', finished_at = NULL",
    )
    .bind(table)
    .bind(format!("{:?}", domain))
    .execute(&mut *conn)
    .await
    .map_err(|e| q(e, "record move state for"))?;

    // Create the table in the domain from core's definition if it isn't there.
    let exists: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM main.sqlite_master WHERE type = 'table' AND name = ?",
    )
    .bind(table)
    .fetch_one(&mut *conn)
    .await
    .map_err(|e| q(e, "check existing"))?;
    if exists == 0 {
        let create_sql: String = sqlx::query_scalar(
            "SELECT sql FROM core_db.sqlite_master WHERE type = 'table' AND name = ?",
        )
        .bind(table)
        .fetch_one(&mut *conn)
        .await
        .map_err(|e| q(e, "read create sql for"))?;
        sqlx::query(&create_sql)
            .execute(&mut *conn)
            .await
            .map_err(|e| q(e, "create in domain db"))?;
    } else {
        info!("table {} already exists in {:?}; merging", table, domain);
    }

    // Chunked, resumable copy / merge. Writers keep using core meanwhile.
    let plan = build_plan(conn, table).await?;
    copy_in_chunks(conn, &plan).await?;

    // Indexes (idempotent). Created after the bulk load, which is much faster
    // than maintaining them row by row.
    let index_rows = sqlx::query(
        "SELECT name, sql FROM core_db.sqlite_master WHERE type = 'index' AND tbl_name = ? AND sql IS NOT NULL",
    )
    .bind(table)
    .fetch_all(&mut *conn)
    .await
    .map_err(|e| q(e, "read indexes for"))?;
    for r in index_rows {
        let sql: String = r.try_get("sql").unwrap_or_default();
        let sql = sql
            .replacen("CREATE UNIQUE INDEX ", "CREATE UNIQUE INDEX IF NOT EXISTS ", 1)
            .replacen("CREATE INDEX ", "CREATE INDEX IF NOT EXISTS ", 1);
        sqlx::query(&sql)
            .execute(&mut *conn)
            .await
            .map_err(|e| q(e, "create index for"))?;
    }

    // Drain changes made while copying, so the locked tail below stays tiny.
    let mut last_seq = 0i64;
    for _ in 0..50 {
        if replay_log(conn, &plan, &mut last_seq).await? == 0 {
            break;
        }
    }

    // Cutover under a write lock on both files.
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut *conn)
        .await
        .map_err(|e| q(e, "lock for cutover of"))?;
    let lock_started = std::time::Instant::now();
    let cut: Result<()> = async {
        replay_log(conn, &plan, &mut last_seq).await?;
        // Rows copied from core that core no longer has (removed without a
        // DELETE trigger, e.g. by an INSERT OR REPLACE conflict). Uses key
        // lookups on core's index, not a scan.
        sqlx::query(&format!(
            "DELETE FROM main.\"{t}\" WHERE {k} IN \
               (SELECT pk FROM main.__kiff_move_seen WHERE table_name = ?1) \
             AND NOT EXISTS (SELECT 1 FROM core_db.\"{t}\" c WHERE {j})",
            t = table,
            k = plan.shape.pk_expr(""),
            j = plan.shape.pk_join("c.", &format!("\"{}\".", table))
        ))
        .bind(table)
        .execute(&mut *conn)
        .await
        .map_err(|e| q(e, "reconcile removed rows of"))?;
        sqlx::query(&format!("DROP TABLE core_db.\"{}\"", table))
            .execute(&mut *conn)
            .await
            .map_err(|e| q(e, "drop from site.db"))?;
        sqlx::query("DELETE FROM core_db.__kiff_move_log WHERE table_name = ?")
            .bind(table)
            .execute(&mut *conn)
            .await
            .map_err(|e| q(e, "clear move log for"))?;
        for tbl in ["__kiff_move_seen", "__kiff_move_state"] {
            sqlx::query(&format!("DELETE FROM main.{} WHERE table_name = ?", tbl))
                .bind(table)
                .execute(&mut *conn)
                .await
                .map_err(|e| q(e, "clear move state for"))?;
        }
        sqlx::query(
            "UPDATE core_db.__kiff_table_moves SET status = 'done', finished_at = CURRENT_TIMESTAMP WHERE table_name = ?",
        )
        .bind(table)
        .execute(&mut *conn)
        .await
        .map_err(|e| q(e, "mark move done for"))?;
        Ok(())
    }
    .await;
    match cut {
        Ok(()) => {
            sqlx::query("COMMIT").execute(&mut *conn).await.map_err(|e| q(e, "commit cutover of"))?;
        }
        Err(e) => {
            let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
            return Err(e);
        }
    }
    let locked_ms = lock_started.elapsed().as_millis();

    let _ = sqlx::query("DETACH DATABASE core_db").execute(&mut *conn).await;
    sqlx::query("PRAGMA wal_checkpoint(RESTART)")
        .execute(&mut *conn)
        .await
        .map_err(|e| q(e, "checkpoint domain"))?;

    info!(
        "moved table {} to {:?} ({}) in {} ms (writers blocked {} ms)",
        table, domain, db_url, started.elapsed().as_millis(), locked_ms
    );
    Ok(())
}

/// Online move: relocate every table in `site.db` whose assigned domain is not
/// core into that domain's file, tracking changes until each move completes.
/// Safe to call on every startup/sync.
///
/// While a table is pending it routes to core (see `mark_move_pending`); a
/// failed move is logged, stays pending with its triggers active, and is
/// retried on the next call — it never aborts the sync or loses changes.
///
/// Uses a connection borrowed from the domain pool (pool connections are never
/// recycled), so no extra connection is opened or closed on the live WAL files.
pub async fn move_misplaced_tables(pools: &std::sync::Arc<crate::domain_pools::DomainPools>) -> Result<()> {
    if !sharding_enabled() {
        return Ok(());
    }
    let Some(site_path) = pools.site_path().map(|p| p.to_path_buf()) else {
        return Ok(());
    };
    pools.ensure_all_domains().await?;

    let core = pools.core();

    // Moves interrupted by a previous run keep routing to core until finished.
    if let Ok(rows) = core
        .execute_sql(
            "SELECT table_name FROM __kiff_table_moves WHERE status <> 'done'",
            vec![],
        )
        .await
    {
        for mut r in rows {
            if let Some(t) = r.remove("table_name").and_then(|v| v.as_str().map(String::from)) {
                crate::domain::mark_move_pending(&t);
            }
        }
    }

    let rows = core
        .execute_sql(
            "SELECT name FROM sqlite_master WHERE type = 'table' \
             AND name NOT LIKE 'sqlite_%' AND name NOT LIKE '\\_\\_%' ESCAPE '\\'",
            vec![],
        )
        .await?;

    for mut row in rows {
        let table = row
            .remove("name")
            .and_then(|v| v.as_str().map(String::from))
            .unwrap_or_default();
        if table.is_empty() {
            continue;
        }
        let domain = DbDomain::for_table_assigned(&table);
        if domain == DbDomain::Core || !pools.has_own_pool(domain) {
            continue;
        }
        // Route to core (where the data is) until the move completes.
        crate::domain::mark_move_pending(&table);

        let pool = pools.pool_for(domain);
        let res = async {
            let mut conn = pool
                .raw_pool()
                .acquire()
                .await
                .map_err(|e| RuntimeError::Config(format!("acquire {:?} pool: {}", domain, e)))?;
            let r = move_table_on_conn(&mut conn, &site_path, &table, domain).await;
            // Never leave core attached on a pooled connection.
            let _ = sqlx::query("DETACH DATABASE core_db").execute(&mut *conn).await;
            r
        }
        .await;
        match res {
            Ok(()) => crate::domain::clear_move_pending(&table),
            Err(e) => warn!(
                table = %table, domain = ?domain,
                "move failed ({}); table stays in site.db with change tracking active and will be retried", e
            ),
        }
    }
    Ok(())
}

async fn connect_direct(path: &Path) -> Result<sqlx::SqliteConnection> {
    use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqliteSynchronous};
    use std::str::FromStr;

    let opts = SqliteConnectOptions::from_str(&format!(
        "sqlite:{}?mode=rwc",
        path.to_string_lossy()
    ))
    .map_err(|e| RuntimeError::Config(format!("invalid sqlite url: {}", e)))?
    .journal_mode(SqliteJournalMode::Wal)
    .synchronous(SqliteSynchronous::Normal)
    .busy_timeout(std::time::Duration::from_secs(30));

    sqlx::SqliteConnection::connect_with(&opts)
        .await
        .map_err(|e| RuntimeError::Config(format!("connect direct to {:?}: {}", path, e)))
}
