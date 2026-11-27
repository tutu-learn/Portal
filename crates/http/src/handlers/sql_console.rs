//! Admin SQL console: an SSMS-style page at `/admin/sql` plus its JSON API.
//!
//! Access (see [`orm::admin_sql::SqlAccess`]):
//! * `Administrator` / `System Manager` — everything, including secret tables.
//! * `SQL Executor` — browse, read, and run write/DDL statements.
//! * `SQL Viewer` — browse and run read-only queries.
//!
//! Disable entirely with `ANRI_SQL_CONSOLE=off`.

use crate::middleware::auth::authenticate_request;
use crate::site::resolve_site_pools;
use crate::AppState;
use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse, Json, Redirect, Response},
};
use orm::admin_sql::{self, RunOptions, SqlAccess};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

const PAGE: &str = include_str!("sql_console.html");

fn err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

/// Resolve the caller's console access, or the error response to send.
async fn resolve(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<(String, SqlAccess, Arc<orm::DomainPools>), Response> {
    if !admin_sql::console_enabled() {
        return Err(err(StatusCode::NOT_FOUND, "SQL console is disabled"));
    }
    let session = authenticate_request(state, headers)
        .await
        .ok_or_else(|| err(StatusCode::UNAUTHORIZED, "authentication required"))?;
    let (_, pools) = resolve_site_pools(state, headers)
        .ok_or_else(|| err(StatusCode::SERVICE_UNAVAILABLE, "no database pool"))?;

    let access = if session.user == "Administrator" {
        SqlAccess::Admin
    } else {
        let roles = state
            .permissions
            .get_roles(&pools.core(), &session.user)
            .await
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        if roles.iter().any(|r| r == "System Manager") {
            SqlAccess::Admin
        } else if roles.iter().any(|r| r == "SQL Executor") {
            SqlAccess::Executor
        } else if roles.iter().any(|r| r == "SQL Viewer") {
            SqlAccess::Viewer
        } else {
            return Err(err(
                StatusCode::FORBIDDEN,
                "permission denied: requires the SQL Viewer, SQL Executor or System Manager role",
            ));
        }
    };
    Ok((session.user, access, pools))
}

/// `GET /admin/sql` — the console page.
pub async fn page(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if authenticate_request(&state, &headers).await.is_none() && admin_sql::console_enabled() {
        return Redirect::temporary("/login?redirect-to=%2Fadmin%2Fsql").into_response();
    }
    match resolve(&state, &headers).await {
        Ok(_) => Html(PAGE).into_response(),
        Err(resp) => resp,
    }
}

/// `GET /admin/sql/schema` — who you are, what you may do, and which
/// databases exist.
pub async fn schema(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let (user, access, pools) = match resolve(&state, &headers).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    Json(json!({
        "user": user,
        "access": access,
        "can_write": access.can_write(),
        "databases": admin_sql::list_databases(&pools),
    }))
    .into_response()
}

/// `GET /admin/sql/objects?database=` — tables and views.
pub async fn objects(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let (_, access, pools) = match resolve(&state, &headers).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let db = q.get("database").map(String::as_str).unwrap_or("core");
    match admin_sql::list_objects(&pools, db, access).await {
        Ok(o) => Json(json!({ "objects": o })).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

/// `GET /admin/sql/columns?database=&table=` — columns and indexes.
pub async fn columns(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let (_, access, pools) = match resolve(&state, &headers).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let db = q.get("database").map(String::as_str).unwrap_or("core");
    let Some(table) = q.get("table") else {
        return err(StatusCode::BAD_REQUEST, "missing table");
    };
    match admin_sql::table_details(&pools, db, table, access).await {
        Ok(d) => Json(d).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

/// `POST /admin/sql/execute` — body `{database, sql, allow_write?, max_rows?}`.
///
/// Requires the `X-SQL-Console` header: a custom header forces a CORS
/// preflight, so a cross-site page cannot drive the console with the admin's
/// cookie.
pub async fn execute(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !headers.contains_key("x-sql-console") {
        return err(StatusCode::BAD_REQUEST, "missing X-SQL-Console header");
    }
    let (user, access, pools) = match resolve(&state, &headers).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let database = body.get("database").and_then(Value::as_str).unwrap_or("core");
    let sql = body.get("sql").and_then(Value::as_str).unwrap_or("");
    if sql.trim().is_empty() {
        return err(StatusCode::BAD_REQUEST, "empty query");
    }
    let opts = RunOptions {
        allow_write: body.get("allow_write").and_then(Value::as_bool).unwrap_or(false),
        max_rows: body
            .get("max_rows")
            .and_then(Value::as_u64)
            .map(|n| n.clamp(1, 50_000) as usize)
            .unwrap_or(1000),
        statement_timeout: Duration::from_secs(
            std::env::var("ANRI_SQL_CONSOLE_TIMEOUT_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(60),
        ),
    };
    if opts.allow_write && !access.can_write() {
        return err(StatusCode::FORBIDDEN, "write mode requires the SQL Executor role");
    }
    match admin_sql::run_script(&pools, database, sql, access, opts, &user).await {
        Ok(results) => Json(json!({ "results": results })).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}
