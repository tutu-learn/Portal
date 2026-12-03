//! Administrator session console at `/admin/sessions`.
//!
//! Lists every live session on the site and lets an Administrator / System
//! Manager revoke one session, all sessions for one user, or every session.
//!
//! Session ids are never emitted to the browser: each row carries a
//! [`session::session_ref`] digest instead. Mutation requests must carry
//! `X-Requested-With: XMLHttpRequest`, which a cross-site HTML form cannot set,
//! so the console is not a form-CSRF target.

use crate::handlers::permissions::require_permission_manager;
use crate::site::resolve_site_pool;
use crate::AppState;
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse, Json, Redirect, Response},
};
use serde_json::{json, Value};

const PAGE: &str = include_str!("admin_sessions.html");

fn err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

/// Mutation endpoints require an explicit XMLHttpRequest marker. A browser
/// cannot attach this header to a simple cross-site form POST, and a
/// cross-origin `fetch` would have to pass CORS first.
fn is_ui_request(headers: &HeaderMap) -> bool {
    headers
        .get("x-requested-with")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("XMLHttpRequest"))
        .unwrap_or(false)
}

/// `GET /admin/sessions` — the console page.
pub async fn page(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if crate::middleware::auth::authenticate_request(&state, &headers)
        .await
        .is_none()
    {
        return Redirect::temporary("/login?redirect-to=%2Fadmin%2Fsessions").into_response();
    }

    match require_permission_manager(&state, &headers).await {
        Ok(_) => Html(PAGE).into_response(),
        Err((status, body)) => (status, body).into_response(),
    }
}

/// `GET /admin/sessions/list` — every live session, without session ids.
pub async fn list(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err((status, body)) = require_permission_manager(&state, &headers).await {
        return (status, body).into_response();
    }

    let pool = match resolve_site_pool(&state, &headers).map(|(_, p)| p) {
        Some(p) => p,
        None => return err(StatusCode::SERVICE_UNAVAILABLE, "no database pool"),
    };

    let store = session::SessionStore::new();
    match store.list_all_sessions(&pool).await {
        Ok(sessions) => {
            let rows: Vec<Value> = sessions
                .iter()
                .map(|s| {
                    json!({
                        "ref": session::session_ref(&s.id),
                        "user": s.user,
                        "ip": s.data.get("session_ip").cloned().unwrap_or(Value::Null),
                        "user_agent": s.data.get("user_agent").cloned().unwrap_or(Value::Null),
                        "creation": s.data.get("creation").cloned().unwrap_or(Value::Null),
                        "last_updated": s.data.get("last_updated").cloned().unwrap_or(Value::Null),
                        "expires_at": s.expires_at.to_rfc3339(),
                    })
                })
                .collect();
            Json(json!({ "message": rows, "count": rows.len() })).into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// `POST /admin/sessions/kill` — revoke sessions.
///
/// Body is one of:
/// * `{"ref": "<session_ref>"}` — kill one session,
/// * `{"user": "<user>"}` — kill every session for a user,
/// * `{"all": true}` — kill every session (including the caller's).
pub async fn kill(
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
    let store = session::SessionStore::new();

    if body.get("all").and_then(Value::as_bool) == Some(true) {
        return match store.delete_all_sessions(&pool).await {
            Ok(()) => Json(json!({ "message": "all sessions cleared" })).into_response(),
            Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        };
    }

    if let Some(user) = body
        .get("user")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return match store.delete_user_sessions(&pool, user).await {
            Ok(()) => Json(json!({ "message": "sessions cleared", "user": user })).into_response(),
            Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        };
    }

    if let Some(reference) = body
        .get("ref")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return match store.delete_session_by_ref(&pool, reference).await {
            Ok(true) => Json(json!({ "message": "session killed" })).into_response(),
            Ok(false) => err(StatusCode::NOT_FOUND, "session not found or already expired"),
            Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        };
    }

    err(
        StatusCode::BAD_REQUEST,
        "ref, user, or all is required",
    )
}
