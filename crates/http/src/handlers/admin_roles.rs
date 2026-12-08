//! Role console at `/admin/roles`.
//!
//! Create and manage roles, choose which users hold each role, and assign
//! per-DocType permissions to a role. Administrator / System Manager only.
//!
//! The per-DocType permission matrix is edited through the existing native
//! permission-manager endpoints (`...permission_manager.add|update|remove`),
//! so permission rules are written exactly as the Desk permission manager
//! writes them. This module adds the role-centric reads and the role and
//! membership mutations around them.
//!
//! Mutations require `X-Requested-With: XMLHttpRequest`.

use crate::handlers::permissions::require_permission_manager;
use crate::site::resolve_site_pool;
use crate::AppState;
use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse, Json, Redirect, Response},
};
use orm::{DatabasePool, Document};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

const PAGE: &str = include_str!("admin_roles.html");

/// Built-in roles that can never be deleted, disabled or have their members
/// edited from this page (doing so could lock everyone out of the desk).
const PROTECTED_ROLES: &[&str] = &["Administrator", "Guest", "All", "System Manager", "Desk User"];

/// Permission columns of `__kiff_docperm`, in display order.
const PTYPES: &[&str] = &[
    "read", "write", "create", "delete", "submit", "cancel", "amend", "report", "export", "import",
    "share", "print", "email",
];

fn err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

fn is_ui_request(headers: &HeaderMap) -> bool {
    headers
        .get("x-requested-with")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("XMLHttpRequest"))
        .unwrap_or(false)
}

fn flag(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Bool(b) => Some(*b as i64),
        Value::Number(n) => n.as_i64().map(|n| (n != 0) as i64),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Some(1),
            "0" | "false" | "no" | "off" => Some(0),
            _ => None,
        },
        _ => None,
    }
}

/// Integer from a SQL result cell. Drivers return integers as numbers or as
/// a string depending on the backend, so accept both.
fn num(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)).unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

/// Run a query returning a `role` column and count rows per role.
async fn tally(pool: &DatabasePool, sql: &str, params: Vec<Value>) -> HashMap<String, i64> {
    let mut out: HashMap<String, i64> = HashMap::new();
    match pool.execute_sql(sql, params).await {
        Ok(rows) => {
            for r in rows {
                let role = s(r.get("role"));
                if !role.is_empty() {
                    *out.entry(role).or_insert(0) += 1;
                }
            }
        }
        Err(e) => tracing::warn!(error = %e, "role tally query failed"),
    }
    out
}

fn s(v: Option<&Value>) -> String {
    v.and_then(Value::as_str).unwrap_or("").trim().to_string()
}

fn is_protected(role: &str) -> bool {
    PROTECTED_ROLES.contains(&role)
}

/// Role names are free text but must be short, printable and not path-like.
fn valid_role_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("role name is required".into());
    }
    if name.chars().count() > 60 {
        return Err("role name must be 60 characters or fewer".into());
    }
    if name.chars().any(|c| c.is_control() || matches!(c, '<' | '>' | '/' | '\\' | '"' | '\'')) {
        return Err("role name contains invalid characters".into());
    }
    Ok(())
}

/// Common guard for mutating endpoints: UI marker + permission manager.
async fn guard_mutation(state: &AppState, headers: &HeaderMap) -> Result<String, Response> {
    if !is_ui_request(headers) {
        return Err(err(
            StatusCode::FORBIDDEN,
            "missing X-Requested-With: XMLHttpRequest",
        ));
    }
    require_permission_manager(state, headers)
        .await
        .map_err(|(status, body)| (status, body).into_response())
}

fn pool_for(state: &AppState, headers: &HeaderMap) -> Result<DatabasePool, Response> {
    resolve_site_pool(state, headers)
        .map(|(_, p)| p)
        .ok_or_else(|| err(StatusCode::SERVICE_UNAVAILABLE, "no database pool"))
}

async fn role_exists(pool: &DatabasePool, name: &str) -> Result<bool, Response> {
    pool.exists("Role", name)
        .await
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

/// `GET /admin/roles` — the console page.
pub async fn page(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if crate::middleware::auth::authenticate_request(&state, &headers)
        .await
        .is_none()
    {
        return Redirect::temporary("/login?redirect-to=%2Fadmin%2Froles").into_response();
    }
    match require_permission_manager(&state, &headers).await {
        Ok(_) => Html(PAGE).into_response(),
        Err((status, body)) => (status, body).into_response(),
    }
}

/// `GET /admin/roles/list` — roles with member and permission-rule counts.
pub async fn list(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err((status, body)) = require_permission_manager(&state, &headers).await {
        return (status, body).into_response();
    }
    let pool = match pool_for(&state, &headers) {
        Ok(p) => p,
        Err(r) => return r,
    };

    let roles = match pool
        .execute_sql(
            r#"SELECT name, disabled, desk_access, is_custom FROM "role" ORDER BY lower(name)"#,
            vec![],
        )
        .await
    {
        Ok(rows) => rows,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    // Count in Rust: the SQL layer does not decode COUNT(*) expression
    // columns (they come back NULL), so tally plain rows instead.
    let members = tally(
        &pool,
        r#"SELECT role FROM "has_role" WHERE parenttype = 'User'"#,
        vec![],
    )
    .await;
    let rules = tally(&pool, r#"SELECT role FROM __kiff_docperm"#, vec![]).await;

    let out: Vec<Value> = roles
        .iter()
        .map(|r| {
            let name = s(r.get("name"));
            json!({
                "name": name,
                "disabled": flag(r.get("disabled")).unwrap_or(0) == 1,
                "desk_access": flag(r.get("desk_access")).unwrap_or(0) == 1,
                "is_custom": flag(r.get("is_custom")).unwrap_or(0) == 1,
                "members": members.get(&name).copied().unwrap_or(0),
                "rules": rules.get(&name).copied().unwrap_or(0),
                "protected": is_protected(&name),
            })
        })
        .collect();
    Json(json!({ "message": out, "count": out.len() })).into_response()
}

/// `GET /admin/roles/detail?name=<role>` — members, permission rules for the
/// role across all DocTypes, plus the pick-lists (DocTypes, assignable users).
pub async fn detail(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err((status, body)) = require_permission_manager(&state, &headers).await {
        return (status, body).into_response();
    }
    let pool = match pool_for(&state, &headers) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let name = q.get("name").map(|n| n.trim().to_string()).unwrap_or_default();
    if name.is_empty() {
        return err(StatusCode::BAD_REQUEST, "name is required");
    }
    match role_exists(&pool, &name).await {
        Ok(true) => {}
        Ok(false) => return err(StatusCode::NOT_FOUND, "role not found"),
        Err(r) => return r,
    }
    let p = |v: &str| vec![Value::String(v.to_string())];

    let members: Vec<Value> = pool
        .execute_sql(
            r#"SELECT u.name AS name, u.email AS email, u.first_name AS first_name,
                      u.last_name AS last_name, u.enabled AS enabled
               FROM "has_role" h JOIN "user" u ON u.name = h.parent
               WHERE h.parenttype = 'User' AND h.role = ? ORDER BY lower(u.name)"#,
            p(&name),
        )
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|r| {
            json!({
                "name": s(r.get("name")),
                "email": s(r.get("email")),
                "full_name": format!("{} {}", s(r.get("first_name")), s(r.get("last_name"))).trim().to_string(),
                "enabled": flag(r.get("enabled")).unwrap_or(0) == 1,
            })
        })
        .collect();

    let perms: Vec<Value> = pool
        .execute_sql(
            r#"SELECT * FROM __kiff_docperm WHERE role = ? ORDER BY parent, permlevel, if_owner"#,
            p(&name),
        )
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|r| {
            let mut m = serde_json::Map::new();
            m.insert("doctype".into(), json!(s(r.get("parent"))));
            m.insert("permlevel".into(), json!(num(r.get("permlevel"))));
            m.insert("if_owner".into(), json!(flag(r.get("if_owner")).unwrap_or(0)));
            for pt in PTYPES {
                m.insert((*pt).into(), json!(flag(r.get(*pt)).unwrap_or(0)));
            }
            Value::Object(m)
        })
        .collect();

    let doctypes: Vec<String> = pool
        .execute_sql(
            r#"SELECT name FROM "doctype" WHERE istable = 0 AND name NOT IN ('DocType', 'Patch Log', 'Module Def') ORDER BY name"#,
            vec![],
        )
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|r| s(r.get("name")))
        .filter(|n| !n.is_empty())
        .collect();

    let users: Vec<Value> = pool
        .execute_sql(
            r#"SELECT name, first_name, last_name FROM "user"
               WHERE enabled = 1 AND name NOT IN ('Guest', 'Administrator') ORDER BY lower(name)"#,
            vec![],
        )
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|r| {
            json!({
                "name": s(r.get("name")),
                "full_name": format!("{} {}", s(r.get("first_name")), s(r.get("last_name"))).trim().to_string(),
            })
        })
        .collect();

    Json(json!({
        "message": {
            "name": name,
            "protected": is_protected(&name),
            "members": members,
            "permissions": perms,
            "doctypes": doctypes,
            "users": users,
            "ptypes": PTYPES,
        }
    }))
    .into_response()
}

/// `POST /admin/roles/create` — body `{ name, desk_access? }`.
pub async fn create(
    State(state): State<AppState>,
    headers: HeaderMap,
    crate::extract::AnyBody(body): crate::extract::AnyBody,
) -> Response {
    let actor = match guard_mutation(&state, &headers).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    let pool = match pool_for(&state, &headers) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let name = s(body.get("name"));
    if let Err(e) = valid_role_name(&name) {
        return err(StatusCode::BAD_REQUEST, e);
    }
    match role_exists(&pool, &name).await {
        Ok(false) => {}
        Ok(true) => return err(StatusCode::CONFLICT, format!("role {} already exists", name)),
        Err(r) => return r,
    }
    let mut doc = Document::new("Role", name.clone());
    doc.owner = actor;
    doc.set_field("role_name", json!(name));
    doc.set_field("disabled", json!(0));
    doc.set_field("is_custom", json!(1));
    doc.set_field("desk_access", json!(flag(body.get("desk_access")).unwrap_or(1)));
    match pool.insert_doc(&doc).await {
        Ok(name) => Json(json!({ "message": "role created", "name": name })).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// `POST /admin/roles/update` — body `{ name, disabled?, desk_access? }`.
/// Only fields that differ from the stored role are written.
pub async fn update(
    State(state): State<AppState>,
    headers: HeaderMap,
    crate::extract::AnyBody(body): crate::extract::AnyBody,
) -> Response {
    if let Err(r) = guard_mutation(&state, &headers).await {
        return r;
    }
    let pool = match pool_for(&state, &headers) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let name = s(body.get("name"));
    if name.is_empty() {
        return err(StatusCode::BAD_REQUEST, "name is required");
    }
    let mut doc = match pool.get_doc("Role", &name).await {
        Ok(d) => d,
        Err(_) => return err(StatusCode::NOT_FOUND, "role not found"),
    };
    let mut changed = false;
    for key in ["disabled", "desk_access"] {
        let Some(new) = flag(body.get(key)) else { continue };
        if key == "disabled" && new == 1 && is_protected(&name) {
            return err(StatusCode::BAD_REQUEST, "built-in roles cannot be disabled");
        }
        if key == "desk_access" && new == 0 && is_protected(&name) {
            return err(StatusCode::BAD_REQUEST, "desk access cannot be removed from a built-in role");
        }
        if flag(doc.get_field(key)).unwrap_or(0) != new {
            doc.set_field(key, json!(new));
            changed = true;
        }
    }
    if !changed {
        return Json(json!({ "message": "no changes", "name": name })).into_response();
    }
    doc.modified = chrono::Utc::now();
    match pool.save_doc(&doc).await {
        Ok(_) => {
            state.permissions.clear_roles_cache_all();
            Json(json!({ "message": "role updated", "name": name })).into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// `POST /admin/roles/delete` — body `{ name }`. Refused for built-in roles
/// and while any user still holds the role. Its permission rules are removed.
pub async fn delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    crate::extract::AnyBody(body): crate::extract::AnyBody,
) -> Response {
    if let Err(r) = guard_mutation(&state, &headers).await {
        return r;
    }
    let pool = match pool_for(&state, &headers) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let name = s(body.get("name"));
    if name.is_empty() {
        return err(StatusCode::BAD_REQUEST, "name is required");
    }
    if is_protected(&name) {
        return err(StatusCode::BAD_REQUEST, "built-in roles cannot be deleted");
    }
    match role_exists(&pool, &name).await {
        Ok(true) => {}
        Ok(false) => return err(StatusCode::NOT_FOUND, "role not found"),
        Err(r) => return r,
    }
    let held = tally(
        &pool,
        r#"SELECT role FROM "has_role" WHERE parenttype = 'User' AND role = ?"#,
        vec![Value::String(name.clone())],
    )
    .await
    .get(&name)
    .copied()
    .unwrap_or(0);
    if held > 0 {
        return err(
            StatusCode::CONFLICT,
            format!("{} user(s) still hold this role; remove them first", held),
        );
    }
    let doctypes: Vec<String> = pool
        .execute_sql(
            r#"SELECT DISTINCT parent FROM __kiff_docperm WHERE role = ?"#,
            vec![Value::String(name.clone())],
        )
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|r| s(r.get("parent")))
        .collect();
    if let Err(e) = pool
        .execute_sql(
            r#"DELETE FROM __kiff_docperm WHERE role = ?"#,
            vec![Value::String(name.clone())],
        )
        .await
    {
        return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    for dt in doctypes {
        state.permissions.clear_perm_cache(&dt);
    }
    if let Err(e) = pool.delete_doc("Role", &name).await {
        return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    Json(json!({ "message": "role deleted", "name": name })).into_response()
}

fn untouched_unique_fields(doc: &mut Document) {
    // Same as /admin/users: leave legacy empty unique columns alone on save.
    for field in ["username", "mobile_no", "api_key"] {
        doc.fields.remove(field);
    }
}

/// `POST /admin/roles/members` — body `{ name, add?: [user], remove?: [user] }`.
///
/// Each affected User keeps all of their other roles. Built-in roles are
/// protected from membership edits here; you cannot remove your own access
/// to a role you are using to administer.
pub async fn members(
    State(state): State<AppState>,
    headers: HeaderMap,
    crate::extract::AnyBody(body): crate::extract::AnyBody,
) -> Response {
    let actor = match guard_mutation(&state, &headers).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    let pool = match pool_for(&state, &headers) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let role = s(body.get("name"));
    if role.is_empty() {
        return err(StatusCode::BAD_REQUEST, "name is required");
    }
    if is_protected(&role) {
        return err(
            StatusCode::BAD_REQUEST,
            "members of built-in roles are managed on the Users page",
        );
    }
    match role_exists(&pool, &role).await {
        Ok(true) => {}
        Ok(false) => return err(StatusCode::NOT_FOUND, "role not found"),
        Err(r) => return r,
    }
    let list = |key: &str| -> Vec<String> {
        let mut v: Vec<String> = body
            .get(key)
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect())
            .unwrap_or_default();
        v.sort();
        v.dedup();
        v
    };
    let add = list("add");
    let remove = list("remove");
    let remove_set: HashSet<&String> = remove.iter().collect();
    if add.iter().any(|u| remove_set.contains(u)) {
        return err(StatusCode::BAD_REQUEST, "a user cannot be both added and removed");
    }
    if add.iter().chain(remove.iter()).any(|u| u == "Administrator" || u == "Guest") {
        return err(StatusCode::BAD_REQUEST, "built-in accounts cannot be changed here");
    }
    let _ = actor;

    let mut changed = 0usize;
    for (users, adding) in [(&add, true), (&remove, false)] {
        for user in users {
            let mut doc = match pool.get_doc("User", user).await {
                Ok(d) => d,
                Err(_) => return err(StatusCode::NOT_FOUND, format!("user {} not found", user)),
            };
            let mut roles: Vec<String> = pool
                .execute_sql(
                    r#"SELECT role FROM "has_role" WHERE parent = ? AND parenttype = 'User' ORDER BY idx"#,
                    vec![Value::String(user.clone())],
                )
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|r| s(r.get("role")))
                .filter(|r| !r.is_empty())
                .collect();
            let has = roles.iter().any(|r| r == &role);
            if adding && !has {
                roles.push(role.clone());
            } else if !adding && has {
                roles.retain(|r| r != &role);
                if roles.is_empty() {
                    return err(
                        StatusCode::BAD_REQUEST,
                        format!("{} would be left with no roles; assign another role first", user),
                    );
                }
            } else {
                continue;
            }
            doc.set_field(
                "roles",
                Value::Array(roles.iter().map(|r| json!({ "role": r })).collect()),
            );
            doc.modified = chrono::Utc::now();
            untouched_unique_fields(&mut doc);
            if let Err(e) = pool.save_doc(&doc).await {
                return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
            }
            state.permissions.clear_roles_cache(user);
            changed += 1;
        }
    }
    Json(json!({ "message": "members updated", "changed": changed })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protects_builtin_roles() {
        for r in ["Administrator", "Guest", "All", "System Manager", "Desk User"] {
            assert!(is_protected(r));
        }
        assert!(!is_protected("Auditor"));
    }

    #[test]
    fn validates_role_names() {
        assert!(valid_role_name("Compliance Auditor").is_ok());
        assert!(valid_role_name("").is_err());
        assert!(valid_role_name("a/b").is_err());
        assert!(valid_role_name("<script>").is_err());
        assert!(valid_role_name(&"x".repeat(61)).is_err());
    }

    #[test]
    fn counts_parse_from_numbers_and_strings() {
        assert_eq!(num(Some(&json!(3))), 3);
        assert_eq!(num(Some(&json!("2"))), 2);
        assert_eq!(num(Some(&json!(null))), 0);
        assert_eq!(num(None), 0);
    }

    #[test]
    fn flags_parse() {
        assert_eq!(flag(Some(&json!(true))), Some(1));
        assert_eq!(flag(Some(&json!("0"))), Some(0));
        assert_eq!(flag(Some(&json!("maybe"))), None);
        assert_eq!(flag(None), None);
    }
}
