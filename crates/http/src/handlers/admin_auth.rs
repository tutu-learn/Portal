//! Authentication provider console at `/admin/auth`.
//!
//! Lets an Administrator / System Manager add and edit the single sign-on
//! providers (Microsoft / Office 365, Google, GitHub, custom OAuth2) that are
//! stored as `Social Login Key` documents.
//!
//! This module only manages those records. It does not touch the login,
//! authorize-URL or OAuth callback code: those keep reading the same rows
//! exactly as before. To keep a working provider untouched, updates are
//! diffed against the stored document and only fields that actually changed
//! are written; the client secret is written only when a new one is supplied
//! (it is never returned to the browser).
//!
//! Mutations require `X-Requested-With: XMLHttpRequest`, like the other
//! `/admin/*` consoles.

use crate::handlers::permissions::require_permission_manager;
use crate::site::resolve_site_pool;
use crate::AppState;
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse, Json, Redirect, Response},
};
use orm::Document;
use serde_json::{json, Map, Value};

const PAGE: &str = include_str!("admin_auth.html");
const DOCTYPE: &str = "Social Login Key";

/// Provider types offered by the console (the `social_login_provider` options).
const PROVIDER_TYPES: &[&str] = &[
    "Office 365",
    "Google",
    "GitHub",
    "Facebook",
    "Frappe",
    "Fairlogin",
    "Salesforce",
    "Custom",
];

/// Plain-text fields that may be written from the console.
const TEXT_FIELDS: &[&str] = &[
    "provider_name",
    "client_id",
    "authorize_url",
    "access_token_url",
    "redirect_url",
    "api_endpoint",
    "base_url",
    "icon",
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

fn as_flag(v: &Value) -> Option<i64> {
    match v {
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

fn text_of(v: Option<&Value>) -> String {
    v.and_then(Value::as_str).unwrap_or("").trim().to_string()
}

/// Frappe's `scrub`: lowercase, spaces and dashes to underscores.
fn scrub(s: &str) -> String {
    s.trim().to_lowercase().replace([' ', '-'], "_")
}

/// Absolute http(s) URL, or (for the redirect path only) a site-relative one.
fn valid_url(v: &str, allow_relative: bool) -> bool {
    if v.is_empty() || v.contains(char::is_whitespace) {
        return false;
    }
    v.starts_with("https://")
        || v.starts_with("http://")
        || (allow_relative && v.starts_with('/') && !v.starts_with("//"))
}

/// Compare a stored value with a submitted one, ignoring representation
/// differences that do not change meaning (JSON whitespace, 1 vs "1").
fn same_value(key: &str, stored: Option<&Value>, new: &Value) -> bool {
    match key {
        "auth_url_data" => {
            let parse = |v: Option<&Value>| -> Option<Value> {
                match v {
                    Some(Value::String(s)) if !s.trim().is_empty() => serde_json::from_str(s).ok(),
                    Some(Value::String(_)) | Some(Value::Null) | None => None,
                    Some(other) => Some(other.clone()),
                }
            };
            parse(stored) == parse(Some(new))
        }
        "enable_social_login" | "custom_base_url" => {
            stored.and_then(as_flag).unwrap_or(0) == as_flag(new).unwrap_or(0)
        }
        _ => text_of(stored) == text_of(Some(new)),
    }
}

/// `GET /admin/auth` — the console page.
pub async fn page(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if crate::middleware::auth::authenticate_request(&state, &headers)
        .await
        .is_none()
    {
        return Redirect::temporary("/login?redirect-to=%2Fadmin%2Fauth").into_response();
    }
    match require_permission_manager(&state, &headers).await {
        Ok(_) => Html(PAGE).into_response(),
        Err((status, body)) => (status, body).into_response(),
    }
}

/// `GET /admin/auth/list` — configured providers. Secrets are never included.
pub async fn list(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err((status, body)) = require_permission_manager(&state, &headers).await {
        return (status, body).into_response();
    }
    let pool = match resolve_site_pool(&state, &headers).map(|(_, p)| p) {
        Some(p) => p,
        None => return err(StatusCode::SERVICE_UNAVAILABLE, "no database pool"),
    };
    let rows = match pool
        .execute_sql(
            r#"SELECT name, provider_name, social_login_provider, enable_social_login,
                      client_id, authorize_url, access_token_url, redirect_url,
                      api_endpoint, auth_url_data, sign_ups, base_url, custom_base_url, icon
               FROM "social_login_key" ORDER BY lower(name)"#,
            vec![],
        )
        .await
    {
        Ok(rows) => rows,
        Err(e) => {
            // Sites without the Social Login Key doctype (it ships with
            // Frappe, not the bare framework) have no table to read.
            let msg = e.to_string();
            if msg.contains("no such table") || msg.contains("does not exist") {
                return Json(json!({
                    "message": [],
                    "count": 0,
                    "available": false,
                    "note": "The Social Login Key doctype is not installed on this site, so sign-in providers cannot be stored here."
                }))
                .into_response();
            }
            return err(StatusCode::INTERNAL_SERVER_ERROR, msg);
        }
    };
    let out: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let mut m = Map::new();
            for (k, v) in r {
                if k == "enable_social_login" || k == "custom_base_url" {
                    m.insert(k, json!(as_flag(&v).unwrap_or(0) == 1));
                } else {
                    m.insert(k, v);
                }
            }
            Value::Object(m)
        })
        .collect();
    Json(json!({ "message": out, "count": out.len() })).into_response()
}

/// Validate the submitted fields into the set that should be written.
/// `creating` makes client id, label and type mandatory.
fn validate(body: &Value, creating: bool) -> Result<Vec<(&'static str, Value)>, String> {
    let mut out: Vec<(&'static str, Value)> = Vec::new();

    for key in TEXT_FIELDS {
        let Some(v) = body.get(*key) else { continue };
        let s = text_of(Some(v));
        match *key {
            "authorize_url" | "access_token_url" | "api_endpoint" | "base_url" => {
                if !s.is_empty() && !valid_url(&s, false) {
                    return Err(format!("{} must be an http(s) URL", key));
                }
            }
            "redirect_url" => {
                if !s.is_empty() && !valid_url(&s, true) {
                    return Err("redirect_url must be an http(s) URL or a /path".into());
                }
            }
            _ => {}
        }
        out.push((key, json!(s)));
    }

    if let Some(v) = body.get("social_login_provider") {
        let s = text_of(Some(v));
        if !PROVIDER_TYPES.contains(&s.as_str()) {
            return Err("unknown provider type".into());
        }
        out.push(("social_login_provider", json!(s)));
    }
    for key in ["enable_social_login", "custom_base_url"] {
        if let Some(v) = body.get(key) {
            let flag = as_flag(v).ok_or_else(|| format!("{} must be a boolean", key))?;
            out.push((key, json!(flag)));
        }
    }
    if let Some(v) = body.get("sign_ups") {
        let s = text_of(Some(v));
        if !s.is_empty() && s != "Allow" && s != "Deny" {
            return Err("sign_ups must be Allow or Deny".into());
        }
        out.push(("sign_ups", json!(s)));
    }
    if let Some(v) = body.get("auth_url_data") {
        let raw = match v {
            Value::String(s) => s.trim().to_string(),
            Value::Null => String::new(),
            other => other.to_string(),
        };
        if !raw.is_empty() {
            match serde_json::from_str::<Value>(&raw) {
                Ok(Value::Object(_)) => {}
                _ => return Err("auth_url_data must be a JSON object".into()),
            }
        }
        out.push(("auth_url_data", json!(raw)));
    }

    if creating {
        for key in ["provider_name", "client_id", "social_login_provider"] {
            if !out.iter().any(|(k, v)| *k == key && !text_of(Some(v)).is_empty()) {
                return Err(format!("{} is required", key));
            }
        }
    } else {
        for key in ["provider_name", "client_id"] {
            if out.iter().any(|(k, v)| *k == key && text_of(Some(v)).is_empty()) {
                return Err(format!("{} cannot be empty", key));
            }
        }
    }
    Ok(out)
}

/// `POST /admin/auth/save` — create (no `name`) or update (with `name`) a provider.
///
/// Body: any of the editable fields, plus `client_secret` (optional on update;
/// blank or `*****` keeps the stored secret).
pub async fn save(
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

    let existing_name = body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let creating = existing_name.is_none();

    let fields = match validate(&body, creating) {
        Ok(f) => f,
        Err(e) => return err(StatusCode::BAD_REQUEST, e),
    };
    let secret = body
        .get("client_secret")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let new_secret = !secret.is_empty() && !orm::password::is_dummy_password(&secret);

    if creating {
        if !new_secret {
            return err(StatusCode::BAD_REQUEST, "client_secret is required");
        }
        let label = fields
            .iter()
            .find(|(k, _)| *k == "provider_name")
            .map(|(_, v)| text_of(Some(v)))
            .unwrap_or_default();
        let base = scrub(&label);
        if base.is_empty() {
            return err(StatusCode::BAD_REQUEST, "provider_name is required");
        }
        // Frappe names these records scrub(provider_name); keep that, with a
        // numeric suffix if it is already taken.
        let mut name = base.clone();
        let mut n = 2;
        loop {
            match pool.exists(DOCTYPE, &name).await {
                Ok(false) => break,
                Ok(true) => {
                    name = format!("{}_{}", base, n);
                    n += 1;
                }
                Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
            }
        }

        let mut doc = Document::new(DOCTYPE, name.clone());
        doc.owner = actor;
        doc.set_field("enable_social_login", json!(1));
        doc.set_field("sign_ups", json!("Allow"));
        for (k, v) in fields {
            doc.set_field(k, v);
        }
        doc.set_field("client_secret", json!(secret));
        if let Err(e) = orm::password::process_password_fields_for_save(
            &pool,
            DOCTYPE,
            &name,
            &site.config.encryption_key,
            &mut doc.fields,
        )
        .await
        {
            return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        }
        return match pool.insert_doc(&doc).await {
            Ok(name) => Json(json!({ "message": "provider created", "name": name })).into_response(),
            Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        };
    }

    let name = existing_name.unwrap_or_default();
    let mut doc = match pool.get_doc(DOCTYPE, &name).await {
        Ok(doc) => doc,
        Err(_) => return err(StatusCode::NOT_FOUND, "provider not found"),
    };

    // Write only what differs from the stored document.
    let mut changed: Vec<&str> = Vec::new();
    for (k, v) in fields {
        if !same_value(k, doc.get_field(k), &v) {
            doc.set_field(k, v);
            changed.push(k);
        }
    }
    if new_secret {
        doc.set_field("client_secret", json!(secret));
        if let Err(e) = orm::password::process_password_fields_for_save(
            &pool,
            DOCTYPE,
            &name,
            &site.config.encryption_key,
            &mut doc.fields,
        )
        .await
        {
            return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        }
        changed.push("client_secret");
    }
    if changed.is_empty() {
        return Json(json!({ "message": "no changes", "name": name, "changed": [] }))
            .into_response();
    }

    doc.modified = chrono::Utc::now();
    match pool.save_doc(&doc).await {
        Ok(_) => Json(json!({ "message": "provider updated", "name": name, "changed": changed }))
            .into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// `POST /admin/auth/toggle` — enable or disable a provider. Body: `{ name, enabled }`.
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
    if let Err((status, body)) = require_permission_manager(&state, &headers).await {
        return (status, body).into_response();
    }
    let pool = match resolve_site_pool(&state, &headers).map(|(_, p)| p) {
        Some(p) => p,
        None => return err(StatusCode::SERVICE_UNAVAILABLE, "no database pool"),
    };
    let name = text_of(body.get("name"));
    if name.is_empty() {
        return err(StatusCode::BAD_REQUEST, "name is required");
    }
    let Some(enabled) = body.get("enabled").and_then(as_flag) else {
        return err(StatusCode::BAD_REQUEST, "enabled is required");
    };
    let mut doc = match pool.get_doc(DOCTYPE, &name).await {
        Ok(doc) => doc,
        Err(_) => return err(StatusCode::NOT_FOUND, "provider not found"),
    };
    doc.set_field("enable_social_login", json!(enabled));
    doc.modified = chrono::Utc::now();
    match pool.save_doc(&doc).await {
        Ok(_) => Json(json!({ "message": if enabled == 1 { "provider enabled" } else { "provider disabled" } }))
            .into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// `POST /admin/auth/delete` — delete a provider and its stored secret. Body: `{ name }`.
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
    if let Err((status, body)) = require_permission_manager(&state, &headers).await {
        return (status, body).into_response();
    }
    let pool = match resolve_site_pool(&state, &headers).map(|(_, p)| p) {
        Some(p) => p,
        None => return err(StatusCode::SERVICE_UNAVAILABLE, "no database pool"),
    };
    let name = text_of(body.get("name"));
    if name.is_empty() {
        return err(StatusCode::BAD_REQUEST, "name is required");
    }
    match pool.exists(DOCTYPE, &name).await {
        Ok(false) => return err(StatusCode::NOT_FOUND, "provider not found"),
        Ok(true) => {}
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
    if let Err(e) = pool.delete_doc(DOCTYPE, &name).await {
        return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    if let Err(e) = pool
        .execute_sql(
            r#"DELETE FROM "__auth" WHERE doctype = 'Social Login Key' AND name = ?"#,
            vec![Value::String(name.clone())],
        )
        .await
    {
        tracing::warn!(provider = %name, error = %e, "failed to remove provider secret");
    }
    Json(json!({ "message": "provider deleted", "name": name })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrub_matches_frappe() {
        assert_eq!(scrub("Office 365"), "office_365");
        assert_eq!(scrub(" Sign-in With Microsoft "), "sign_in_with_microsoft");
    }

    #[test]
    fn unchanged_values_are_not_rewritten() {
        // JSON whitespace / key spacing must not count as a change.
        let stored = json!(r#"{"response_type": "code", "scope": "openid profile email"}"#);
        let new = json!(r#"{"response_type":"code","scope":"openid profile email"}"#);
        assert!(same_value("auth_url_data", Some(&stored), &new));
        let other = json!(r#"{"response_type":"code","scope":"openid"}"#);
        assert!(!same_value("auth_url_data", Some(&stored), &other));
        // enable flag: 1 / "1" / true are the same
        assert!(same_value("enable_social_login", Some(&json!("1")), &json!(1)));
        assert!(!same_value("enable_social_login", Some(&json!(1)), &json!(0)));
        // text: trimmed and null == empty
        assert!(same_value("api_endpoint", Some(&Value::Null), &json!("")));
        assert!(same_value("client_id", Some(&json!("abc")), &json!(" abc ")));
    }

    #[test]
    fn validate_rejects_bad_input() {
        assert!(validate(&json!({"authorize_url": "javascript:alert(1)"}), false).is_err());
        assert!(validate(&json!({"redirect_url": "//evil.example"}), false).is_err());
        assert!(validate(&json!({"redirect_url": "/api/method/x"}), false).is_ok());
        assert!(validate(&json!({"auth_url_data": "[1]"}), false).is_err());
        assert!(validate(&json!({"social_login_provider": "Nope"}), false).is_err());
        assert!(validate(&json!({"client_id": " "}), false).is_err());
        assert!(validate(&json!({"provider_name": "x"}), true).is_err());
    }

    #[test]
    fn update_with_no_fields_validates_to_nothing() {
        assert!(validate(&json!({"name": "office_365"}), false).unwrap().is_empty());
    }
}
