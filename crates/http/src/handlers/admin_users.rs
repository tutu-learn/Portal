//! Native user management at `/admin/users`.
//!
//! Replaces the Frappe User form for day-to-day account administration:
//! list, create, enable/disable, and delete users. Administrator or
//! System Manager only.
//!
//! Mutations require `X-Requested-With: XMLHttpRequest` (a cross-site form
//! cannot set it; a cross-origin fetch would have to pass CORS first), and
//! disable/delete immediately revoke the user's sessions using the same
//! containment path as the user-lifecycle hooks.

use crate::handlers::permissions::require_permission_manager;
use crate::site::resolve_site_pool;
use crate::AppState;
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse, Json, Redirect, Response},
};
use orm::{DatabasePool, Document};
use serde_json::{json, Value};
use std::collections::HashMap;

const PAGE: &str = include_str!("admin_users.html");

/// Built-in identities that must never be deleted or disabled from this page.
const PROTECTED_USERS: &[&str] = &["Administrator", "Guest"];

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

fn boolish(value: Option<&Value>, default: bool) -> bool {
    match value {
        Some(Value::Bool(v)) => *v,
        Some(Value::Number(n)) => n.as_i64().map(|n| n != 0).unwrap_or(default),
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => default,
        },
        _ => default,
    }
}

fn normalize_email(raw: &str) -> Result<String, String> {
    let email = raw.trim().to_ascii_lowercase();
    if email.is_empty() {
        return Err("email is required".into());
    }
    if email.len() > 254 || email.contains(char::is_whitespace) {
        return Err("email is not valid".into());
    }
    let (local, domain) = email
        .split_once('@')
        .ok_or_else(|| "email is not valid".to_string())?;
    if local.is_empty() || domain.is_empty() || !domain.contains('.') {
        return Err("email is not valid".into());
    }
    Ok(email)
}

async fn role_names(pool: &DatabasePool) -> Result<Vec<String>, String> {
    let rows = pool
        .execute_sql(r#"SELECT name FROM "role" ORDER BY name"#, vec![])
        .await
        .map_err(|e| e.to_string())?;
    Ok(rows
        .into_iter()
        .filter_map(|mut r| r.remove("name").and_then(|v| v.as_str().map(String::from)))
        .collect())
}

async fn revoke_and_clear(state: &AppState, pool: &DatabasePool, user: &str) {
    if let Err(e) = session::SessionStore::new()
        .delete_user_sessions(pool, user)
        .await
    {
        tracing::warn!(user = %user, error = %e, "failed to revoke sessions for user change");
    }
    state.permissions.clear_roles_cache(user);
}

/// Remove unique identity columns this page never edits. Legacy user rows can
/// hold empty strings in `username` / `mobile_no` / `api_key`; writing those
/// values back on update can collide with another user's empty value under the
/// table's unique indexes. Leaving the columns out preserves their stored
/// values.
fn strip_untouched_unique_fields(doc: &mut Document) {
    for field in ["username", "mobile_no", "api_key"] {
        doc.fields.remove(field);
    }
}

/// Remove User child rows and the stored password hash. Parent deletion via
/// `pool.delete_doc` does not cascade in this ORM, so the common child tables
/// are cleaned explicitly. Missing tables are ignored.
async fn cleanup_user_children(pool: &DatabasePool, user: &str) {
    const CLEANUP: &[&str] = &[
        r#"DELETE FROM "has_role" WHERE parent = ? AND parenttype = 'User'"#,
        r#"DELETE FROM "user_email" WHERE parent = ? AND parenttype = 'User'"#,
        r#"DELETE FROM "user_social_login" WHERE parent = ? AND parenttype = 'User'"#,
        r#"DELETE FROM "defaultvalue" WHERE parent = ? AND parenttype = 'User'"#,
        r#"DELETE FROM "block_module" WHERE parent = ? AND parenttype = 'User'"#,
        r#"DELETE FROM "__auth" WHERE doctype = 'User' AND name = ?"#,
    ];
    for sql in CLEANUP {
        if let Err(e) = pool
            .execute_sql(sql, vec![Value::String(user.into())])
            .await
        {
            let msg = e.to_string();
            if !msg.contains("no such table") && !msg.contains("does not exist") {
                tracing::warn!(user = %user, error = %msg, "user child cleanup failed");
            }
        }
    }
}

/// `GET /admin/users` — the user-management page.
pub async fn page(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if crate::middleware::auth::authenticate_request(&state, &headers)
        .await
        .is_none()
    {
        return Redirect::temporary("/login?redirect-to=%2Fadmin%2Fusers").into_response();
    }
    match require_permission_manager(&state, &headers).await {
        Ok(_) => Html(PAGE).into_response(),
        Err((status, body)) => (status, body).into_response(),
    }
}

/// `GET /admin/users/list` — users, their roles, and live session counts.
pub async fn list(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err((status, body)) = require_permission_manager(&state, &headers).await {
        return (status, body).into_response();
    }
    let pool = match resolve_site_pool(&state, &headers).map(|(_, p)| p) {
        Some(p) => p,
        None => return err(StatusCode::SERVICE_UNAVAILABLE, "no database pool"),
    };

    let users = match pool
        .execute_sql(
            r#"SELECT name, email, first_name, last_name, enabled, user_type, creation
               FROM "user" ORDER BY lower(name)"#,
            vec![],
        )
        .await
    {
        Ok(rows) => rows,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    let mut roles_by_user: HashMap<String, Vec<String>> = HashMap::new();
    if let Ok(rows) = pool
        .execute_sql(
            r#"SELECT parent, role FROM "has_role" WHERE parenttype = 'User' ORDER BY idx"#,
            vec![],
        )
        .await
    {
        for mut row in rows {
            let Some(parent) = row.remove("parent").and_then(|v| v.as_str().map(String::from))
            else {
                continue;
            };
            if let Some(role) = row.remove("role").and_then(|v| v.as_str().map(String::from)) {
                roles_by_user.entry(parent).or_default().push(role);
            }
        }
    }

    let store = session::SessionStore::new();
    let session_counts: HashMap<String, usize> = match store.list_all_sessions(&pool).await {
        Ok(sessions) => {
            let mut counts = HashMap::new();
            for s in sessions {
                *counts.entry(s.user).or_insert(0) += 1;
            }
            counts
        }
        Err(_) => HashMap::new(),
    };

    let rows: Vec<Value> = users
        .into_iter()
        .map(|mut r| {
            let name = r
                .remove("name")
                .and_then(|v| v.as_str().map(String::from))
                .unwrap_or_default();
            let enabled = boolish(r.get("enabled"), false);
            json!({
                "name": name,
                "email": r.get("email").cloned().unwrap_or(Value::Null),
                "first_name": r.get("first_name").cloned().unwrap_or(Value::Null),
                "last_name": r.get("last_name").cloned().unwrap_or(Value::Null),
                "enabled": enabled,
                "user_type": r.get("user_type").cloned().unwrap_or(Value::Null),
                "creation": r.get("creation").cloned().unwrap_or(Value::Null),
                "roles": roles_by_user.get(&name).cloned().unwrap_or_default(),
                "active_sessions": session_counts.get(&name).copied().unwrap_or(0),
                "protected": PROTECTED_USERS.contains(&name.as_str()),
            })
        })
        .collect();

    Json(json!({ "message": rows, "count": rows.len() })).into_response()
}

/// `GET /admin/users/roles` — roles available for assignment.
pub async fn roles(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err((status, body)) = require_permission_manager(&state, &headers).await {
        return (status, body).into_response();
    }
    let pool = match resolve_site_pool(&state, &headers).map(|(_, p)| p) {
        Some(p) => p,
        None => return err(StatusCode::SERVICE_UNAVAILABLE, "no database pool"),
    };
    match role_names(&pool).await {
        Ok(roles) => Json(json!({ "message": roles })).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// `POST /admin/users/create`
///
/// Body: `{ email, first_name, last_name?, password, user_type?, enabled?, roles[] }`
pub async fn create(
    State(state): State<AppState>,
    headers: HeaderMap,
    crate::extract::AnyBody(body): crate::extract::AnyBody,
) -> Response {
    if !is_ui_request(&headers) {
        return err(
            StatusCode::FORBIDDEN,
            "missing X-Requested-With: XMLHttpRequest",
        );
    }
    let actor = match require_permission_manager(&state, &headers).await {
        Ok(user) => user,
        Err((status, body)) => return (status, body).into_response(),
    };
    let (site, pool) = match resolve_site_pool(&state, &headers) {
        Some(sp) => sp,
        None => return err(StatusCode::SERVICE_UNAVAILABLE, "no database pool"),
    };

    let email = match body
        .get("email")
        .and_then(Value::as_str)
        .map(normalize_email)
    {
        Some(Ok(email)) => email,
        Some(Err(e)) => return err(StatusCode::BAD_REQUEST, e),
        None => return err(StatusCode::BAD_REQUEST, "email is required"),
    };
    let first_name = body
        .get("first_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("");
    if first_name.is_empty() {
        return err(StatusCode::BAD_REQUEST, "first_name is required");
    }
    let last_name = body
        .get("last_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let password = body
        .get("password")
        .and_then(Value::as_str)
        .unwrap_or("");
    if password.len() < 8 {
        return err(
            StatusCode::BAD_REQUEST,
            "password must be at least 8 characters",
        );
    }
    let user_type = match body
        .get("user_type")
        .and_then(Value::as_str)
        .unwrap_or("System User")
    {
        "Website User" => "Website User",
        _ => "System User",
    };
    let enabled = boolish(body.get("enabled"), true);

    match pool.exists("User", &email).await {
        Ok(true) => {
            return err(
                StatusCode::CONFLICT,
                format!("a user with name/email {} already exists", email),
            )
        }
        Ok(false) => {}
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
    match pool
        .execute_sql(
            r#"SELECT name FROM "user" WHERE email = ? LIMIT 1"#,
            vec![Value::String(email.clone())],
        )
        .await
    {
        Ok(rows) if !rows.is_empty() => {
            return err(
                StatusCode::CONFLICT,
                format!("a user with email {} already exists", email),
            )
        }
        Ok(_) => {}
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }

    let available_roles = match role_names(&pool).await {
        Ok(r) => r,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let mut selected_roles: Vec<String> = body
        .get("roles")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    selected_roles.sort();
    selected_roles.dedup();
    for role in &selected_roles {
        if !available_roles.iter().any(|r| r == role) {
            return err(StatusCode::BAD_REQUEST, format!("unknown role: {}", role));
        }
    }
    if selected_roles.is_empty() {
        if available_roles.iter().any(|r| r == "Employee") {
            selected_roles.push("Employee".into());
        } else {
            return err(StatusCode::BAD_REQUEST, "at least one role is required");
        }
    }

    let mut doc = Document::new("User", email.clone());
    doc.owner = actor;
    doc.set_field("email", json!(email));
    doc.set_field("first_name", json!(first_name));
    doc.set_field("last_name", json!(last_name));
    doc.set_field("enabled", json!(if enabled { 1 } else { 0 }));
    doc.set_field("user_type", json!(user_type));
    doc.set_field("send_welcome_email", json!(0));
    doc.set_field("new_password", json!(password));
    doc.set_field(
        "roles",
        Value::Array(
            selected_roles
                .iter()
                .map(|role| json!({ "role": role }))
                .collect(),
        ),
    );

    if let Err(e) = orm::password::process_password_fields_for_save(
        &pool,
        "User",
        &email,
        &site.config.encryption_key,
        &mut doc.fields,
    )
    .await
    {
        return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }

    match pool.insert_doc(&doc).await {
        Ok(name) => {
            state.permissions.clear_roles_cache(&name);
            Json(json!({ "message": "user created", "name": name })).into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// `POST /admin/users/update` — edit an existing user.
///
/// Body: `{ name, first_name, last_name?, user_type?, enabled?, roles?, password? }`
///
/// The account id (and therefore the email/login) is immutable here; changing
/// it would require renaming the User document and every child/reference row.
/// Built-in accounts can be renamed/reset but never disabled and their roles
/// stay locked so the desk cannot be locked out.
pub async fn update(
    State(state): State<AppState>,
    headers: HeaderMap,
    crate::extract::AnyBody(body): crate::extract::AnyBody,
) -> Response {
    if !is_ui_request(&headers) {
        return err(
            StatusCode::FORBIDDEN,
            "missing X-Requested-With: XMLHttpRequest",
        );
    }
    let actor = match require_permission_manager(&state, &headers).await {
        Ok(user) => user,
        Err((status, body)) => return (status, body).into_response(),
    };
    let (site, pool) = match resolve_site_pool(&state, &headers) {
        Some(sp) => sp,
        None => return err(StatusCode::SERVICE_UNAVAILABLE, "no database pool"),
    };

    let name = match body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(name) => name.to_string(),
        None => return err(StatusCode::BAD_REQUEST, "name is required"),
    };
    let protected = PROTECTED_USERS.contains(&name.as_str());
    let mut doc = match pool.get_doc("User", &name).await {
        Ok(doc) => doc,
        Err(_) => return err(StatusCode::NOT_FOUND, "user not found"),
    };

    let first_name = body
        .get("first_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("");
    if first_name.is_empty() {
        return err(StatusCode::BAD_REQUEST, "first_name is required");
    }
    let last_name = body
        .get("last_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let user_type = match body.get("user_type").and_then(Value::as_str) {
        Some("Website User") => "Website User".to_string(),
        Some("System User") => "System User".to_string(),
        _ => doc
            .get_field("user_type")
            .and_then(Value::as_str)
            .unwrap_or("System User")
            .to_string(),
    };

    let current_enabled = boolish(doc.get_field("enabled"), true);
    let mut enabled = boolish(body.get("enabled"), current_enabled);
    if protected {
        enabled = true;
    }
    if !enabled && name == actor {
        return err(
            StatusCode::BAD_REQUEST,
            "you cannot disable your own account",
        );
    }

    if !protected {
        if let Some(value) = body.get("roles") {
            let Some(values) = value.as_array() else {
                return err(StatusCode::BAD_REQUEST, "roles must be an array");
            };
            let mut selected_roles: Vec<String> = values
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect();
            selected_roles.sort();
            selected_roles.dedup();
            if selected_roles.is_empty() {
                return err(StatusCode::BAD_REQUEST, "at least one role is required");
            }
            let available_roles = match role_names(&pool).await {
                Ok(r) => r,
                Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e),
            };
            for role in &selected_roles {
                if !available_roles.iter().any(|r| r == role) {
                    return err(StatusCode::BAD_REQUEST, format!("unknown role: {}", role));
                }
            }
            doc.set_field(
                "roles",
                Value::Array(
                    selected_roles
                        .iter()
                        .map(|role| json!({ "role": role }))
                        .collect(),
                ),
            );
        }
    }

    doc.set_field("first_name", json!(first_name));
    doc.set_field("last_name", json!(last_name));
    doc.set_field("user_type", json!(user_type));
    doc.set_field("enabled", json!(if enabled { 1 } else { 0 }));

    if let Some(password) = body
        .get("password")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if password.len() < 8 {
            return err(
                StatusCode::BAD_REQUEST,
                "password must be at least 8 characters",
            );
        }
        doc.set_field("new_password", json!(password));
        if let Err(e) = orm::password::process_password_fields_for_save(
            &pool,
            "User",
            &name,
            &site.config.encryption_key,
            &mut doc.fields,
        )
        .await
        {
            return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        }
    }

    doc.modified = chrono::Utc::now();
    strip_untouched_unique_fields(&mut doc);
    match pool.save_doc(&doc).await {
        Ok(_) => {
            state.permissions.clear_roles_cache(&name);
            if !enabled {
                revoke_and_clear(&state, &pool, &name).await;
            }
            Json(json!({ "message": "user updated", "name": name })).into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// `POST /admin/users/toggle` — enable or disable a user.
///
/// Body: `{ name, enabled }`. Disabling revokes every live session.
pub async fn toggle(
    State(state): State<AppState>,
    headers: HeaderMap,
    crate::extract::AnyBody(body): crate::extract::AnyBody,
) -> Response {
    if !is_ui_request(&headers) {
        return err(
            StatusCode::FORBIDDEN,
            "missing X-Requested-With: XMLHttpRequest",
        );
    }
    let actor = match require_permission_manager(&state, &headers).await {
        Ok(user) => user,
        Err((status, body)) => return (status, body).into_response(),
    };
    let pool = match resolve_site_pool(&state, &headers).map(|(_, p)| p) {
        Some(p) => p,
        None => return err(StatusCode::SERVICE_UNAVAILABLE, "no database pool"),
    };

    let name = match body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(name) => name.to_string(),
        None => return err(StatusCode::BAD_REQUEST, "name is required"),
    };
    if PROTECTED_USERS.contains(&name.as_str()) {
        return err(
            StatusCode::BAD_REQUEST,
            "the built-in Administrator/Guest account cannot be disabled",
        );
    }
    if name == actor {
        return err(StatusCode::BAD_REQUEST, "you cannot disable your own account");
    }
    let enabled = boolish(body.get("enabled"), true);

    let mut doc = match pool.get_doc("User", &name).await {
        Ok(doc) => doc,
        Err(_) => return err(StatusCode::NOT_FOUND, "user not found"),
    };
    doc.set_field("enabled", json!(if enabled { 1 } else { 0 }));
    doc.modified = chrono::Utc::now();
    strip_untouched_unique_fields(&mut doc);
    match pool.save_doc(&doc).await {
        Ok(_) => {
            if enabled {
                state.permissions.clear_roles_cache(&name);
            } else {
                revoke_and_clear(&state, &pool, &name).await;
            }
            Json(json!({ "message": if enabled { "user enabled" } else { "user disabled" } }))
                .into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// `POST /admin/users/delete` — permanently delete a user.
///
/// Body: `{ name }`. Refuses Administrator, Guest, and the caller themself.
pub async fn delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    crate::extract::AnyBody(body): crate::extract::AnyBody,
) -> Response {
    if !is_ui_request(&headers) {
        return err(
            StatusCode::FORBIDDEN,
            "missing X-Requested-With: XMLHttpRequest",
        );
    }
    let actor = match require_permission_manager(&state, &headers).await {
        Ok(user) => user,
        Err((status, body)) => return (status, body).into_response(),
    };
    let pool = match resolve_site_pool(&state, &headers).map(|(_, p)| p) {
        Some(p) => p,
        None => return err(StatusCode::SERVICE_UNAVAILABLE, "no database pool"),
    };

    let name = match body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(name) => name.to_string(),
        None => return err(StatusCode::BAD_REQUEST, "name is required"),
    };
    if PROTECTED_USERS.contains(&name.as_str()) {
        return err(
            StatusCode::BAD_REQUEST,
            "the built-in Administrator/Guest account cannot be deleted",
        );
    }
    if name == actor {
        return err(StatusCode::BAD_REQUEST, "you cannot delete your own account");
    }
    match pool.exists("User", &name).await {
        Ok(false) => return err(StatusCode::NOT_FOUND, "user not found"),
        Ok(true) => {}
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }

    if let Err(e) = pool.delete_doc("User", &name).await {
        return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    cleanup_user_children(&pool, &name).await;
    revoke_and_clear(&state, &pool, &name).await;

    Json(json!({ "message": "user deleted", "name": name })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_untouched_unique_fields_keeps_editable_fields() {
        let mut doc = Document::new("User", "user@example.com");
        doc.set_field("username", "");
        doc.set_field("mobile_no", "");
        doc.set_field("api_key", "");
        doc.set_field("first_name", "Test");
        doc.set_field("enabled", 1);

        strip_untouched_unique_fields(&mut doc);

        assert!(!doc.fields.contains_key("username"));
        assert!(!doc.fields.contains_key("mobile_no"));
        assert!(!doc.fields.contains_key("api_key"));
        assert_eq!(
            doc.get_field("first_name").and_then(Value::as_str),
            Some("Test")
        );
        assert_eq!(doc.get_field("enabled").and_then(Value::as_i64), Some(1));
    }
}
