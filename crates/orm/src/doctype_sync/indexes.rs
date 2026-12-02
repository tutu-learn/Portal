//! DocType-driven database indexes.
//!
//! Indexing is a *setting* on the DocType, not hand-written SQL:
//!
//! * **Field level** — `search_index` (plain index) and `unique` (unique
//!   index) on a DocField.
//! * **DocType level** — `index_link_fields` (index every Link field) and
//!   `db_indexes` (composite indexes), e.g.
//!   `[["status", "creation"], {"fields": ["customer", "code"], "unique": true}]`.
//!
//! Each setting can come from the DocType JSON **or** from a Property Setter
//! row (same mechanism Customize Form uses), and a Property Setter wins. So an
//! admin can switch indexing on or off for any doctype — including standard
//! ones — without touching the app's JSON, then call
//! [`reconcile_doctype_indexes`] (or restart) to apply it.
//!
//! **Child tables** always get a composite index on
//! `(parent, parentfield, parenttype, idx)` — exactly what loading a
//! document's rows filters and sorts by.
//!
//! **Large tables** (over `KIFF_INDEX_DEFER_ROWS` rows, default 200000) are not
//! indexed during the startup sync: building an index takes the write lock for
//! about a second per 500k rows. They are queued and built by
//! [`run_deferred_indexes`] once the server is up.
//!
//! The framework only ever drops indexes it created itself: those are named
//! `kix_<table>__<columns>[__u]`. Indexes made by hand, by migrations, or by
//! `FRAMEWORK_TABLE_INDEXES` are left alone.

use crate::doctype_sync::data_tables::data_table_name;
use crate::pool::DatabasePool;
use error::Result;
use serde_json::Value;
use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use tracing::{info, warn};

/// What a reconcile pass did for one DocType.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct IndexReport {
    pub created: Vec<String>,
    pub dropped: Vec<String>,
    /// Indexes that could not be built, with the reason (typically a UNIQUE
    /// index over rows that already contain duplicates).
    pub failed: Vec<(String, String)>,
    /// Indexes postponed because the table is large (see module docs).
    pub deferred: Vec<String>,
}

/// (site directory, doctype) pairs whose big-table indexes were postponed.
fn deferred() -> &'static Mutex<HashSet<(PathBuf, String)>> {
    static D: OnceLock<Mutex<HashSet<(PathBuf, String)>>> = OnceLock::new();
    D.get_or_init(Default::default)
}

fn defer_threshold() -> i64 {
    std::env::var("KIFF_INDEX_DEFER_ROWS").ok().and_then(|v| v.parse().ok()).unwrap_or(200_000)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct IndexSpec {
    cols: Vec<String>,
    unique: bool,
}

impl IndexSpec {
    fn name(&self, table: &str) -> String {
        format!(
            "kix_{}__{}{}",
            table,
            self.cols.join("_"),
            if self.unique { "__u" } else { "" }
        )
    }
}

fn truthy(v: &str) -> bool {
    matches!(v.trim().to_lowercase().as_str(), "1" | "true" | "yes" | "on")
}

fn as_flag(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_i64().unwrap_or(0) != 0,
        Value::String(s) => truthy(s),
        _ => false,
    }
}

fn quote(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

/// Parse a `db_indexes` setting. Accepts a JSON array whose items are either
/// a list of column names, a comma-separated string, or
/// `{"fields": [...], "unique": bool}`.
fn parse_db_indexes(raw: &str) -> Vec<IndexSpec> {
    let raw = raw.trim();
    if raw.is_empty() {
        return vec![];
    }
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(raw) else {
        warn!("ignoring db_indexes: not a JSON array: {}", raw);
        return vec![];
    };
    let cols_of = |v: &Value| -> Vec<String> {
        match v {
            Value::Array(a) => a.iter().filter_map(|c| c.as_str()).map(|c| c.trim().to_string()).collect(),
            Value::String(s) => s.split(',').map(|c| c.trim().to_string()).collect(),
            _ => vec![],
        }
    };
    items
        .iter()
        .filter_map(|item| {
            let (cols, unique) = match item {
                Value::Object(o) => (
                    cols_of(o.get("fields").or_else(|| o.get("columns")).unwrap_or(&Value::Null)),
                    o.get("unique").map(as_flag).unwrap_or(false),
                ),
                other => (cols_of(other), false),
            };
            let cols: Vec<String> = cols.into_iter().filter(|c| !c.is_empty()).collect();
            (!cols.is_empty()).then_some(IndexSpec { cols, unique })
        })
        .collect()
}

fn row_str(row: &std::collections::HashMap<String, Value>, key: &str) -> String {
    match row.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => (*b as i32).to_string(),
        _ => String::new(),
    }
}

/// Work out the indexes a DocType should have and make the table match:
/// create the missing ones, drop framework-created ones that were switched
/// off. Idempotent and cheap when nothing changed.
pub async fn reconcile_doctype_indexes(pool: &DatabasePool, doctype: &str) -> Result<IndexReport> {
    reconcile(pool, doctype, false).await
}

/// Startup variant: postpones index builds on large tables (see module docs).
pub(crate) async fn reconcile_for_sync(pool: &DatabasePool, doctype: &str) -> Result<IndexReport> {
    reconcile(pool, doctype, true).await
}

/// Build every index postponed by the startup sync for this site. Call once
/// the server is running; safe to call again (no-op when nothing is queued).
pub async fn run_deferred_indexes(pools: &std::sync::Arc<crate::domain_pools::DomainPools>) {
    let Some(site) = pools.site_path().map(|p| p.to_path_buf()) else { return };
    let todo: Vec<String> = {
        let mut set = deferred().lock().unwrap();
        let mine: Vec<String> = set.iter().filter(|(s, _)| *s == site).map(|(_, d)| d.clone()).collect();
        set.retain(|(s, _)| *s != site);
        mine
    };
    if todo.is_empty() {
        return;
    }
    info!("building {} deferred index set(s) in the background", todo.len());
    let core = pools.core();
    for doctype in todo {
        let started = std::time::Instant::now();
        match reconcile(&core, &doctype, false).await {
            Ok(r) => info!(
                "{}: built {} deferred index(es) in {} ms",
                doctype, r.created.len(), started.elapsed().as_millis()
            ),
            Err(e) => warn!("{}: deferred index build failed: {}", doctype, e),
        }
        tokio::task::yield_now().await;
    }
}

async fn reconcile(pool: &DatabasePool, doctype: &str, defer_large: bool) -> Result<IndexReport> {
    let table = data_table_name(doctype);
    let dpool = pool.for_doctype(doctype);
    let mut report = IndexReport::default();

    // Real columns: layout fields (Section Break, ...) have none, and a flag
    // on a missing column must not break the sync.
    let existing_cols: HashSet<String> = dpool
        .execute_sql(&format!("PRAGMA table_info({})", quote(&table)), vec![])
        .await?
        .iter()
        .map(|r| row_str(r, "name"))
        .collect();
    if existing_cols.is_empty() {
        return Ok(report); // no table (virtual doctype, or not created yet)
    }

    // ---- gather settings: DocType metadata, then Property Setters on top ----
    let mut index_links = false;
    let mut db_indexes_raw = String::new();
    let mut is_child = false;
    if let Ok(rows) = pool
        .execute_sql(
            r#"SELECT index_link_fields, db_indexes, istable FROM "doctype" WHERE name = ?"#,
            vec![Value::String(doctype.into())],
        )
        .await
    {
        if let Some(r) = rows.first() {
            index_links = truthy(&row_str(r, "index_link_fields"));
            db_indexes_raw = row_str(r, "db_indexes");
            is_child = truthy(&row_str(r, "istable"));
        }
    }

    let mut field_over: std::collections::HashMap<(String, String), bool> = Default::default();
    let has_ps = pool
        .execute_sql(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'property_setter'",
            vec![],
        )
        .await
        .map(|r| !r.is_empty())
        .unwrap_or(false);
    if has_ps {
        if let Ok(rows) = pool
            .execute_sql(
                r#"SELECT field_name, property, value FROM "property_setter"
                   WHERE doc_type = ? AND property IN ('search_index', 'unique', 'index_link_fields', 'db_indexes')"#,
                vec![Value::String(doctype.into())],
            )
            .await
        {
            for r in rows {
                let (field, prop, value) = (row_str(&r, "field_name"), row_str(&r, "property"), row_str(&r, "value"));
                match (field.is_empty(), prop.as_str()) {
                    (true, "index_link_fields") => index_links = truthy(&value),
                    (true, "db_indexes") => db_indexes_raw = value,
                    (false, "search_index") | (false, "unique") => {
                        field_over.insert((field, prop), truthy(&value));
                    }
                    _ => {}
                }
            }
        }
    }

    // ---- desired set ----
    let mut desired: BTreeSet<IndexSpec> = BTreeSet::new();
    let fields = pool
        .execute_sql(
            r#"SELECT fieldname, fieldtype, search_index, "unique" FROM "docfield" WHERE parent = ?"#,
            vec![Value::String(doctype.into())],
        )
        .await?;
    for f in &fields {
        let (name, ftype) = (row_str(f, "fieldname"), row_str(f, "fieldtype"));
        if name.is_empty() || name == "name" || !existing_cols.contains(&name) {
            continue;
        }
        let flag = |prop: &str, col: &str| {
            field_over
                .get(&(name.clone(), prop.to_string()))
                .copied()
                .unwrap_or_else(|| truthy(&row_str(f, col)))
        };
        let (unique, search) = (flag("unique", "unique"), flag("search_index", "search_index"));
        if unique {
            desired.insert(IndexSpec { cols: vec![name.clone()], unique: true });
        } else if search || (index_links && ftype == "Link") {
            desired.insert(IndexSpec { cols: vec![name.clone()], unique: false });
        }
    }
    if is_child {
        let cols: Vec<String> = ["parent", "parentfield", "parenttype", "idx"].iter().map(|c| c.to_string()).collect();
        if cols.iter().all(|c| existing_cols.contains(c)) {
            desired.insert(IndexSpec { cols, unique: false });
        }
    }
    for spec in parse_db_indexes(&db_indexes_raw) {
        if let Some(bad) = spec.cols.iter().find(|c| !existing_cols.contains(*c)) {
            warn!("{}: db_indexes names unknown column '{}'; index skipped", doctype, bad);
            continue;
        }
        if spec.cols.len() == 1 && spec.cols[0] == "name" {
            continue; // the primary key already covers it
        }
        desired.insert(spec);
    }

    // ---- reconcile against what the framework created before ----
    let present: HashSet<String> = dpool
        .execute_sql(
            r#"SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = ? AND name LIKE 'kix\_%' ESCAPE '\'"#,
            vec![Value::String(table.clone())],
        )
        .await?
        .iter()
        .map(|r| row_str(r, "name"))
        .collect();
    let wanted: HashSet<String> = desired.iter().map(|s| s.name(&table)).collect();

    for stale in present.difference(&wanted) {
        match dpool.execute_sql(&format!("DROP INDEX IF EXISTS {}", quote(stale)), vec![]).await {
            Ok(_) => report.dropped.push(stale.clone()),
            Err(e) => report.failed.push((stale.clone(), e.to_string())),
        }
    }
    // Only look at table size when there is something to build.
    let missing = desired.iter().any(|s| !present.contains(&s.name(&table)));
    let postpone = if defer_large && missing {
        // MAX(rowid) is O(log n); a COUNT(*) would scan.
        let max_rowid: i64 = sqlx::query_scalar::<_, Option<i64>>(&format!("SELECT MAX(rowid) FROM {}", quote(&table)))
            .fetch_one(&dpool.raw_pool())
            .await
            .ok()
            .flatten()
            .unwrap_or(0);
        max_rowid > defer_threshold()
    } else {
        false
    };
    for spec in &desired {
        let name = spec.name(&table);
        if present.contains(&name) {
            continue;
        }
        if postpone {
            report.deferred.push(name);
            continue;
        }
        let sql = format!(
            "CREATE {}INDEX IF NOT EXISTS {} ON {}({})",
            if spec.unique { "UNIQUE " } else { "" },
            quote(&name),
            quote(&table),
            spec.cols.iter().map(|c| quote(c)).collect::<Vec<_>>().join(", ")
        );
        match dpool.execute_sql(&sql, vec![]).await {
            Ok(_) => report.created.push(name),
            Err(e) => {
                warn!("{}: could not build index {}: {}", doctype, name, e);
                report.failed.push((name, e.to_string()));
            }
        }
    }

    if !report.deferred.is_empty() {
        if let Some(site) = pool.domain_pools().site_path() {
            deferred().lock().unwrap().insert((site.to_path_buf(), doctype.to_string()));
            info!("{}: {} index(es) on a large table deferred until after startup", doctype, report.deferred.len());
        }
    }
    if !report.created.is_empty() || !report.dropped.is_empty() {
        info!(
            "{}: indexes +{} -{}",
            doctype,
            report.created.len(),
            report.dropped.len()
        );
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::doctype_sync::{sync_all, DoctypeFixture};
    use crate::test_support::{serial, EnvVar};
    use serde_json::json;

    fn fixture(extra: Value) -> DoctypeFixture {
        let mut dt = json!({
            "name": "Idx Order", "module": "Test", "autoname": "hash", "doctype": "DocType",
            "fields": [
                {"fieldname": "status",   "fieldtype": "Data",  "search_index": 1},
                {"fieldname": "code",     "fieldtype": "Data",  "unique": 1},
                {"fieldname": "customer", "fieldtype": "Link",  "options": "User"},
                {"fieldname": "notes",    "fieldtype": "Data"},
                {"fieldname": "sec",      "fieldtype": "Section Break", "search_index": 1}
            ],
            "permissions": []
        });
        for (k, v) in extra.as_object().unwrap() {
            dt[k] = v.clone();
        }
        DoctypeFixture::new("Test", "Idx Order", dt.to_string())
    }

    async fn kix(pool: &DatabasePool) -> Vec<String> {
        let mut v: Vec<String> = pool
            .execute_sql("SELECT name FROM sqlite_master WHERE type='index' AND tbl_name='idx_order' AND name LIKE 'kix%'", vec![])
            .await.unwrap().iter().map(|r| row_str(r, "name")).collect();
        v.sort();
        v
    }

    async fn sync(pool: &DatabasePool, extra: Value) {
        sync_all(pool, vec![fixture(extra)], vec![], vec![], vec![], vec![]).await.unwrap();
    }

    #[tokio::test]
    async fn doctype_settings_create_and_remove_indexes() {
        let _serial = serial().await;
        let dir = tempfile::tempdir().unwrap();
        let pool = DatabasePool::connect_sqlite(dir.path().join("t.db").to_str().unwrap()).await.unwrap();
        // Same bootstrap as runtime startup: framework tables first.
        crate::migrations::Migrator::run(&pool.domain_pools()).await.unwrap();

        // 1. Field flags only: search_index + unique; Link and layout fields get nothing.
        sync(&pool, json!({})).await;
        assert_eq!(kix(&pool).await, vec!["kix_idx_order__code__u", "kix_idx_order__status"]);

        // 2. Doctype settings: index all Link fields + a composite index.
        sync(&pool, json!({"index_link_fields": 1, "db_indexes": [["status", "creation"], {"fields": ["notes", "customer"], "unique": false}, ["ghost"]]})).await;
        assert_eq!(
            kix(&pool).await,
            vec![
                "kix_idx_order__code__u", "kix_idx_order__customer", "kix_idx_order__notes_customer",
                "kix_idx_order__status", "kix_idx_order__status_creation",
            ]
        );

        // 3. A hand-made index is never touched by reconcile.
        pool.execute_sql("CREATE INDEX my_manual_idx ON idx_order(notes)", vec![]).await.unwrap();

        // 4. Turn settings off again: framework indexes go, the manual one stays.
        sync(&pool, json!({"index_link_fields": 0, "db_indexes": []})).await;
        assert_eq!(kix(&pool).await, vec!["kix_idx_order__code__u", "kix_idx_order__status"]);
        let manual = pool.execute_sql("SELECT name FROM sqlite_master WHERE name='my_manual_idx'", vec![]).await.unwrap();
        assert_eq!(manual.len(), 1);

        // 5. Property Setter overrides (what Customize Form writes): switch
        //    `status` off, switch `notes` on, enable link indexing.
        pool.execute_sql(
            r#"CREATE TABLE IF NOT EXISTS property_setter (name TEXT PRIMARY KEY, doc_type TEXT, field_name TEXT, property TEXT, value TEXT)"#,
            vec![],
        ).await.unwrap();
        for (n, f, p, v) in [("a", "status", "search_index", "0"), ("b", "notes", "search_index", "1"), ("c", "", "index_link_fields", "1")] {
            pool.execute_sql(
                "INSERT INTO property_setter (name, doc_type, field_name, property, value) VALUES (?,?,?,?,?)",
                vec![json!(n), json!("Idx Order"), json!(f), json!(p), json!(v)],
            ).await.unwrap();
        }
        let r = reconcile_doctype_indexes(&pool, "Idx Order").await.unwrap();
        assert_eq!(r.dropped, vec!["kix_idx_order__status"]);
        assert_eq!(
            kix(&pool).await,
            vec!["kix_idx_order__code__u", "kix_idx_order__customer", "kix_idx_order__notes"]
        );
        // Idempotent: nothing to do the second time.
        let again = reconcile_doctype_indexes(&pool, "Idx Order").await.unwrap();
        assert!(again.created.is_empty() && again.dropped.is_empty() && again.failed.is_empty());

        // 6. A UNIQUE index over duplicate data is reported, not fatal.
        pool.execute_sql("INSERT INTO idx_order (name, status) VALUES ('x1','dup'), ('x2','dup')", vec![]).await.unwrap();
        pool.execute_sql(
            "INSERT INTO property_setter (name, doc_type, field_name, property, value) VALUES ('d','Idx Order','status','unique','1')",
            vec![],
        ).await.unwrap();
        let r = reconcile_doctype_indexes(&pool, "Idx Order").await.unwrap();
        assert_eq!(r.failed.len(), 1);
        assert!(r.failed[0].0.ends_with("status__u"), "{:?}", r.failed);
    }

    #[tokio::test]
    async fn child_tables_get_a_parent_index() {
        let _serial = serial().await;
        let dir = tempfile::tempdir().unwrap();
        let pool = DatabasePool::connect_sqlite(dir.path().join("t.db").to_str().unwrap()).await.unwrap();
        crate::migrations::Migrator::run(&pool.domain_pools()).await.unwrap();
        let child = json!({"name":"Idx Row","module":"Test","istable":1,"doctype":"DocType",
            "fields":[{"fieldname":"item","fieldtype":"Data"}],"permissions":[]});
        sync_all(&pool, vec![DoctypeFixture::new("Test", "Idx Row", child.to_string())], vec![], vec![], vec![], vec![]).await.unwrap();
        let idx: Vec<String> = pool
            .execute_sql("SELECT name FROM sqlite_master WHERE type='index' AND tbl_name='idx_row' AND name LIKE 'kix%'", vec![])
            .await.unwrap().iter().map(|r| row_str(r, "name")).collect();
        assert_eq!(idx, vec!["kix_idx_row__parent_parentfield_parenttype_idx"]);
        // Give the table realistic data: with zero rows some SQLite builds
        // prefer a full scan, which makes the plan assertion environment-
        // dependent rather than a property of the index.
        pool.execute_sql(
            "WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM s WHERE i < 200) \
             INSERT INTO idx_row (name, parent, parentfield, parenttype, idx) \
             SELECT 'r'||i, CASE WHEN i = 1 THEN 'a' ELSE 'other' END, 'f', 'T', i FROM s",
            vec![],
        )
        .await
        .unwrap();
        // The query used to load child rows uses it instead of scanning.
        let plan = pool
            .execute_sql("EXPLAIN QUERY PLAN SELECT * FROM idx_row WHERE parent = 'a' AND parentfield = 'f' AND parenttype = 'T' ORDER BY idx", vec![])
            .await.unwrap();
        let detail = plan.iter().map(|r| row_str(r, "detail")).collect::<Vec<_>>().join(" | ");
        assert!(detail.contains("kix_idx_row__parent"), "{detail}");
        assert!(!detail.contains("TEMP B-TREE"), "no extra sort expected: {detail}");
    }

    #[tokio::test]
    async fn large_tables_are_deferred_then_built_in_background() {
        let _serial = serial().await;
        let _defer_rows = EnvVar::set("KIFF_INDEX_DEFER_ROWS", "50");
        let dir = tempfile::tempdir().unwrap();
        let pools = std::sync::Arc::new(crate::domain_pools::DomainPools::connect(dir.path()).await.unwrap());
        let pool = pools.core();
        crate::migrations::Migrator::run(&pools).await.unwrap();
        sync(&pool, json!({})).await; // creates the table with its indexes while it is empty
        pool.execute_sql("DROP INDEX kix_idx_order__status", vec![]).await.unwrap();
        pool.execute_sql(
            "WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM s WHERE i < 500) \
             INSERT INTO idx_order (name, status, code) SELECT 'n'||i, 's'||(i%7), 'c'||i FROM s", vec![],
        ).await.unwrap();

        // Startup sync: the big table's missing index is postponed, not built.
        sync(&pool, json!({})).await;
        assert!(!kix(&pool).await.contains(&"kix_idx_order__status".to_string()));

        // After startup: the background pass builds it.
        run_deferred_indexes(&pools).await;
        assert!(kix(&pool).await.contains(&"kix_idx_order__status".to_string()));
        // Nothing left queued.
        run_deferred_indexes(&pools).await;
    }

    #[test]
    fn parses_db_indexes_in_every_accepted_shape() {
        let s = parse_db_indexes(r#"[["a","b"], "c, d", {"fields":["e"],"unique":true}, [], 5]"#);
        assert_eq!(
            s,
            vec![
                IndexSpec { cols: vec!["a".into(), "b".into()], unique: false },
                IndexSpec { cols: vec!["c".into(), "d".into()], unique: false },
                IndexSpec { cols: vec!["e".into()], unique: true },
            ]
        );
        assert!(parse_db_indexes("not json").is_empty());
        assert!(parse_db_indexes("").is_empty());
    }
}
