use crate::middleware::auth::authenticate_request;
use crate::site::resolve_site_pool;
use crate::AppState;
use axum::{
    extract::{Path, Query, State},
    http::{header::SET_COOKIE, HeaderValue, StatusCode},
    response::{IntoResponse, Json, Redirect, Response},
};
use log_engine::LogRecord;
use orm::FilterCondition;
use rust_apps_core::PageFixture;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use tracing::{info, warn};

/// Revoke every session belonging to a User and drop its cached roles.
///
/// Called after an account is disabled or deleted so existing `sid` cookies
/// stop authenticating immediately, not up to 24 hours later.
async fn contain_user_account(state: &AppState, pool: &orm::DatabasePool, user: &str) {
    if let Err(e) = session::SessionStore::new()
        .delete_user_sessions(pool, user)
        .await
    {
        warn!(
            user = %user,
            error = %e,
            "failed to revoke sessions for contained user"
        );
    }
    state.permissions.clear_roles_cache(user);
}

fn user_doc_is_enabled(doc: &orm::Document) -> bool {
    session::is_enabled_value(doc.fields.get("enabled"))
}

fn virtual_doctype_error(doctype: &str) -> (StatusCode, Json<Value>) {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        Json(json!({
            "error": format!("{} is a virtual DocType and is not backed by SQL", doctype),
            "message": "Use the dedicated desk endpoints for this DocType"
        })),
    )
}

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    #[serde(default)]
    pub fields: Option<String>,
    #[serde(default)]
    pub filters: Option<String>,
    #[serde(default)]
    pub order_by: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

pub async fn get_list(
    State(state): State<AppState>,
    Path(doctype): Path<String>,
    Query(q): Query<ListQuery>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    if doctype == "Kiff Log Entry" {
        return virtual_doctype_error(&doctype);
    }

    let (_site, pool) = match crate::site::resolve_site_pool(&state, &headers) {
        Some(sp) => sp,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({ "error": "no database pool" })),
            );
        }
    };

    let user = session_user_from_request(&state, &headers)
        .await
        .unwrap_or_else(|| "Guest".into());

    // Enforce row-level read permissions before running the query. Owner-only
    // read permissions are expressed as a query condition, so a blanket
    // has_permission(..., None) check would reject them incorrectly.
    let permission_conditions = match state
        .permissions
        .get_permission_query_conditions(&pool, &user, &doctype)
        .await
    {
        Ok(None) => None,
        Ok(Some(cond)) if cond == "1 = 0" => {
            return (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({ "error": "permission denied" })),
            );
        }
        Ok(Some(cond)) => Some(vec![cond]),
        Err(e) => return frappe_error_response(e),
    };

    let valid_columns = match pool.get_doctype_columns(&doctype).await {
        Ok(cols) => cols,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": format!("{}", e) })),
            );
        }
    };

    // Restrict list/report view columns by permlevel when metadata is available.
    let allowed_columns = if let Ok(meta) = state.metadata.get(&pool, &doctype).await {
        if let Ok(levels) = state
            .permissions
            .allowed_permlevels(&pool, &user, &doctype, "read")
            .await
        {
            let allowed = state.permissions.allowed_fields(&meta, &levels);
            valid_columns
                .intersection(&allowed)
                .cloned()
                .collect::<std::collections::HashSet<_>>()
        } else {
            valid_columns
        }
    } else {
        valid_columns
    };

    let fields = match q.fields {
        Some(s) => match validate_fields(&s, &allowed_columns) {
            Ok(f) if !f.is_empty() => Some(f),
            Ok(_) => None,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({ "error": e })),
                );
            }
        },
        None => None,
    };

    let order_by = match q.order_by {
        Some(s) => match parse_order_by(&s, &allowed_columns) {
            Ok(ob) => ob,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({ "error": e })),
                );
            }
        },
        None => None,
    };

    let filters = q.filters.as_deref().and_then(parse_filters);

    match pool
        .get_list(
            &doctype,
            filters,
            fields,
            order_by,
            permission_conditions,
            q.limit,
        )
        .await
    {
        Ok(docs) => (StatusCode::OK, Json(serde_json::json!({ "data": docs }))),
        Err(e) => frappe_error_response(e),
    }
}

fn validate_fields(
    raw: &str,
    valid: &std::collections::HashSet<String>,
) -> Result<Vec<String>, String> {
    // Frappe sends `fields` as either a comma-separated list or a JSON array
    // such as `["name","role_name"]`.
    let items: Vec<String> = if raw.trim().starts_with('[') {
        serde_json::from_str::<Vec<String>>(raw)
            .map_err(|e| format!("invalid fields JSON: {}", e))?
    } else {
        raw.split(',').map(|s| s.trim().to_string()).collect()
    };

    let mut fields = Vec::new();
    for field in items {
        if field.is_empty() {
            continue;
        }
        if !valid.contains(&field) {
            return Err(format!("invalid field: {}", field));
        }
        fields.push(field);
    }
    Ok(fields)
}

fn parse_order_by(
    raw: &str,
    valid: &std::collections::HashSet<String>,
) -> Result<Option<(String, bool)>, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }

    let mut parts = raw.split_whitespace();
    let field = parts
        .next()
        .ok_or_else(|| "order_by is empty".to_string())?;
    if !valid.contains(field) {
        return Err(format!("invalid order_by field: {}", field));
    }

    let mut desc = false;
    if let Some(dir) = parts.next() {
        match dir.to_ascii_uppercase().as_str() {
            "ASC" => desc = false,
            "DESC" => desc = true,
            _ => return Err(format!("invalid order_by direction: {}", dir)),
        }
    }

    if parts.next().is_some() {
        return Err("order_by must be '<field> [ASC|DESC]'".to_string());
    }

    Ok(Some((field.into(), desc)))
}

/// Parse a JSON filter dict into `FilterCondition` values, preserving
/// Frappe array-style operators such as `["in", ["a","b"]]` instead of
/// collapsing them to equality.
fn parse_filters(raw: &str) -> Option<HashMap<String, FilterCondition>> {
    serde_json::from_str::<HashMap<String, FilterCondition>>(raw).ok()
}

pub async fn get_doc(
    State(state): State<AppState>,
    Path((doctype, name)): Path<(String, String)>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    if doctype == "Kiff Log Entry" {
        return virtual_doctype_error(&doctype);
    }

    let (_site, pool) = match crate::site::resolve_site_pool(&state, &headers) {
        Some(sp) => sp,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({ "error": "no database pool" })),
            );
        }
    };

    let user = session_user_from_request(&state, &headers)
        .await
        .unwrap_or_else(|| "Guest".into());

    match pool.get_doc(&doctype, &name).await {
        Ok(mut doc) => {
            match state
                .permissions
                .has_permission(&pool, &user, &doctype, "read", Some(&doc))
                .await
            {
                Ok(true) => {
                    // Enforce field-level / permlevel read restrictions.
                    if let Ok(meta) = state.metadata.get(&pool, &doctype).await {
                        if let Ok(levels) = state
                            .permissions
                            .allowed_permlevels(&pool, &user, &doctype, "read")
                            .await
                        {
                            state
                                .permissions
                                .filter_readable_fields(&mut doc, &meta, &levels);
                        }
                    }
                    (StatusCode::OK, Json(serde_json::json!({ "data": doc })))
                }
                Ok(false) => (
                    StatusCode::FORBIDDEN,
                    Json(serde_json::json!({ "error": "permission denied" })),
                ),
                Err(e) => frappe_error_response(e),
            }
        }
        Err(e) => {
            let is_not_found = matches!(e, error::RuntimeError::NotFound(_));
            let (status, body) = frappe_error_response(e);
            if is_not_found {
                (StatusCode::NOT_FOUND, body)
            } else {
                (status, body)
            }
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct InsertBody {
    #[serde(flatten)]
    pub fields: HashMap<String, Value>,
}

pub async fn insert_doc(
    State(state): State<AppState>,
    Path(doctype): Path<String>,
    headers: axum::http::HeaderMap,
    Json(body): Json<InsertBody>,
) -> impl IntoResponse {
    if doctype == "Kiff Log Entry" {
        return virtual_doctype_error(&doctype);
    }

    let (site, pool) = match crate::site::resolve_site_pool(&state, &headers) {
        Some(sp) => sp,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({ "error": "no database pool" })),
            );
        }
    };

    let user = session_user_from_request(&state, &headers)
        .await
        .unwrap_or_else(|| "Guest".into());
    match state
        .permissions
        .has_permission(&pool, &user, &doctype, "create", None)
        .await
    {
        Ok(true) => {}
        Ok(false) => {
            return (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({ "error": "permission denied" })),
            );
        }
        Err(e) => return frappe_error_response(e),
    }

    // Try the native ORM first. Rust app DocTypes are fully supported there and
    // this avoids the Python path returning a fake success without persisting
    // when the real Frappe controller cannot handle the DocType.
    let is_user_doctype = doctype == "User";
    let mut doc = orm::Document::new(doctype.clone(), uuid::Uuid::new_v4().to_string());
    for (k, v) in body.fields.clone() {
        doc.set_field(k, v);
    }
    // Honor DocType `autoname = "field:<fieldname>"` instead of a random UUID.
    if let Some(named) = autoname_field_value(&pool, &doctype, &doc.fields).await {
        doc.name = named;
    }
    // Password fields are stored as dummy placeholders in the data table,
    // with the real secret Fernet-encrypted in __auth.
    if let Err(e) = orm::password::process_password_fields_for_save(
        &pool,
        &doctype,
        &doc.name,
        &site.config.encryption_key,
        &mut doc.fields,
    )
    .await
    {
        return frappe_error_response(e);
    }
    match pool.insert_doc(&doc).await {
        Ok(name) => {
            if is_user_doctype {
                state.permissions.clear_roles_cache(&name);
            }
            return (
                StatusCode::CREATED,
                Json(serde_json::json!({ "data": { "name": name } })),
            );
        }
        Err(e) => {
            warn!(
                doctype = %doctype,
                error = %e,
                "native ORM insert failed, falling back to Python frappe.client.insert"
            );
        }
    }

    // Fall back to the real Frappe Document.insert() path for core DocTypes
    // that need controllers/validation hooks the native ORM does not provide.
    let mut py_doc = body.fields;
    py_doc.insert(
        "doctype".to_string(),
        serde_json::Value::String(doctype.clone()),
    );
    let mut params = std::collections::HashMap::new();
    params.insert(
        "doc".to_string(),
        serde_json::Value::Object(py_doc.into_iter().collect()),
    );

    match call_rust_or_python_method(&state, "frappe.client.insert", params, &headers).await {
        Ok(MethodResponse::Json(value)) => {
            let payload = value.get("message").cloned().unwrap_or(value);
            (
                StatusCode::CREATED,
                Json(serde_json::json!({ "data": payload })),
            )
        }
        Ok(_) => (
            StatusCode::CREATED,
            Json(serde_json::json!({ "message": "created" })),
        ),
        Err(e) => frappe_error_response(e),
    }
}

pub async fn update_doc(
    State(state): State<AppState>,
    Path((doctype, name)): Path<(String, String)>,
    headers: axum::http::HeaderMap,
    Json(body): Json<HashMap<String, Value>>,
) -> impl IntoResponse {
    if doctype == "Kiff Log Entry" {
        return virtual_doctype_error(&doctype);
    }

    let (site, pool) = match crate::site::resolve_site_pool(&state, &headers) {
        Some(sp) => sp,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({ "error": "no database pool" })),
            );
        }
    };

    let user = session_user_from_request(&state, &headers)
        .await
        .unwrap_or_else(|| "Guest".into());

    // Try native ORM update first so Rust app DocTypes persist reliably.
    match pool.get_doc(&doctype, &name).await {
        Ok(mut doc) => {
            match state
                .permissions
                .has_permission(&pool, &user, &doctype, "write", Some(&doc))
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    return (
                        StatusCode::FORBIDDEN,
                        Json(serde_json::json!({ "error": "permission denied" })),
                    );
                }
                Err(e) => return frappe_error_response(e),
            }

            for (k, v) in body.clone() {
                doc.set_field(k, v);
            }
            // Password fields are stored as dummy placeholders in the data
            // table, with the real secret Fernet-encrypted in __auth.
            if let Err(e) = orm::password::process_password_fields_for_save(
                &pool,
                &doctype,
                &name,
                &site.config.encryption_key,
                &mut doc.fields,
            )
            .await
            {
                return frappe_error_response(e);
            }
            match pool.save_doc(&doc).await {
                Ok(_) => {
                    if doctype == "User" {
                        if user_doc_is_enabled(&doc) {
                            state.permissions.clear_roles_cache(&name);
                        } else {
                            contain_user_account(&state, &pool, &name).await;
                        }
                    }
                    return (StatusCode::OK, Json(serde_json::json!({ "data": doc })));
                }
                Err(e) => {
                    warn!(
                        doctype = %doctype,
                        name = %name,
                        error = %e,
                        "native ORM update failed, falling back to Python frappe.client.save"
                    );
                }
            }
        }
        Err(error::RuntimeError::NotFound(_)) => {
            // Document does not exist; Python path cannot save it either.
            let (_status, body) = frappe_error_response(error::RuntimeError::NotFound(format!(
                "{} {} not found",
                doctype, name
            )));
            return (StatusCode::NOT_FOUND, body);
        }
        Err(e) => {
            warn!(
                doctype = %doctype,
                name = %name,
                error = %e,
                "native ORM get_doc failed, falling back to Python frappe.client.save"
            );
        }
    }

    // Fall back to the real Frappe Document.save() path for core DocTypes that
    // need controllers/validation hooks the native ORM does not provide.
    let mut get_params = std::collections::HashMap::new();
    get_params.insert(
        "doctype".to_string(),
        serde_json::Value::String(doctype.clone()),
    );
    get_params.insert("name".to_string(), serde_json::Value::String(name.clone()));

    let mut full_doc =
        match call_rust_or_python_method(&state, "frappe.client.get", get_params, &headers).await {
            Ok(MethodResponse::Json(value)) => value.get("message").cloned().unwrap_or(value),
            Ok(_) => serde_json::Value::Object(Default::default()),
            Err(error::RuntimeError::Python(_)) => serde_json::Value::Object(Default::default()),
            Err(e) => return frappe_error_response(e),
        };

    if let serde_json::Value::Object(ref mut map) = full_doc {
        for (k, v) in body {
            map.insert(k, v);
        }
    }

    let mut save_params = std::collections::HashMap::new();
    save_params.insert("doc".to_string(), full_doc);

    match call_rust_or_python_method(&state, "frappe.client.save", save_params, &headers).await {
        Ok(MethodResponse::Json(value)) => {
            let payload = value.get("message").cloned().unwrap_or(value);
            if doctype == "User" {
                if session::is_enabled_value(payload.get("enabled")) {
                    state.permissions.clear_roles_cache(&name);
                } else {
                    contain_user_account(&state, &pool, &name).await;
                }
            }
            (StatusCode::OK, Json(serde_json::json!({ "data": payload })))
        }
        Ok(_) => {
            if doctype == "User" {
                state.permissions.clear_roles_cache(&name);
            }
            (
                StatusCode::OK,
                Json(serde_json::json!({ "message": "updated" })),
            )
        }
        Err(e) => frappe_error_response(e),
    }
}

async fn delete_doc_inner(
    state: &AppState,
    doctype: &str,
    name: &str,
    headers: &axum::http::HeaderMap,
) -> (StatusCode, Json<Value>) {
    // Try real Frappe Document.delete() first so Password fields are cleaned
    // up from __auth and document hooks run. Fall back to the native ORM
    // delete if Python is unavailable.
    let mut params = std::collections::HashMap::new();
    params.insert(
        "doctype".to_string(),
        serde_json::Value::String(doctype.to_string()),
    );
    params.insert(
        "name".to_string(),
        serde_json::Value::String(name.to_string()),
    );

    match call_rust_or_python_method(state, "frappe.client.delete", params, headers).await {
        Ok(_) => {
            if doctype == "User" {
                if let Some((_site, pool)) = crate::site::resolve_site_pool(state, headers) {
                    contain_user_account(state, &pool, name).await;
                }
            }
            return (
                StatusCode::OK,
                Json(serde_json::json!({ "message": "deleted" })),
            );
        }
        Err(error::RuntimeError::Python(_)) => {
            // Python failed; fall through to native delete rather than returning
            // the error immediately. Some DocType controllers may not yet load
            // cleanly under the shim, but the row should still be removable.
        }
        Err(e) => return frappe_error_response(e),
    }

    // Python path failed. Before falling back to the native ORM delete,
    // enforce Frappe-style delete permission so the fallback cannot be used
    // to bypass permission checks.
    let user = match authenticate_request(state, headers).await {
        Some(u) => u.user,
        None => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({ "error": "unauthorized" })),
            )
        }
    };

    let pool = crate::site::resolve_site_pool(state, headers).map(|(_, p)| p);
    match pool {
        Some(pool) => {
            let doc = pool.get_doc(doctype, name).await.ok();
            match state
                .permissions
                .has_permission(&pool, &user, doctype, "delete", doc.as_ref())
                .await
            {
                Ok(true) => match pool.delete_doc(doctype, name).await {
                    Ok(_) => {
                        if doctype == "User" {
                            contain_user_account(state, &pool, name).await;
                        }
                        (
                            StatusCode::OK,
                            Json(serde_json::json!({ "message": "deleted" })),
                        )
                    }
                    Err(e) => (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({ "error": format!("{}", e) })),
                    ),
                },
                Ok(false) => (
                    StatusCode::FORBIDDEN,
                    Json(serde_json::json!({ "error": "permission denied" })),
                ),
                Err(e) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({ "error": format!("{}", e) })),
                ),
            }
        }
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "error": "no database pool" })),
        ),
    }
}

pub async fn delete_doc(
    State(state): State<AppState>,
    Path((doctype, name)): Path<(String, String)>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    if doctype == "Kiff Log Entry" {
        return virtual_doctype_error(&doctype);
    }

    delete_doc_inner(&state, &doctype, &name, &headers).await
}

/// Native Rust implementation of frappe.desk.desk_page.getpage.
/// Loads page metadata and assets from JSON/files in apps/frappe/frappe/*/page/
/// so the desk can render pages such as the permission manager.
pub async fn getpage(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let name = params.get("name").cloned().unwrap_or_default();
    getpage_response(&state, &name, &headers).await
}

pub async fn getpage_post(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    crate::extract::AnyBody(body): crate::extract::AnyBody,
) -> impl IntoResponse {
    let name = extract_name_from_body(body);
    getpage_response(&state, &name, &headers).await
}

fn extract_name_from_body(body: Value) -> String {
    match body {
        Value::Object(mut map) => {
            if let Some(Value::String(name)) = map.remove("name") {
                return name;
            }
            if let Some(args) = map.remove("args") {
                return match args {
                    Value::String(s) => serde_json::from_str::<HashMap<String, Value>>(&s)
                        .ok()
                        .and_then(|mut m| m.remove("name"))
                        .and_then(|v| match v {
                            Value::String(s) => Some(s),
                            _ => None,
                        })
                        .unwrap_or_default(),
                    Value::Object(mut m) => m
                        .remove("name")
                        .and_then(|v| match v {
                            Value::String(s) => Some(s),
                            _ => None,
                        })
                        .unwrap_or_default(),
                    _ => String::new(),
                };
            }
            String::new()
        }
        _ => String::new(),
    }
}

async fn getpage_response(
    state: &AppState,
    name: &str,
    headers: &axum::http::HeaderMap,
) -> (StatusCode, Json<Value>) {
    let user = session_user_from_request(state, headers).await;

    // Basic permission check: require an authenticated user. Pages with role
    // restrictions are checked below.
    let user = match user {
        Some(u) => u,
        None => {
            return (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({ "exc": "Not permitted" })),
            );
        }
    };

    match load_page(state, name, &user, headers).await {
        Ok(doc) => {
            let mut resp = serde_json::Map::new();
            resp.insert("docs".to_string(), serde_json::Value::Array(vec![doc]));
            (StatusCode::OK, Json(serde_json::Value::Object(resp)))
        }
        Err(ref e) if e == "not_permitted" => (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({ "exc": "Not permitted" })),
        ),
        Err(ref e) if e.starts_with("page json not found") => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": format!("{}", e) })),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": format!("{}", e) })),
        ),
    }
}

async fn load_page(
    state: &AppState,
    name: &str,
    user: &str,
    headers: &axum::http::HeaderMap,
) -> Result<serde_json::Value, String> {
    // Try Rust app fixtures first. These are loaded into memory at startup so
    // pages work even when the app's source tree is not deployed.
    for fixture in state.rust_apps.all_pages() {
        if fixture.name == name {
            return load_page_from_fixture(state, user, &fixture, headers).await;
        }
    }

    // Fall back to on-disk JSON for Frappe core pages.
    load_page_from_json(state, name, user, headers).await
}

async fn load_page_from_fixture(
    state: &AppState,
    user: &str,
    fixture: &PageFixture,
    headers: &axum::http::HeaderMap,
) -> Result<serde_json::Value, String> {
    let mut doc: serde_json::Value =
        serde_json::from_str(&fixture.json).map_err(|e| format!("parse error: {}", e))?;

    check_page_roles(state, &doc, user, headers).await?;

    let mut script = build_page_script(&fixture.templates, &fixture.script);
    if script.trim().is_empty() && !fixture.standalone_url.is_empty() {
        script = standalone_redirect_script(&fixture.name, &fixture.standalone_url);
    }

    if let serde_json::Value::Object(ref mut map) = doc {
        map.insert("script".to_string(), serde_json::Value::String(script));
        map.insert(
            "style".to_string(),
            serde_json::Value::String(fixture.style.clone()),
        );
    }

    Ok(doc)
}

fn extract_page_roles(doc: &serde_json::Value) -> Vec<String> {
    doc.get("roles")
        .and_then(|r| r.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.get("role").and_then(|r| r.as_str()).map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

async fn check_page_roles(
    state: &AppState,
    doc: &serde_json::Value,
    user: &str,
    headers: &axum::http::HeaderMap,
) -> Result<(), String> {
    let allowed_roles = extract_page_roles(doc);
    if !allowed_roles.is_empty() && user != "Administrator" {
        let user_roles = get_user_roles(state, user, headers).await;
        let has_role = user_roles.iter().any(|r| allowed_roles.contains(r));
        if !has_role {
            return Err("not_permitted".into());
        }
    }
    Ok(())
}

fn build_page_script(templates: &HashMap<String, String>, script: &str) -> String {
    let mut template_script = String::new();
    for (filename, content) in templates {
        template_script.push_str(&html_to_js_template(filename, content));
    }
    format!("{}{}", template_script, script)
}

/// Desk page script that hands the route off to the app's standalone page.
/// Mirrors the hand-written `frappe.pages['<name>'].on_page_load` redirects
/// previously shipped per page as `.js` fixtures.
fn standalone_redirect_script(page_name: &str, url: &str) -> String {
    format!(
        "frappe.pages['{page_name}'].on_page_load = function(wrapper) {{\n    window.location.replace('{url}');\n}};\n"
    )
}

async fn load_page_from_json(
    state: &AppState,
    name: &str,
    user: &str,
    headers: &axum::http::HeaderMap,
) -> Result<serde_json::Value, String> {
    let scrubbed = name.to_lowercase().replace(" ", "_").replace("-", "_");

    let mut page_path = None;

    // 1. Standard Frappe app pages.
    let frappe_base = PathBuf::from("apps/frappe/frappe");
    if let Ok(entries) = std::fs::read_dir(&frappe_base) {
        for entry in entries.flatten() {
            let path = entry
                .path()
                .join("page")
                .join(&scrubbed)
                .join(format!("{}.json", scrubbed));
            if path.exists() {
                page_path = Some(path);
                break;
            }
        }
    }

    // 2. Project-specific Rust app pages.
    if page_path.is_none() {
        let custom_bases: Vec<PathBuf> = vec![PathBuf::from("crates/kiff_logger/src/pages")];
        for base in custom_bases {
            let path = base.join(&scrubbed).join(format!("{}.json", scrubbed));
            if path.exists() {
                page_path = Some(path);
                break;
            }
        }
    }

    let path = page_path.ok_or_else(|| format!("page json not found for {}", name))?;
    let content = tokio::fs::read_to_string(&path)
        .await
        .map_err(|e| format!("read error: {}", e))?;
    let mut doc: serde_json::Value =
        serde_json::from_str(&content).map_err(|e| format!("parse error: {}", e))?;

    check_page_roles(state, &doc, user, headers).await?;

    // Load assets from the page directory.
    let dir = path.parent().unwrap().to_path_buf();
    let js_path = dir.join(format!("{}.js", scrubbed));
    let css_path = dir.join(format!("{}.css", scrubbed));

    // Convert any .html templates in the page directory into frappe.templates
    // entries, matching Frappe's Page.load_assets behaviour. This lets page
    // scripts call frappe.render_template("<name>", {}) without the template
    // needing to be bundled into a desk asset bundle.
    let mut templates: HashMap<String, String> = HashMap::new();
    let mut entries = tokio::fs::read_dir(&dir)
        .await
        .map_err(|e| format!("read dir error: {}", e))?;
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) == Some("html") {
            let content = tokio::fs::read_to_string(&path)
                .await
                .map_err(|e| format!("read html error: {}", e))?;
            let filename = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            templates.insert(filename.to_string(), content);
        }
    }

    let script = tokio::fs::read_to_string(&js_path)
        .await
        .unwrap_or_default();
    let style = tokio::fs::read_to_string(&css_path)
        .await
        .unwrap_or_default();

    let script = build_page_script(&templates, &script);

    if let serde_json::Value::Object(ref mut map) = doc {
        map.insert("script".to_string(), serde_json::Value::String(script));
        map.insert("style".to_string(), serde_json::Value::String(style));
    }

    Ok(doc)
}

/// Convert HTML template content into a `frappe.templates` JS assignment,
/// mirroring Frappe's `frappe.build.html_to_js_template`.
fn html_to_js_template(name: &str, content: &str) -> String {
    let scrubbed = scrub_html_template(content);
    format!("frappe.templates[\"{}\"] = '{}';\n", name, scrubbed)
}

/// Scrub HTML template content so it can safely live inside a single-quoted
/// JavaScript string. Whitespace is collapsed, HTML comments are removed, and
/// characters that would break the JS string are escaped.
fn scrub_html_template(content: &str) -> String {
    let mut result = String::with_capacity(content.len());
    let mut in_comment = false;
    let mut chars = content.chars().peekable();

    while let Some(c) = chars.next() {
        if in_comment {
            if c == '-' && chars.peek() == Some(&'-') {
                chars.next();
                if chars.peek() == Some(&'>') {
                    chars.next();
                    in_comment = false;
                }
            }
            continue;
        }

        if c == '<' && chars.peek() == Some(&'!') {
            chars.next();
            if chars.peek() == Some(&'-') {
                chars.next();
                if chars.peek() == Some(&'-') {
                    chars.next();
                    in_comment = true;
                    continue;
                }
                result.push('<');
                result.push('!');
                result.push('-');
                continue;
            }
            result.push('<');
            result.push('!');
            continue;
        }

        if c.is_whitespace() {
            result.push(' ');
            while chars.peek().map(|c| c.is_whitespace()).unwrap_or(false) {
                chars.next();
            }
        } else if c == '\\' {
            result.push_str("\\\\");
        } else if c == '\'' {
            result.push_str("\\'");
        } else {
            result.push(c);
        }
    }

    result
}

async fn get_user_roles(
    state: &AppState,
    user: &str,
    headers: &axum::http::HeaderMap,
) -> Vec<String> {
    let pool = crate::site::resolve_site_pool(state, headers).map(|(_, p)| p);
    match pool {
        Some(pool) => state
            .permissions
            .get_roles(&pool, user)
            .await
            .unwrap_or_default(),
        None => {
            // Fallback for tests / no-pool scenarios.
            if user == "Administrator" {
                vec![
                    "Administrator".into(),
                    "System Manager".into(),
                    "All".into(),
                ]
            } else {
                vec!["All".into()]
            }
        }
    }
}

fn is_privileged_log_user(user: &str, roles: &[String]) -> bool {
    user == "Administrator"
        || roles
            .iter()
            .any(|r| r == "Administrator" || r == "System Manager")
}

async fn get_sebrus_log_viewer_services(
    state: &AppState,
    user: &str,
    headers: &axum::http::HeaderMap,
) -> Vec<String> {
    let Some((_, pool)) = crate::site::resolve_site_pool(state, headers) else {
        return Vec::new();
    };
    let Ok(doc) = pool.get_doc("User", user).await else {
        return Vec::new();
    };
    doc.get_field("sebrus_log_viewer_service")
        .and_then(|v| v.as_array())
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    row.get("log_service")
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
}

/// Restrict log queries for users that only have the "Sebrus Log Viewer" role.
/// Such users may only see logs whose service is one of those configured on
/// their User record, and framework logs (service starting with "frappe") are
/// always excluded.
async fn apply_sebrus_log_viewer_filter(
    state: &AppState,
    user: &str,
    headers: &axum::http::HeaderMap,
    query: &str,
) -> String {
    let roles = get_user_roles(state, user, headers).await;
    if is_privileged_log_user(user, &roles) {
        return query.to_string();
    }
    if !roles.iter().any(|r| r == "Sebrus Log Viewer") {
        return query.to_string();
    }

    let services = get_sebrus_log_viewer_services(state, user, headers).await;
    if services.is_empty() {
        // Role is present but no service configured: deny all log access.
        return "NOT service:*".to_string();
    }

    let base = if query == "*" || query.trim().is_empty() {
        String::new()
    } else {
        format!("({})", query)
    };

    let service_clause = if services.len() == 1 {
        format!(r#"service:"{}""#, services[0].replace('"', "\\\""))
    } else {
        let joined = services
            .iter()
            .map(|s| format!(r#""{}""#, s.replace('"', "\\\"")))
            .collect::<Vec<_>>()
            .join(" OR ");
        format!("service:({})", joined)
    };

    let parts: Vec<String> = vec![base, service_clause, "NOT service:frappe*".to_string()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();

    parts.join(" AND ")
}

/// Native Rust implementation of frappe.desk.form.load.getdoc.
/// Loads a single document (with child tables and __onload data) from the
/// native ORM so forms that rely on controller onload data work even when the
/// Python bridge cannot run the DocType controller cleanly.
pub async fn getdoc_native(
    State(state): State<AppState>,
    Query(params): Query<HashMap<String, String>>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let doctype = params.get("doctype").cloned().unwrap_or_default();
    let name = params.get("name").cloned().unwrap_or_default();

    if doctype == "Kiff Log Entry" {
        return get_kiff_log_doc(state, &name, &headers).await;
    }

    // New/unsaved documents are named `new-<scrubbed>-<random>`. Return a blank
    // document with field defaults so the Desk form builder can render without
    // hitting a 404 for a row that does not exist yet.
    if is_new_doc_name(&name) {
        return getdoc_new(state, &doctype, &name, &headers).await;
    }

    let pool = crate::site::resolve_site_pool(&state, &headers).map(|(_, p)| p);
    match pool {
        Some(pool) => match pool.get_doc(&doctype, &name).await {
            Ok(mut doc) => {
                let user = authenticate_request(&state, &headers).await.map(|u| u.user);

                // Enforce read permission on the document itself. Without this
                // gate, any authenticated user could read every DocType
                // (shareholder records, transfer cases, AGM ballots with their
                // vote choices, notifications, …) through this Desk-compatible
                // endpoint, bypassing the role checks the portal API methods
                // apply. `has_permission` denies when no DocPerm grants read.
                let effective_user = user.clone().unwrap_or_else(|| "Guest".into());
                let read_allowed = state
                    .permissions
                    .has_permission(&pool, &effective_user, &doctype, "read", Some(&doc))
                    .await
                    .unwrap_or(false);
                if !read_allowed {
                    return (
                        StatusCode::FORBIDDEN,
                        Json(serde_json::json!({ "error": "permission denied" })),
                    );
                }

                // Whitelisted framework DocTypes may rely on controller ``onload``
                // data that the native ORM does not produce (e.g. User.onload
                // populates __onload.all_modules for the "Allow Modules" UI).
                // Bridge to the Python controller when possible and fall back to
                // the native ORM's onload injection on failure.
                if matches!(doctype.as_str(), "User" | "Workspace" | "Module Profile") {
                    if let Ok(doc_value) = serde_json::to_value(&doc) {
                        match anri_core::document::run_onload(&doctype, &doc_value, user.as_deref())
                        {
                            Ok(onload) => {
                                // Only overwrite the native ORM fallback when
                                // the controller actually produced onload data.
                                if let Some(map) = onload.as_object() {
                                    if !map.is_empty() {
                                        doc.set_field("__onload", onload);
                                    }
                                }
                            }
                            Err(e) => {
                                warn!(
                                    doctype = %doctype,
                                    name = %name,
                                    error = %e,
                                    "Python onload bridge failed, keeping native fallback"
                                );
                            }
                        }
                    }
                }

                let permissions = if let Some(ref user) = user {
                    let ptypes = vec![
                        "read", "write", "create", "delete", "submit", "cancel", "select",
                        "report", "export", "import", "print", "email", "share",
                    ];
                    let mut perms = serde_json::Map::new();
                    for ptype in ptypes {
                        let allowed = state
                            .permissions
                            .has_permission(&pool, user, &doctype, ptype, Some(&doc))
                            .await
                            .unwrap_or(false);
                        perms.insert(ptype.to_string(), json!(if allowed { 1 } else { 0 }));
                    }
                    Value::Object(perms)
                } else {
                    Value::Object(serde_json::Map::new())
                };

                let docinfo = json!({
                    "doctype": doctype,
                    "name": name,
                    "attachments": [],
                    "communications": [],
                    "automated_messages": [],
                    "versions": [],
                    "assignments": [],
                    "permissions": permissions,
                    "shared": [],
                    "views": [],
                    "additional_timeline_content": [],
                    "milestones": [],
                    "is_document_followed": false,
                    "tags": [],
                    "document_email": Value::Null,
                    "custom_perm_types": [],
                    "comments": [],
                    "assignment_logs": [],
                    "attachment_logs": [],
                    "user_info": {},
                });
                let mut resp = serde_json::Map::new();
                resp.insert("docs".to_string(), json!([doc]));
                resp.insert("docinfo".to_string(), docinfo);
                (StatusCode::OK, Json(Value::Object(resp)))
            }
            Err(error::RuntimeError::NotFound(_)) => {
                let (_status, body) = frappe_error_response(error::RuntimeError::NotFound(
                    format!("{} {} not found", doctype, name),
                ));
                (StatusCode::NOT_FOUND, body)
            }
            Err(e) => frappe_error_response(e),
        },
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "no database pool" })),
        ),
    }
}

fn is_new_doc_name(name: &str) -> bool {
    name.starts_with("new-")
}

/// Resolve DocType `autoname = "field:<fieldname>"` to a document name taken
/// from the given fields (e.g. Sebrus Client is named by `client_name`).
/// Returns `None` for other autoname rules or a missing/empty field value.
async fn autoname_field_value(
    pool: &orm::DatabasePool,
    doctype: &str,
    fields: &HashMap<String, Value>,
) -> Option<String> {
    let rule: String = pool
        .execute_sql(
            r#"SELECT autoname FROM "doctype" WHERE name = ?"#,
            vec![Value::String(doctype.into())],
        )
        .await
        .ok()?
        .into_iter()
        .next()
        .and_then(|mut r| r.remove("autoname"))
        .and_then(|v| v.as_str().map(String::from))?;
    let field = rule.strip_prefix("field:")?;
    fields
        .get(field)
        .and_then(|v| v.as_str().map(String::from))
        .filter(|s| !s.trim().is_empty())
}

/// Build a blank document for a new/unsaved record, applying field defaults
/// from the doctype metadata so Desk forms render correctly.
fn blank_doc_with_defaults(
    doctype: &str,
    name: &str,
    meta: &serde_json::Value,
    owner: &str,
) -> orm::Document {
    let mut doc = orm::Document::new(doctype, name);
    doc.owner = owner.into();
    // Frappe Desk relies on these UI-state flags to treat the document as
    // editable/unsaved and to wire up the Save action correctly.
    doc.set_field("__islocal", 1);
    doc.set_field("__unsaved", 1);
    doc.set_field("idx", 0);
    if let Some(fields) = meta.get("fields").and_then(|f| f.as_array()) {
        for field in fields {
            let fieldname = field
                .get("fieldname")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            if fieldname.is_empty() {
                continue;
            }
            if let Some(default) = field.get("default").and_then(|v| v.as_str()) {
                doc.set_field(fieldname, default);
            }
        }
    }
    doc
}

async fn getdoc_new(
    state: AppState,
    doctype: &str,
    name: &str,
    headers: &axum::http::HeaderMap,
) -> (StatusCode, Json<Value>) {
    let pool = crate::site::resolve_site_pool(&state, headers).map(|(_, p)| p);
    let meta = match load_doctype_metadata(&state, doctype, "", pool.as_ref()).await {
        Ok(docs) => docs.into_iter().next().unwrap_or_else(|| json!({})),
        Err(_) => json!({}),
    };

    let user = authenticate_request(&state, headers).await.map(|u| u.user);
    let owner = user.as_deref().unwrap_or("Administrator");

    let doc = blank_doc_with_defaults(doctype, name, &meta, owner);

    let permissions = if let (Some(ref pool), Some(ref user)) = (&pool, &user) {
        let ptypes = vec![
            "read", "write", "create", "delete", "submit", "cancel", "select", "report", "export",
            "import", "print", "email", "share",
        ];
        let mut perms = serde_json::Map::new();
        for ptype in ptypes {
            let allowed = state
                .permissions
                .has_permission(pool, user, doctype, ptype, Some(&doc))
                .await
                .unwrap_or(false);
            perms.insert(ptype.to_string(), json!(if allowed { 1 } else { 0 }));
        }
        Value::Object(perms)
    } else {
        Value::Object(serde_json::Map::new())
    };

    let docinfo = json!({
        "doctype": doctype,
        "name": name,
        "attachments": [],
        "communications": [],
        "automated_messages": [],
        "versions": [],
        "assignments": [],
        "permissions": permissions,
        "shared": [],
        "views": [],
        "additional_timeline_content": [],
        "milestones": [],
        "is_document_followed": false,
        "tags": [],
        "document_email": Value::Null,
        "custom_perm_types": [],
        "comments": [],
        "assignment_logs": [],
        "attachment_logs": [],
        "user_info": {},
    });

    let mut resp = serde_json::Map::new();
    resp.insert("docs".to_string(), json!([doc]));
    resp.insert("docinfo".to_string(), docinfo);
    (StatusCode::OK, Json(Value::Object(resp)))
}

/// Native Rust implementation of frappe.desk.form.load.getdoctype.
/// Loads doctype metadata from Rust app fixtures (in-memory) or JSON files in
/// apps/frappe/frappe/*/doctype/, instead of relying on the Python bridge and
/// missing DB tables.
pub async fn getdoctype_native(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let doctype = params.get("doctype").cloned().unwrap_or_default();
    let _with_parent = params.get("with_parent").map(|s| s == "1").unwrap_or(false);
    let cached_timestamp = params.get("cached_timestamp").cloned().unwrap_or_default();

    let pool = crate::site::resolve_site_pool(&state, &headers)
        .map(|(_, p)| p)
        .or_else(|| state.pools.iter().next().map(|e| e.value().core().clone()));

    match load_doctype_metadata(&state, &doctype, &cached_timestamp, pool.as_ref()).await {
        Ok(docs) => {
            let mut resp = serde_json::Map::new();
            resp.insert("docs".to_string(), serde_json::Value::Array(docs));
            resp.insert(
                "user_settings".to_string(),
                serde_json::Value::String("{}".into()),
            );
            (StatusCode::OK, Json(serde_json::Value::Object(resp)))
        }
        Err(ref e) if e == "use_cache" => {
            let mut resp = serde_json::Map::new();
            resp.insert(
                "message".to_string(),
                serde_json::Value::String("use_cache".into()),
            );
            resp.insert("docs".to_string(), serde_json::json!([]));
            resp.insert(
                "user_settings".to_string(),
                serde_json::Value::String("{}".into()),
            );
            (StatusCode::OK, Json(serde_json::Value::Object(resp)))
        }
        Err(ref e) if e.starts_with("doctype json not found") => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": format!("{}", e) })),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": format!("{}", e) })),
        ),
    }
}

/// Native schema-discovery endpoint: returns the column definitions of every
/// DocType (optionally filtered with `?doctype=<name>`), metadata only — no
/// document data, so no PII. The response maps each DocType name to its
/// standard columns and schema fields, mirroring the shape of
/// `scripts/dump_column_names.py` output.
///
/// Access follows read permission on the DocType meta doctype: Administrator
/// and System Manager have that from the fixture defaults, and the Audit
/// Developer/Auditor roles via their wildcard read grant. Everyone else gets
/// 403, so integrations can discover schemas of empty tables without row
/// access.
pub async fn getdoctype_columns_native(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let filter = params
        .get("doctype")
        .cloned()
        .filter(|d| !d.is_empty());

    let (_site, pool) = match crate::site::resolve_site_pool(&state, &headers) {
        Some(sp) => sp,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({ "error": "no database pool" })),
            );
        }
    };

    let user = session_user_from_request(&state, &headers)
        .await
        .unwrap_or_else(|| "Guest".into());
    match state
        .permissions
        .has_permission(&pool, &user, "DocType", "read", None)
        .await
    {
        Ok(true) => {}
        Ok(false) => {
            return (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({ "error": "permission denied" })),
            );
        }
        Err(e) => return frappe_error_response(e),
    }

    let doctype_rows = match &filter {
        Some(name) => {
            match pool
                .execute_sql(
                    r#"SELECT name FROM "doctype" WHERE name = ? ORDER BY name"#,
                    vec![serde_json::Value::String(name.clone())],
                )
                .await
            {
                Ok(rows) => rows,
                Err(e) => return frappe_error_response(e),
            }
        }
        None => match pool
            .execute_sql(r#"SELECT name FROM "doctype" ORDER BY name"#, vec![])
            .await
        {
            Ok(rows) => rows,
            Err(e) => return frappe_error_response(e),
        },
    };
    if doctype_rows.is_empty() {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "doctype not found" })),
        );
    }

    let field_rows = match &filter {
        Some(name) => match pool
            .execute_sql(
                r#"SELECT parent, fieldname, fieldtype, label, idx
                   FROM docfield
                   WHERE fieldname IS NOT NULL AND fieldname != '' AND parent = ?
                   ORDER BY parent, idx"#,
                vec![serde_json::Value::String(name.clone())],
            )
            .await
        {
            Ok(rows) => rows,
            Err(e) => return frappe_error_response(e),
        },
        None => match pool
            .execute_sql(
                r#"SELECT parent, fieldname, fieldtype, label, idx
                   FROM docfield
                   WHERE fieldname IS NOT NULL AND fieldname != ''
                   ORDER BY parent, idx"#,
                vec![],
            )
            .await
        {
            Ok(rows) => rows,
            Err(e) => return frappe_error_response(e),
        },
    };

    let mut fields: std::collections::HashMap<String, Vec<serde_json::Value>> =
        std::collections::HashMap::new();
    for mut row in field_rows {
        let parent = row
            .remove("parent")
            .and_then(|v| v.as_str().map(String::from))
            .unwrap_or_default();
        let fieldname = row
            .remove("fieldname")
            .and_then(|v| v.as_str().map(String::from))
            .unwrap_or_default();
        if parent.is_empty() || fieldname.is_empty() {
            continue;
        }
        let mut field = serde_json::json!({
            "fieldname": fieldname,
            "fieldtype": row.remove("fieldtype").and_then(|v| v.as_str().map(String::from)).unwrap_or_default(),
            "label": row.remove("label").and_then(|v| v.as_str().map(String::from)).unwrap_or_default(),
        });
        if let Some(map) = field.as_object_mut() {
            // Drop null/empty labels so the shape matches the file dump.
            if map.get("label").and_then(|v| v.as_str()) == Some("") {
                map.remove("label");
            }
            if map.get("fieldtype").and_then(|v| v.as_str()) == Some("") {
                map.remove("fieldtype");
            }
        }
        fields.entry(parent).or_default().push(field);
    }

    let standard = [
        "name",
        "owner",
        "creation",
        "modified",
        "modified_by",
        "docstatus",
        "idx",
    ];
    let mut result = serde_json::Map::new();
    for mut row in doctype_rows {
        let Some(name) = row.remove("name").and_then(|v| v.as_str().map(String::from)) else {
            continue;
        };
        result.insert(
            name.clone(),
            serde_json::json!({
                "standard_columns": standard,
                "fields": fields.remove(&name).unwrap_or_default(),
            }),
        );
    }

    (StatusCode::OK, Json(serde_json::Value::Object(result)))
}

/// Native Rust implementation of `frappe.desk.search.search_link` (GET).
pub async fn search_link(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    search_link_impl(state, &headers, params).await
}

/// Native Rust implementation of `frappe.desk.search.search_link` (POST).
///
/// Link fields send POST requests once the user starts typing.
pub async fn search_link_post(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    crate::extract::AnyBody(body): crate::extract::AnyBody,
) -> impl IntoResponse {
    let mut params = HashMap::new();
    if let Some(map) = body.as_object() {
        if let Some(Value::String(args)) = map.get("args") {
            if let Ok(parsed) = serde_json::from_str::<HashMap<String, Value>>(args) {
                for (k, v) in parsed {
                    if let Some(s) = v.as_str() {
                        params.insert(k, s.to_string());
                    }
                }
            }
        }
        for (k, v) in map {
            if k == "args" {
                continue;
            }
            if let Some(s) = v.as_str() {
                params.insert(k.clone(), s.to_string());
            }
        }
    }
    search_link_impl(state, &headers, params).await
}

/// Native Rust implementation of `frappe.desk.search.get_link_title` (GET).
///
/// The desk JS calls this (via `frappe.utils.fetch_link_title`) to resolve the
/// display title of a link value. Without a native handler the xcall falls
/// through to Python, where the missing `show_title_field_in_link` column
/// means titles can never be resolved.
pub async fn get_link_title(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    get_link_title_impl(state, &headers, params).await
}

/// Native Rust implementation of `frappe.desk.search.get_link_title` (POST).
pub async fn get_link_title_post(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    crate::extract::AnyBody(body): crate::extract::AnyBody,
) -> impl IntoResponse {
    get_link_title_impl(state, &headers, any_body_to_params(&body)).await
}

/// Extract flat string params from a JSON/form body, honoring the `args` JSON
/// string envelope the desk client sometimes wraps arguments in. Mirrors the
/// param handling of `search_link_post` and `validate_link_and_fetch_post`.
fn any_body_to_params(body: &Value) -> HashMap<String, String> {
    let mut params = HashMap::new();
    if let Some(map) = body.as_object() {
        if let Some(Value::String(args)) = map.get("args") {
            if let Ok(parsed) = serde_json::from_str::<HashMap<String, Value>>(args) {
                for (k, v) in parsed {
                    if let Some(s) = v.as_str() {
                        params.insert(k, s.to_string());
                    }
                }
            }
        }
        for (k, v) in map {
            if k == "args" {
                continue;
            }
            if let Some(s) = v.as_str() {
                params.insert(k.clone(), s.to_string());
            }
        }
    }
    params
}

async fn get_link_title_impl(
    state: AppState,
    headers: &axum::http::HeaderMap,
    params: HashMap<String, String>,
) -> impl IntoResponse {
    let pool = match resolve_site_pool(&state, headers).map(|(_, p)| p) {
        Some(p) => p,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "message": null })),
            );
        }
    };

    let doctype = params.get("doctype").cloned().unwrap_or_default();
    let docname = params.get("docname").cloned().unwrap_or_default();

    if doctype.is_empty() || docname.is_empty() {
        return (StatusCode::OK, Json(json!({ "message": docname })));
    }

    let title_field: Option<String> = pool
        .execute_sql(
            r#"SELECT title_field FROM "doctype" WHERE name = ?"#,
            vec![Value::String(doctype.clone())],
        )
        .await
        .ok()
        .and_then(|mut rows| rows.pop())
        .and_then(|mut row| row.remove("title_field"))
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .filter(|s| !s.is_empty() && s != "name");

    let title = match title_field {
        Some(t) => {
            let table = doctype_table_name(&doctype);
            let sql = format!(
                r#"SELECT "{}" FROM "{}" WHERE "name" = ? LIMIT 1"#,
                t, table
            );
            match pool
                .execute_sql(&sql, vec![Value::String(docname.clone())])
                .await
            {
                Ok(mut rows) => rows
                    .pop()
                    .and_then(|mut row| row.remove(&t))
                    .and_then(|v| v.as_str().map(|s| s.to_string())),
                Err(e) => {
                    warn!("get_link_title failed for {} {}: {}", doctype, docname, e);
                    None
                }
            }
        }
        None => None,
    };

    (
        StatusCode::OK,
        Json(json!({ "message": title_or_name(title.as_deref(), &docname) })),
    )
}

/// Native Rust implementation of `frappe.client.validate_link_and_fetch`.
///
/// Link fields call this after a value is selected to confirm the document
/// exists and to fetch any dependent fields. The Python implementation relies
/// on Frappe's search_widget and DB layer, so this native version performs a
/// simple existence check against the underlying table.
pub async fn validate_link_and_fetch(
    State(state): State<AppState>,
    Query(params): Query<HashMap<String, String>>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    validate_link_and_fetch_impl(state, params, headers).await
}

pub async fn validate_link_and_fetch_post(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    crate::extract::AnyBody(body): crate::extract::AnyBody,
) -> impl IntoResponse {
    let mut params = HashMap::new();
    if let Some(map) = body.as_object() {
        if let Some(Value::String(args)) = map.get("args") {
            if let Ok(parsed) = serde_json::from_str::<HashMap<String, Value>>(args) {
                for (k, v) in parsed {
                    if let Some(s) = v.as_str() {
                        params.insert(k, s.to_string());
                    }
                }
            }
        }
        for (k, v) in map {
            if k == "args" {
                continue;
            }
            if let Some(s) = v.as_str() {
                params.insert(k.clone(), s.to_string());
            }
        }
    }
    validate_link_and_fetch_impl(state, params, headers).await
}

async fn validate_link_and_fetch_impl(
    state: AppState,
    params: HashMap<String, String>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let pool = match resolve_site_pool(&state, &headers) {
        Some((_site, p)) => p,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "message": {} })),
            );
        }
    };

    let doctype = params.get("doctype").cloned().unwrap_or_default();
    let docname = params.get("docname").cloned().unwrap_or_default();

    if doctype.is_empty() || docname.is_empty() {
        return (StatusCode::OK, Json(json!({ "message": {} })));
    }

    // Fields the Link control wants pulled off the linked document (the
    // doctype's `fetch_from` mappings, e.g. ["hostname", "ip_address"]).
    // frappe.call JSON-stringifies array args, so this arrives as one string.
    let fields_to_fetch = parse_fields_to_fetch(params.get("fields_to_fetch"));

    let table = doctype.to_lowercase().replace(" ", "_").replace("-", "_");
    let table = table.strip_prefix("tab").unwrap_or(&table);

    // Only select columns that actually exist on the target doctype; column
    // identifiers are double-quoted like everywhere else in this file.
    let fetch_cols: Vec<String> = if fields_to_fetch.is_empty() {
        Vec::new()
    } else {
        match pool.get_doctype_columns(&doctype).await {
            Ok(cols) => fields_to_fetch
                .into_iter()
                .filter(|f| cols.contains(f))
                .collect(),
            Err(e) => {
                warn!("validate_link_and_fetch columns for {}: {}", doctype, e);
                Vec::new()
            }
        }
    };

    let mut select = String::from(r#""name""#);
    for c in &fetch_cols {
        select.push_str(&format!(r#", "{}""#, c));
    }
    let sql = format!(
        r#"SELECT {} FROM "{}" WHERE "name" = ? LIMIT 1"#,
        select, table
    );
    match pool
        .execute_sql(&sql, vec![Value::String(docname.clone())])
        .await
    {
        Ok(mut rows) if !rows.is_empty() => {
            let mut row = rows.pop().unwrap_or_default();
            let mut msg = serde_json::Map::new();
            msg.insert("name".to_string(), Value::String(docname));
            for c in &fetch_cols {
                if let Some(v) = row.remove(c) {
                    msg.insert(c.clone(), v);
                }
            }
            (
                StatusCode::OK,
                Json(json!({ "message": Value::Object(msg) })),
            )
        }
        Ok(_) => (StatusCode::OK, Json(json!({ "message": {} }))),
        Err(e) => {
            warn!(
                "validate_link_and_fetch failed for {} {}: {}",
                doctype, docname, e
            );
            (StatusCode::OK, Json(json!({ "message": {} })))
        }
    }
}

/// Parse the `fields_to_fetch` argument of `frappe.client.validate_link_and_fetch`.
/// The desk client JSON-stringifies the array before sending, so the param is a
/// single string like `["hostname","ip_address"]`. Each entry must be a plain
/// column identifier; anything else is dropped.
fn parse_fields_to_fetch(raw: Option<&String>) -> Vec<String> {
    raw.and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
        .unwrap_or_default()
        .into_iter()
        .filter(|f| !f.is_empty() && f.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        .collect()
}

/// Native Rust implementation of `frappe.desk.reportview.get`.
///
/// The desk list view uses this endpoint. For normal DocTypes we fall back to
/// the ORM; for the virtual `Kiff Log Entry` DocType we read from the log
/// engine instead.
const MAX_REPORTVIEW_PAGE_LENGTH: usize = 500;

pub async fn reportview_get(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    crate::extract::AnyBody(body): crate::extract::AnyBody,
) -> Response {
    let params = reportview_params_from_body(body);
    let doctype = params.get("doctype").cloned().unwrap_or_default();

    if doctype.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "message": "doctype is required" })),
        )
            .into_response();
    }

    if doctype == "Kiff Log Entry" {
        return reportview_kiff_log_get(state, params, &headers).await;
    }

    let user = match session_user_from_request(&state, &headers).await {
        Some(u) => u,
        None => {
            // Desk endpoint: a session is mandatory. Without this check the
            // query below ran as "Guest" and dumped any doctype.
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "message": "authentication required" })),
            )
                .into_response();
        }
    };

    info!(
        "reportview.get doctype={} fields={:?} filters={:?}",
        doctype,
        params.get("fields"),
        params.get("filters")
    );

    // For non-virtual DocTypes, use the ORM's get_list and compress the result
    // into the reportview shape.
    let pool = match resolve_site_pool(&state, &headers) {
        Some((_site, p)) => p,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "message": "no database pool" })),
            )
                .into_response();
        }
    };

    let fields = params
        .get("fields")
        .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
        .or_else(|| {
            params.get("fields").map(|s| {
                s.split(',')
                    .map(|x| x.trim().to_string())
                    .collect::<Vec<_>>()
            })
        });
    // The desk sends link-field title expressions like `sop.name as sop_name`.
    // The native ORM cannot resolve joins, so keep only the base link field.
    let fields = fields.map(|f| sanitize_reportview_fields(&f));

    // Filter requested fields to columns that actually exist in the data table.
    // This avoids 500s when the desk asks for fields like `disabled` that are
    // not present on every DocType.
    let fields = match fields {
        Some(fields) => {
            let table = reportview_table_name(&doctype);
            let cols: std::collections::HashSet<String> = pool
                .execute_sql(&format!("PRAGMA table_info(\"{}\")", table), vec![])
                .await
                .map(|rows| {
                    rows.into_iter()
                        .filter_map(|r| r.get("name").and_then(|v| v.as_str()).map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let cols = if cols.is_empty() {
                cols
            } else {
                // Restrict report view columns by permlevel when metadata is available.
                if let Ok(meta) = state.metadata.get(&pool, &doctype).await {
                    if let Ok(levels) = state
                        .permissions
                        .allowed_permlevels(&pool, &user, &doctype, "read")
                        .await
                    {
                        let allowed = state.permissions.allowed_fields(&meta, &levels);
                        cols.intersection(&allowed).cloned().collect()
                    } else {
                        cols
                    }
                } else {
                    cols
                }
            };
            Some(
                fields
                    .into_iter()
                    .filter(|f| cols.contains(f))
                    .collect::<Vec<_>>(),
            )
        }
        None => None,
    };

    // Enforce row-level read permissions before running the query, exactly
    // like the REST list endpoint: owner-only and user-permission scoping
    // become WHERE conditions, and a user with no read permission at all is
    // rejected instead of receiving an empty column set.
    let permission_conditions = match state
        .permissions
        .get_permission_query_conditions(&pool, &user, &doctype)
        .await
    {
        Ok(None) => None,
        Ok(Some(cond)) if cond == "1 = 0" => {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "message": "permission denied" })),
            )
                .into_response();
        }
        Ok(Some(cond)) => Some(vec![cond]),
        Err(e) => return frappe_error_response(e).into_response(),
    };

    let filters = params.get("filters").and_then(|s| parse_filters(s));

    let limit_start = params
        .get("limit_start")
        .or_else(|| params.get("start"))
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    let page_length = params
        .get("limit_page_length")
        .or_else(|| params.get("page_length"))
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(20)
        .min(MAX_REPORTVIEW_PAGE_LENGTH);

    match pool
        .get_list(
            &doctype,
            filters,
            fields,
            None,
            permission_conditions,
            Some(limit_start + page_length),
        )
        .await
    {
        Ok(docs) => {
            let docs: Vec<Value> = docs
                .into_iter()
                .skip(limit_start)
                .take(page_length)
                .map(|d| serde_json::to_value(d).unwrap_or_default())
                .collect();
            (
                StatusCode::OK,
                Json(json!({ "message": compress_reportview(&docs) })),
            )
                .into_response()
        }
        Err(e) => {
            warn!(
                "reportview.get failed for doctype={} fields={:?} filters={:?}: {}",
                doctype,
                params.get("fields"),
                params.get("filters"),
                e
            );
            frappe_error_response(e).into_response()
        }
    }
}

/// Native Rust implementation of `frappe.desk.reportview.get_count`.
pub async fn reportview_get_count(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    crate::extract::AnyBody(body): crate::extract::AnyBody,
) -> Response {
    let params = reportview_params_from_body(body);
    let doctype = params.get("doctype").cloned().unwrap_or_default();

    if doctype.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "message": "doctype is required" })),
        )
            .into_response();
    }

    if doctype == "Kiff Log Entry" {
        return kiff_log_count(state, params, &headers).await;
    }

    let pool = match resolve_site_pool(&state, &headers) {
        Some((_site, p)) => p,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "message": "no database pool" })),
            )
                .into_response();
        }
    };

    let filters = params.get("filters").and_then(|s| parse_filters(s));

    let user = match session_user_from_request(&state, &headers).await {
        Some(u) => u,
        None => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "message": "authentication required" })),
            )
                .into_response();
        }
    };

    // Same row-level read-permission enforcement as reportview.get.
    let permission_conditions = match state
        .permissions
        .get_permission_query_conditions(&pool, &user, &doctype)
        .await
    {
        Ok(None) => None,
        Ok(Some(cond)) if cond == "1 = 0" => {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "message": "permission denied" })),
            )
                .into_response();
        }
        Ok(Some(cond)) => Some(vec![cond]),
        Err(e) => return frappe_error_response(e).into_response(),
    };

    match pool.count(&doctype, filters, permission_conditions).await {
        Ok(n) => (StatusCode::OK, Json(json!({ "message": n }))).into_response(),
        Err(e) => frappe_error_response(e).into_response(),
    }
}

fn reportview_params_from_body(body: Value) -> HashMap<String, String> {
    let mut params = HashMap::new();
    if let Some(map) = body.as_object() {
        if let Some(Value::String(args)) = map.get("args") {
            if let Ok(parsed) = serde_json::from_str::<HashMap<String, Value>>(args) {
                for (k, v) in parsed {
                    insert_value(&mut params, k, v);
                }
            }
        }
        for (k, v) in map {
            if k == "args" {
                continue;
            }
            insert_value(&mut params, k.clone(), v.clone());
        }
    }
    params
}

fn insert_value(params: &mut HashMap<String, String>, key: String, value: Value) {
    match value {
        Value::String(s) => {
            params.insert(key, s);
        }
        Value::Array(arr) => {
            params.insert(key, serde_json::to_string(&arr).unwrap_or_default());
        }
        Value::Object(obj) => {
            params.insert(key, serde_json::to_string(&obj).unwrap_or_default());
        }
        Value::Number(n) => {
            params.insert(key, n.to_string());
        }
        Value::Bool(b) => {
            params.insert(key, b.to_string());
        }
        Value::Null => {}
    }
}

async fn get_kiff_log_doc(
    state: AppState,
    name: &str,
    headers: &axum::http::HeaderMap,
) -> (StatusCode, Json<Value>) {
    let service = match state.logger.get() {
        Some(s) => s.clone(),
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "log engine not initialized" })),
            );
        }
    };

    let user = match session_user_from_request(&state, headers).await {
        Some(u) => u,
        None => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "message": "authentication required" })),
            );
        }
    };
    let query = apply_sebrus_log_viewer_filter(&state, &user, headers, "*").await;

    let _ = service.commit().await;

    // Name format: KLE-<timestamp_ms>-<index>. Query broadly and match by name.
    let records = match service.query(&query, 100_000).await {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("log query failed: {}", e) })),
            );
        }
    };

    for (idx, rec) in records.into_iter().enumerate() {
        let candidate = format!("KLE-{}-{}", rec.timestamp, idx);
        if candidate == name {
            let doc = log_record_to_doc(rec, idx);
            let docinfo = json!({
                "doctype": "Kiff Log Entry",
                "name": name,
                "attachments": [],
                "communications": [],
                "automated_messages": [],
                "versions": [],
                "assignments": [],
                "permissions": {},
                "shared": [],
                "views": [],
                "additional_timeline_content": [],
                "milestones": [],
                "is_document_followed": false,
                "tags": [],
                "document_email": Value::Null,
                "custom_perm_types": [],
                "comments": [],
                "assignment_logs": [],
                "attachment_logs": [],
                "user_info": {},
            });
            let mut resp = serde_json::Map::new();
            resp.insert("docs".to_string(), json!([doc]));
            resp.insert("docinfo".to_string(), docinfo);
            return (StatusCode::OK, Json(Value::Object(resp)));
        }
    }

    (
        StatusCode::NOT_FOUND,
        Json(json!({ "error": format!("Kiff Log Entry {} not found", name) })),
    )
}

fn compress_reportview(data: &[Value]) -> Value {
    if data.is_empty() {
        return json!({ "keys": [], "values": [], "user_info": {} });
    }
    let keys: Vec<String> = data[0]
        .as_object()
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    let values: Vec<Vec<Value>> = data
        .iter()
        .map(|row| {
            keys.iter()
                .map(|k| row.get(k).cloned().unwrap_or(Value::Null))
                .collect()
        })
        .collect();
    json!({ "keys": keys, "values": values, "user_info": {} })
}

/// Convert a DocType name into the physical SQL table name used by the ORM.
fn reportview_table_name(doctype: &str) -> String {
    let name = doctype.to_lowercase().replace(" ", "_");
    name.strip_prefix("tab").unwrap_or(&name).to_string()
}

/// Strip SQL aliases / table prefixes from the desk list-view field list so
/// the native ORM can fetch them.
///
/// - `` `tabDoctype`.`name` `` becomes `name` (table-prefixed regular field).
/// - `sop.name as sop_name` becomes `sop` (link-field title expression).
fn sanitize_reportview_fields(fields: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    fields
        .iter()
        .filter_map(|f| {
            if f.is_empty() {
                return None;
            }
            let base = if let Some(pos) = f.to_lowercase().find(" as ") {
                f[..pos].trim()
            } else {
                f.trim()
            };
            let base = base.trim_start_matches('`').trim_end_matches('`');
            let parts: Vec<&str> = base.split('.').collect();
            let base = if parts.len() >= 2 && f.contains('`') {
                // Table-prefixed field: take the actual column name.
                parts.last().copied().unwrap_or(base)
            } else {
                // Link-field title expression or plain field: take the first segment.
                parts.first().copied().unwrap_or(base)
            }
            .to_string();
            if base.is_empty() || !seen.insert(base.clone()) {
                None
            } else {
                Some(base)
            }
        })
        .collect()
}

async fn reportview_kiff_log_get(
    state: AppState,
    params: HashMap<String, String>,
    headers: &axum::http::HeaderMap,
) -> Response {
    let limit_start = params
        .get("limit_start")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    let page_length = params
        .get("limit_page_length")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(20)
        .min(MAX_REPORTVIEW_PAGE_LENGTH);
    let query = params.get("filters").cloned().unwrap_or_default();
    let query = kiff_log_query_from_filters(&query);

    let user = match session_user_from_request(&state, headers).await {
        Some(u) => u,
        None => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "message": "authentication required" })),
            )
                .into_response();
        }
    };
    let query = apply_sebrus_log_viewer_filter(&state, &user, headers, &query).await;

    let service = match state.logger.get() {
        Some(s) => s.clone(),
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "message": "log engine not initialized" })),
            )
                .into_response();
        }
    };

    // Commit staged logs so recently-ingested records are searchable.
    let _ = service.commit().await;

    let records = match service.query(&query, limit_start + page_length).await {
        Ok(r) => r,
        Err(e) => {
            warn!("kiff log query failed: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "message": format!("log query failed: {}", e) })),
            )
                .into_response();
        }
    };

    let docs: Vec<Value> = records
        .into_iter()
        .skip(limit_start)
        .take(page_length)
        .enumerate()
        .map(|(idx, rec)| log_record_to_doc(rec, idx))
        .collect();

    (
        StatusCode::OK,
        Json(json!({ "message": compress_reportview(&docs) })),
    )
        .into_response()
}

async fn kiff_log_count(
    state: AppState,
    params: HashMap<String, String>,
    headers: &axum::http::HeaderMap,
) -> Response {
    let query = params.get("filters").cloned().unwrap_or_default();
    let query = kiff_log_query_from_filters(&query);

    let user = match session_user_from_request(&state, headers).await {
        Some(u) => u,
        None => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "message": "authentication required" })),
            )
                .into_response();
        }
    };
    let query = apply_sebrus_log_viewer_filter(&state, &user, headers, &query).await;

    let service = match state.logger.get() {
        Some(s) => s.clone(),
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "message": "log engine not initialized" })),
            )
                .into_response();
        }
    };

    let _ = service.commit().await;

    match service.count(&query).await {
        Ok(n) => (StatusCode::OK, Json(json!({ "message": n }))).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "message": format!("log query failed: {}", e) })),
        )
            .into_response(),
    }
}

fn kiff_log_query_from_filters(filters_json: &str) -> String {
    if filters_json.is_empty() {
        return "*".to_string();
    }
    // The desk may send filters as a JSON list like [["Kiff Log Entry", "level", "=", "ERROR"]].
    // Convert the simple equality filters into a Tantivy query string.
    if let Ok(filters) = serde_json::from_str::<Vec<Vec<Value>>>(filters_json) {
        let parts: Vec<String> = filters
            .into_iter()
            .filter_map(|f| {
                if f.len() >= 4 {
                    let field = f.get(1)?.as_str()?;
                    let op = f.get(2)?.as_str()?;
                    let value = f.get(3)?.as_str()?;
                    if op == "=" {
                        Some(format!("{}:{}", field, value))
                    } else {
                        None
                    }
                } else {
                    None
                }
            })
            .collect();
        if parts.is_empty() {
            "*".to_string()
        } else {
            parts.join(" AND ")
        }
    } else {
        "*".to_string()
    }
}

fn log_record_to_doc(rec: LogRecord, idx: usize) -> Value {
    let ts_secs = rec.timestamp / 1000;
    let dt = chrono::DateTime::from_timestamp(ts_secs, 0)
        .map(|d| d.to_rfc3339())
        .unwrap_or_else(|| rec.timestamp.to_string());
    let name = format!("KLE-{}-{}", rec.timestamp, idx);

    let mut doc = serde_json::Map::new();
    doc.insert("name".to_string(), json!(name));
    doc.insert("doctype".to_string(), json!("Kiff Log Entry"));
    doc.insert("timestamp".to_string(), json!(dt));
    doc.insert("level".to_string(), json!(rec.level));
    doc.insert("service".to_string(), json!(rec.service));
    doc.insert("message".to_string(), json!(rec.message));

    if let Some(doctype) = rec.fields.get("doctype").and_then(|v| v.as_str()) {
        doc.insert("doctype_field".to_string(), json!(doctype));
    }
    if let Some(docname) = rec.fields.get("docname").and_then(|v| v.as_str()) {
        doc.insert("docname".to_string(), json!(docname));
    }
    if let Some(event) = rec.fields.get("event").and_then(|v| v.as_str()) {
        doc.insert("event".to_string(), json!(event));
    }
    if let Some(status) = rec.fields.get("status").and_then(|v| v.as_str()) {
        doc.insert("status".to_string(), json!(status));
    }
    if let Some(severity) = rec.fields.get("severity").and_then(|v| v.as_str()) {
        doc.insert("severity".to_string(), json!(severity));
    }
    if !rec.fields.is_empty() {
        let raw = serde_json::to_string(&rec.fields).unwrap_or_else(|_| "{}".to_string());
        doc.insert("raw_fields".to_string(), json!(raw));
    }

    Value::Object(doc)
}

async fn search_link_impl(
    state: AppState,
    headers: &axum::http::HeaderMap,
    params: HashMap<String, String>,
) -> impl IntoResponse {
    let pool = match resolve_site_pool(&state, headers).map(|(_, p)| p) {
        Some(p) => p,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "message": [] })),
            );
        }
    };

    let doctype = params.get("doctype").cloned().unwrap_or_default();
    let txt = params.get("txt").cloned().unwrap_or_default();
    let page_length = params
        .get("page_length")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(10);
    let filters_json = params.get("filters").cloned().unwrap_or_default();

    if doctype.is_empty() {
        return (StatusCode::OK, Json(json!({ "message": [] })));
    }

    let table = doctype_table_name(&doctype);

    // Text search on the name column (and title, if one is configured).
    let search_term = format!("%{}%", txt.replace('%', "\\%").replace('_', "\\_"));
    let title_field: Option<String> = if doctype == "DocType" {
        None
    } else {
        pool.execute_sql(
            r#"SELECT title_field FROM "doctype" WHERE name = ?"#,
            vec![Value::String(doctype.clone())],
        )
        .await
        .ok()
        .and_then(|mut rows| rows.pop())
        .and_then(|mut row| row.remove("title_field"))
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .filter(|s| !s.is_empty() && s != "name")
    };

    // Builds the SELECT and its bind params. With `with_title` false the title
    // column is dropped from both the SELECT list and the LIKE conditions —
    // used as a retry when the title column does not exist in the table.
    let build_query = |with_title: bool| -> (String, Vec<Value>) {
        let mut conditions = Vec::new();
        let mut query_params: Vec<Value> = Vec::new();

        // Equality filters (dict of field -> value). Link queries commonly send
        // {"istable": 0} for DocType, {"enabled": 1}, etc.
        if !filters_json.is_empty() {
            if let Ok(filters) = serde_json::from_str::<HashMap<String, Value>>(&filters_json) {
                for (field, value) in filters {
                    if field == "include_disabled" {
                        continue;
                    }
                    conditions.push(format!("\"{}\" = ?", field));
                    query_params.push(value);
                }
            }
        }

        let title = title_field.as_deref().filter(|_| with_title);
        let mut or_conditions = vec![format!("\"name\" LIKE ?")];
        query_params.push(Value::String(search_term.clone()));
        if let Some(t) = title {
            or_conditions.push(format!("\"{}\" LIKE ?", t));
            query_params.push(Value::String(search_term.clone()));
        }
        conditions.push(format!("({})", or_conditions.join(" OR ")));

        let where_clause = if conditions.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", conditions.join(" AND "))
        };

        let sql = format!(
            r#"SELECT {} FROM "{}"{} ORDER BY "name" LIMIT {}"#,
            search_link_select_columns(title),
            table,
            where_clause,
            page_length
        );
        (sql, query_params)
    };

    let (sql, query_params) = build_query(true);
    let rows = match pool.execute_sql(&sql, query_params).await {
        Ok(rows) => rows,
        Err(e) => {
            warn!("search_link failed for {}: {}", doctype, e);
            if title_field.is_some() {
                // The title column may not exist in the table; retry without it.
                let (sql, query_params) = build_query(false);
                match pool.execute_sql(&sql, query_params).await {
                    Ok(rows) => rows,
                    Err(e) => {
                        warn!(
                            "search_link retry without title failed for {}: {}",
                            doctype, e
                        );
                        vec![]
                    }
                }
            } else {
                vec![]
            }
        }
    };

    let results = rows
        .into_iter()
        .filter_map(|row| search_link_row_to_json(row, title_field.as_deref()))
        .collect::<Vec<_>>();

    (StatusCode::OK, Json(json!({ "message": results })))
}

/// Derive the SQL table name for a DocType the same way the rest of this file
/// does: lowercase, spaces/dashes to underscores, drop a `tab` prefix.
fn doctype_table_name(doctype: &str) -> String {
    let table = doctype.to_lowercase().replace(" ", "_").replace("-", "_");
    let table = table.strip_prefix("tab").unwrap_or(&table);
    table.to_string()
}

/// Columns selected by `search_link`: always `name`, plus the title field when
/// the DocType has one.
fn search_link_select_columns(title_field: Option<&str>) -> String {
    match title_field {
        Some(t) if !t.is_empty() && t != "name" => format!(r#""name", "{}""#, t),
        _ => r#""name""#.to_string(),
    }
}

/// Map a `search_link` row to the `{value, description}` shape the desk
/// expects. `description` is the title when present and non-blank, otherwise
/// the doc name (the previous behavior).
fn search_link_row_to_json(
    mut row: HashMap<String, Value>,
    title_field: Option<&str>,
) -> Option<Value> {
    let name = row.remove("name")?.as_str()?.to_string();
    let title = title_field
        .and_then(|t| row.remove(t))
        .and_then(|v| v.as_str().map(|s| s.to_string()));
    let description = title_or_name(title.as_deref(), &name);
    Some(json!({ "value": name, "description": description }))
}

/// Pick the display title for a link field, falling back to the doc name when
/// the title is missing or blank.
fn title_or_name(title: Option<&str>, name: &str) -> String {
    match title {
        Some(t) if !t.is_empty() => t.to_string(),
        _ => name.to_string(),
    }
}

/// Load DocType metadata. Rust app fixtures are checked first because they are
/// kept in memory after startup, so they work even when the source tree (e.g.
/// `crates/kiff_logger`) is not present in the deployed environment.
async fn load_doctype_metadata(
    state: &AppState,
    doctype: &str,
    cached_timestamp: &str,
    pool: Option<&orm::DatabasePool>,
) -> Result<Vec<serde_json::Value>, String> {
    for fixture in state.rust_apps.all_doctypes() {
        if fixture.name == doctype {
            // Rust app doctypes ship as in-memory fixtures, but a companion
            // `<doctype>.js` / `.css` may still live next to the JSON on
            // disk — load it so form-level behaviour (workflow buttons,
            // custom controllers) reaches the desk.
            let (js, css) = match find_doctype_in_apps_dir("rust_apps", doctype) {
                Some(path) => read_doctype_assets(&path).await?,
                None => (None, None),
            };
            return load_doctype_from_content(
                doctype,
                &fixture.json,
                cached_timestamp,
                js,
                css,
                pool,
            )
            .await;
        }
    }

    let path = find_doctype_json_path(doctype)
        .ok_or_else(|| format!("doctype json not found for {}", doctype))?;
    let content = tokio::fs::read_to_string(&path)
        .await
        .map_err(|e| format!("read error: {}", e))?;
    let (js, css) = read_doctype_assets(&path).await?;
    load_doctype_from_content(doctype, &content, cached_timestamp, js, css, pool).await
}

fn find_doctype_json_path(doctype: &str) -> Option<PathBuf> {
    let scrubbed = doctype.to_lowercase().replace(" ", "_").replace("-", "_");

    // 1. Search in bundled Frappe app tree by path convention.
    let frappe_base = PathBuf::from("apps/frappe/frappe");
    if let Ok(entries) = std::fs::read_dir(&frappe_base) {
        for entry in entries.flatten() {
            let path = entry
                .path()
                .join("doctype")
                .join(&scrubbed)
                .join(format!("{}.json", scrubbed));
            if path.exists() {
                return Some(path);
            }
        }
    }

    // 2. Search in Rust app doctype fixtures by JSON name.
    if let Some(path) = find_doctype_in_apps_dir("rust_apps", doctype) {
        return Some(path);
    }

    // 3. Search in crates/* rust apps (e.g. kiff_logger).
    if let Some(path) = find_doctype_in_apps_dir("crates", doctype) {
        return Some(path);
    }

    None
}

fn find_doctype_in_apps_dir(apps_dir: &str, doctype: &str) -> Option<PathBuf> {
    let base = PathBuf::from(apps_dir);
    let Ok(app_entries) = std::fs::read_dir(&base) else {
        return None;
    };
    for app_entry in app_entries.flatten() {
        let doctypes_dir = app_entry.path().join("src").join("doctypes");
        if !doctypes_dir.exists() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&doctypes_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Ok(files) = std::fs::read_dir(&path) else {
                continue;
            };
            for file in files.flatten() {
                let file_path = file.path();
                if file_path.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                if let Ok(content) = std::fs::read_to_string(&file_path) {
                    if let Ok(doc) = serde_json::from_str::<serde_json::Value>(&content) {
                        if doc
                            .get("name")
                            .and_then(|v| v.as_str())
                            .map(|n| n == doctype)
                            .unwrap_or(false)
                        {
                            return Some(file_path);
                        }
                    }
                }
            }
        }
    }
    None
}

fn doctype_asset_paths(
    path: &std::path::Path,
) -> (Option<std::path::PathBuf>, Option<std::path::PathBuf>) {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let dir = path.parent().unwrap_or_else(|| std::path::Path::new(""));
    let js_path = dir.join(format!("{}.js", stem));
    let css_path = dir.join(format!("{}.css", stem));
    (
        if js_path.exists() {
            Some(js_path)
        } else {
            None
        },
        if css_path.exists() {
            Some(css_path)
        } else {
            None
        },
    )
}

async fn read_doctype_assets(
    path: &std::path::Path,
) -> Result<(Option<String>, Option<String>), String> {
    let (js_path, css_path) = doctype_asset_paths(path);
    let js = match js_path {
        Some(p) => Some(
            tokio::fs::read_to_string(&p)
                .await
                .map_err(|e| format!("read doctype js error: {}", e))?,
        ),
        None => None,
    };
    let css = match css_path {
        Some(p) => Some(
            tokio::fs::read_to_string(&p)
                .await
                .map_err(|e| format!("read doctype css error: {}", e))?,
        ),
        None => None,
    };
    Ok((js, css))
}

/// Merge fields present in the `docfield` metadata table but missing from the
/// static DocType JSON into the metadata response. This makes dynamically
/// injected fields (e.g. the Logger tab on User) visible on Desk forms.
async fn merge_dynamic_fields_into_doctype(
    doc: &mut serde_json::Value,
    doctype: &str,
    pool: &orm::DatabasePool,
) -> Result<bool, String> {
    let static_fieldnames: std::collections::HashSet<String> = doc
        .get("fields")
        .and_then(|f| f.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|f| {
                    f.get("fieldname")
                        .and_then(|v| v.as_str())
                        .map(String::from)
                })
                .collect()
        })
        .unwrap_or_default();

    let rows = match pool
        .execute_sql(
            r#"SELECT fieldname, fieldtype, label, options, description, idx,
                      permlevel, reqd, read_only, hidden, in_list_view,
                      in_standard_filter, in_preview, in_global_search, in_filter,
                      bold, italic, no_copy, allow_in_quick_entry, translatable,
                      collapsible, "unique", set_only_once, remember_last_selected_value,
                      ignore_user_permissions, allow_on_submit, report_hide,
                      search_index, show_dashboard, "default", depends_on,
                      fetch_from, fetch_if_empty, mandatory_depends_on,
                      read_only_depends_on, placeholder, tooltip, is_system_generated
               FROM "docfield" WHERE parent = ? ORDER BY idx"#,
            vec![serde_json::Value::String(doctype.into())],
        )
        .await
    {
        Ok(rows) => rows,
        Err(e) => {
            warn!("failed to load dynamic fields for {}: {}", doctype, e);
            return Ok(false);
        }
    };

    let mut dynamic_fields = Vec::new();
    for mut row in rows {
        let fieldname = match row
            .remove("fieldname")
            .and_then(|v| v.as_str().map(String::from))
        {
            Some(name) => name,
            None => continue,
        };
        if static_fieldnames.contains(&fieldname) {
            continue;
        }

        // Build a JSON DocField from the metadata row, skipping null/empty
        // values so the desk client sees the same shape as static fields.
        let mut field = serde_json::Map::new();
        field.insert("fieldname".into(), serde_json::Value::String(fieldname));
        for (key, value) in row {
            if key == "fieldname" {
                continue;
            }
            let include = match &value {
                serde_json::Value::Null => false,
                serde_json::Value::String(s) => !s.is_empty(),
                serde_json::Value::Number(n) => n.as_i64() != Some(0),
                _ => true,
            };
            if include {
                field.insert(key, value);
            }
        }
        dynamic_fields.push(serde_json::Value::Object(field));
    }

    if dynamic_fields.is_empty() {
        return Ok(false);
    }

    // Append dynamic fields to the fields array and field_order so the desk
    // form renders them. The generated dynamic-fields client script will move
    // them to their configured target location on the page.
    if let Some(fields) = doc.get_mut("fields").and_then(|f| f.as_array_mut()) {
        fields.extend(dynamic_fields.iter().cloned());
    }
    if let Some(field_order) = doc.get_mut("field_order").and_then(|f| f.as_array_mut()) {
        for field in &dynamic_fields {
            if let Some(name) = field.get("fieldname").and_then(|v| v.as_str()) {
                field_order.push(serde_json::Value::String(name.into()));
            }
        }
    }

    Ok(true)
}

/// Apply field-level Property Setters stored in the database to the static
/// DocType JSON before it is returned to the Desk client.
async fn apply_property_setters(
    doc: &mut serde_json::Value,
    doctype: &str,
    pool: &orm::DatabasePool,
) -> Result<bool, String> {
    let rows = match pool
        .execute_sql(
            r#"SELECT field_name, property, value, property_type
               FROM "property_setter"
               WHERE doc_type = ? AND doctype_or_field = 'DocField'
               ORDER BY modified DESC"#,
            vec![serde_json::Value::String(doctype.into())],
        )
        .await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!("failed to load property setters for {}: {}", doctype, e);
            return Ok(false);
        }
    };

    let mut changed = false;
    for mut row in rows {
        let field_name = row
            .remove("field_name")
            .and_then(|v| v.as_str().map(String::from));
        let property = row
            .remove("property")
            .and_then(|v| v.as_str().map(String::from));
        let value = row
            .remove("value")
            .and_then(|v| v.as_str().map(String::from));
        let property_type = row
            .remove("property_type")
            .and_then(|v| v.as_str().map(String::from));
        let (Some(field_name), Some(property), Some(value)) = (field_name, property, value) else {
            continue;
        };

        let Some(fields) = doc.get_mut("fields").and_then(|f| f.as_array_mut()) else {
            continue;
        };
        for field in fields.iter_mut() {
            if let serde_json::Value::Object(map) = field {
                if map.get("fieldname").and_then(|v| v.as_str()) == Some(&field_name) {
                    map.insert(
                        property.clone(),
                        parse_property_value(&value, property_type.as_deref()),
                    );
                    changed = true;
                    break;
                }
            }
        }
    }

    Ok(changed)
}

fn parse_property_value(value: &str, property_type: Option<&str>) -> serde_json::Value {
    if property_type == Some("Check") {
        return serde_json::Value::Number(
            (if value == "1" || value.eq_ignore_ascii_case("true") {
                1
            } else {
                0
            })
            .into(),
        );
    }
    if let Ok(n) = value.parse::<i64>() {
        return serde_json::Value::Number(n.into());
    }
    if value.eq_ignore_ascii_case("true") {
        return serde_json::Value::Bool(true);
    }
    if value.eq_ignore_ascii_case("false") {
        return serde_json::Value::Bool(false);
    }
    serde_json::Value::String(value.to_string())
}

async fn load_doctype_from_content(
    doctype: &str,
    content: &str,
    cached_timestamp: &str,
    js: Option<String>,
    css: Option<String>,
    pool: Option<&orm::DatabasePool>,
) -> Result<Vec<serde_json::Value>, String> {
    let mut doc: serde_json::Value =
        serde_json::from_str(content).map_err(|e| format!("parse error: {}", e))?;

    // Merge dynamic fields that were injected into `docfield` (e.g. the Logger
    // tab on User) so they appear on Desk forms even though they are not part
    // of the static DocType JSON.
    let mut merged_dynamic = false;
    let mut applied_setters = false;
    if let Some(pool) = pool {
        if merge_dynamic_fields_into_doctype(&mut doc, doctype, pool)
            .await
            .unwrap_or(false)
        {
            merged_dynamic = true;
        }
        if apply_property_setters(&mut doc, doctype, pool)
            .await
            .unwrap_or(false)
        {
            applied_setters = true;
        }
    }

    // Ensure common meta arrays that the desk client expects are present.
    // If we had to inject them, bump `modified` so browsers with a stale
    // cached version request fresh metadata.
    let mut injected_meta = false;
    if let serde_json::Value::Object(ref mut map) = doc {
        for key in ["states", "actions", "links"] {
            if !map.contains_key(key) {
                map.insert(key.to_string(), serde_json::Value::Array(vec![]));
                injected_meta = true;
            }
        }
        if injected_meta || merged_dynamic || applied_setters {
            map.insert(
                "modified".to_string(),
                serde_json::Value::String(chrono::Utc::now().to_rfc3339()),
            );
        }
    }

    // Check cache timestamp
    if !cached_timestamp.is_empty() {
        if let Some(modified) = doc.get("modified").and_then(|m| m.as_str()) {
            if modified == cached_timestamp && !injected_meta && !merged_dynamic && !applied_setters
            {
                return Err("use_cache".into());
            }
        }
    }

    let doctype_name = doc
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or(doctype)
        .to_string();

    // Inject client-side controller script and stylesheet so form-level
    // behaviour (e.g. the User RoleEditor) runs in the desk.
    if let serde_json::Value::Object(ref mut map) = doc {
        if let Some(js_code) = js {
            map.insert("__js".to_string(), serde_json::Value::String(js_code));
        }
        if let Some(css_code) = css {
            map.insert("__css".to_string(), serde_json::Value::String(css_code));
        }
    }

    // Ensure child fields have doctype/parent/parentfield/idx set
    if let Some(fields) = doc.get_mut("fields").and_then(|f| f.as_array_mut()) {
        for (idx, field) in fields.iter_mut().enumerate() {
            if let serde_json::Value::Object(map) = field {
                map.entry("doctype".to_string())
                    .or_insert(serde_json::Value::String("DocField".into()));
                map.entry("parent".to_string())
                    .or_insert(serde_json::Value::String(doctype_name.clone()));
                map.entry("parenttype".to_string())
                    .or_insert(serde_json::Value::String("DocType".into()));
                map.entry("parentfield".to_string())
                    .or_insert(serde_json::Value::String("fields".into()));
                map.entry("idx".to_string())
                    .or_insert(serde_json::Value::Number((idx + 1).into()));
            }
        }
    }

    // Ensure permissions have doctype/parent/parentfield/idx set
    if let Some(perms) = doc.get_mut("permissions").and_then(|p| p.as_array_mut()) {
        for (idx, perm) in perms.iter_mut().enumerate() {
            if let serde_json::Value::Object(map) = perm {
                map.entry("doctype".to_string())
                    .or_insert(serde_json::Value::String("DocPerm".into()));
                map.entry("parent".to_string())
                    .or_insert(serde_json::Value::String(doctype_name.clone()));
                map.entry("parenttype".to_string())
                    .or_insert(serde_json::Value::String("DocType".into()));
                map.entry("parentfield".to_string())
                    .or_insert(serde_json::Value::String("permissions".into()));
                map.entry("idx".to_string())
                    .or_insert(serde_json::Value::Number((idx + 1).into()));
            }
        }
    }

    let mut docs = vec![doc.clone()];

    // Bundle child-table metas so forms with Table / Table MultiSelect render.
    let table_fieldtypes = ["Table", "Table MultiSelect"];
    let child_doctypes: Vec<String> = doc
        .get("fields")
        .and_then(|f| f.as_array())
        .map(|arr| {
            arr.iter()
                .filter(|f| {
                    f.get("fieldtype")
                        .and_then(|v| v.as_str())
                        .map(|t| table_fieldtypes.contains(&t))
                        .unwrap_or(false)
                })
                .filter_map(|f| {
                    f.get("options")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                })
                .collect()
        })
        .unwrap_or_default();

    for child_dt in child_doctypes {
        if child_dt == doctype {
            continue;
        }
        if let Ok(child_meta) =
            load_child_doctype_from_json(&child_dt, cached_timestamp, pool).await
        {
            docs.extend(child_meta);
        }
    }

    Ok(docs)
}

async fn load_child_doctype_from_json(
    doctype: &str,
    cached_timestamp: &str,
    pool: Option<&orm::DatabasePool>,
) -> Result<Vec<serde_json::Value>, String> {
    let path = find_doctype_json_path(doctype)
        .ok_or_else(|| format!("doctype json not found for {}", doctype))?;
    let content = tokio::fs::read_to_string(&path)
        .await
        .map_err(|e| format!("read error: {}", e))?;
    let (js, css) = read_doctype_assets(&path).await?;
    Box::pin(load_doctype_from_content(
        doctype,
        &content,
        cached_timestamp,
        js,
        css,
        pool,
    ))
    .await
}

async fn session_user_from_request(
    state: &AppState,
    headers: &axum::http::HeaderMap,
) -> Option<String> {
    authenticate_request(state, headers).await.map(|u| u.user)
}

pub async fn call_method_get(
    State(state): State<AppState>,
    Path(method): Path<String>,
    headers: axum::http::HeaderMap,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
) -> impl IntoResponse {
    // GET dispatch is restricted for Rust-registered API methods: only
    // methods that explicitly opt in via `ApiMethod::with_allow_get` may run
    // over GET. `SameSite=Lax` session cookies ride along on top-level
    // cross-site GET navigations, so any state-changing method reachable over
    // GET is a one-click CSRF target. Methods without an opt-in (every
    // `ApiMethod::new` by default) must be POSTed.
    //
    // Names that no Rust app registers keep the legacy behavior and fall
    // through to the Python dispatcher, which mirrors Frappe's own GET
    // semantics (OAuth callbacks like `login_via_office365` redirect here).
    if let Some(found) = state.rust_apps.find_method(&method) {
        if !found.allow_get {
            return (
                StatusCode::METHOD_NOT_ALLOWED,
                Json(serde_json::json!({
                    "error": "this method is not available over GET; use POST"
                })),
            )
                .into_response();
        }
    }

    let params: HashMap<String, Value> = raw_query
        .as_deref()
        .map(parse_query_preserving_plus)
        .unwrap_or_default()
        .into_iter()
        .map(|(k, v)| (k, Value::String(v)))
        .collect();

    method_response(&state, &method, params, &headers).await
}

/// Parse a raw query string into key/value pairs, treating a literal `+` as
/// itself rather than decoding it to a space.
///
/// `serde_urlencoded` (which axum's `Query` extractor uses) is built on
/// `form_urlencoded::parse`, which decodes `+` as space per the
/// `application/x-www-form-urlencoded` convention -- correct for POST form
/// bodies, but not for URI query strings, where RFC 3986 treats `+` as an
/// ordinary character. This matters for `/api/method/:method` GET calls
/// (e.g. OAuth callbacks like `login_via_office365`): a provider that
/// returns a `code`/`state` containing an unescaped `+` would silently have
/// it corrupted into a space here, producing a token exchange that fails
/// looking exactly like an expired/invalid code. Escaping `+` to `%2B`
/// before decoding removes the ambiguity: any real `%2B` still round-trips
/// to `+`, and a literal `+` is no longer misread as an encoded space.
fn parse_query_preserving_plus(raw: &str) -> HashMap<String, String> {
    let escaped = raw.replace('+', "%2B");
    serde_urlencoded::from_str(&escaped).unwrap_or_default()
}

pub async fn call_method(
    State(state): State<AppState>,
    Path(method): Path<String>,
    headers: axum::http::HeaderMap,
    crate::extract::AnyBody(body): crate::extract::AnyBody,
) -> impl IntoResponse {
    let params = match body {
        Value::Object(map) => map.into_iter().collect::<HashMap<String, Value>>(),
        _ => HashMap::new(),
    };

    method_response(&state, &method, params, &headers).await
}

/// Output of a method call: either a normal JSON payload or an HTTP redirect.
enum MethodResponse {
    Json(serde_json::Value),
    Redirect {
        location: String,
        cookie: Option<String>,
    },
}

impl IntoResponse for MethodResponse {
    fn into_response(self) -> axum::response::Response {
        match self {
            MethodResponse::Json(value) => (StatusCode::OK, Json(value)).into_response(),
            MethodResponse::Redirect { location, cookie } => {
                let mut res = Redirect::temporary(&location).into_response();
                if let Some(cookie) = cookie {
                    if let Ok(value) = HeaderValue::from_str(&cookie) {
                        res.headers_mut().insert(SET_COOKIE, value);
                    }
                }
                res
            }
        }
    }
}

/// Strip internal UI-state keys from child-table rows and assign real names to
/// newly-created rows (names starting with `new-`). Returns the cleaned value.
fn clean_child_rows(value: Value) -> Value {
    let mut arr = match value {
        Value::Array(a) => a,
        _ => return value,
    };

    for item in arr.iter_mut() {
        let Some(obj) = item.as_object_mut() else {
            continue;
        };
        // Only treat objects that look like Frappe child rows.
        if !obj.contains_key("doctype") {
            continue;
        }
        let is_new = obj
            .get("__islocal")
            .and_then(|v| v.as_i64())
            .map(|n| n == 1)
            .unwrap_or_else(|| {
                obj.get("name")
                    .and_then(|v| v.as_str())
                    .map(|n| is_new_doc_name(n))
                    .unwrap_or(false)
            });
        if is_new {
            obj.insert("name".to_string(), json!(uuid::Uuid::new_v4().to_string()));
        }
        // Strip any internal UI-state keys from the child row.
        obj.retain(|k, _| !k.starts_with('_') && !k.starts_with("__"));
    }

    Value::Array(arr)
}

/// Native handler for `frappe.desk.form.save`.
///
/// The Desk form builder sends the full document (as a JSON object or string)
/// plus an action. New documents have names like `new-<doctype>-<random>` and
/// must be inserted with a real name; existing documents are updated.
async fn desk_form_save(
    state: &AppState,
    params: HashMap<String, Value>,
    headers: &axum::http::HeaderMap,
) -> (StatusCode, Json<Value>) {
    let raw_doc = match params.get("doc") {
        Some(Value::String(s)) => match serde_json::from_str::<Value>(s) {
            Ok(v) => v,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": format!("invalid doc json: {}", e) })),
                )
            }
        },
        Some(v) => v.clone(),
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "doc is required" })),
            )
        }
    };

    let mut doc_map = match raw_doc {
        Value::Object(m) => m,
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "doc must be an object" })),
            )
        }
    };

    let doctype = match doc_map
        .remove("doctype")
        .and_then(|v| v.as_str().map(String::from))
    {
        Some(d) => d,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "doctype is required" })),
            )
        }
    };

    if doctype == "Kiff Log Entry" {
        return virtual_doctype_error(&doctype);
    }

    let (site, pool) = match resolve_site_pool(state, headers) {
        Some(sp) => sp,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "no database pool" })),
            )
        }
    };

    let user = session_user_from_request(state, headers)
        .await
        .unwrap_or_else(|| "Guest".into());

    let name = doc_map
        .remove("name")
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default();
    let is_new = is_new_doc_name(&name);

    let real_name = if is_new {
        uuid::Uuid::new_v4().to_string()
    } else {
        name.clone()
    };

    let now = chrono::Utc::now();
    let mut doc = orm::Document::new(&doctype, &real_name);
    doc.owner = doc_map
        .remove("owner")
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_else(|| user.clone());
    doc.modified = now;
    if let Some(creation) = doc_map
        .remove("creation")
        .and_then(|v| v.as_str().map(String::from))
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(&s).ok())
    {
        doc.creation = creation.with_timezone(&chrono::Utc);
    } else {
        doc.creation = now;
    }
    if let Some(ds) = doc_map.remove("docstatus").and_then(|v| v.as_i64()) {
        doc.docstatus = ds as i32;
    }

    // Copy remaining fields, skipping internal UI state and Frappe sync
    // metadata that are not real columns. Any key starting with `_` or `__`
    // is internal bookkeeping from Desk and should never be persisted.
    fn is_internal_field(k: &str) -> bool {
        k.starts_with('_') || k.starts_with("__")
    }
    for (k, v) in doc_map {
        if is_internal_field(&k) {
            continue;
        }
        // Child table fields arrive as arrays of objects carrying internal UI
        // flags and temporary names; clean them before persistence.
        let v = if v.is_array() { clean_child_rows(v) } else { v };
        doc.set_field(k, v);
    }

    // Frappe's User DocType implements a custom `autoname()` that names the
    // document from the email address (or first_name for admin/guest). Replicate
    // that behavior in Rust so the native save path produces the same names the
    // Python Document stack would.
    if is_new && doctype == "User" {
        let is_admin = doc
            .fields
            .get("is_admin")
            .and_then(|v| v.as_i64())
            .map(|n| n == 1)
            .unwrap_or(false);
        let is_guest = doc
            .fields
            .get("is_guest")
            .and_then(|v| v.as_i64())
            .map(|n| n == 1)
            .unwrap_or(false);
        if is_admin || is_guest {
            if let Some(first_name) = doc.fields.get("first_name").and_then(|v| v.as_str()) {
                doc.name = first_name.to_string();
            }
        } else if let Some(email) = doc.fields.get("email").and_then(|v| v.as_str()) {
            let email = email.trim().to_lowercase();
            doc.name = email.clone();
            doc.set_field("email", json!(email));
        }
    }

    // Honor DocType `autoname = "field:<fieldname>"` (e.g. Sebrus Client is
    // named by client_name) instead of a random UUID.
    if is_new {
        if let Some(named) = autoname_field_value(&pool, &doctype, &doc.fields).await {
            doc.name = named;
        }
    }

    let ptype = if is_new { "create" } else { "write" };
    match state
        .permissions
        .has_permission(&pool, &user, &doctype, ptype, Some(&doc))
        .await
    {
        Ok(true) => {}
        Ok(false) => {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "permission denied" })),
            )
        }
        Err(e) => return frappe_error_response(e),
    }

    // Enforce field-level / permlevel write restrictions.
    if let Ok(meta) = state.metadata.get(&pool, &doctype).await {
        if let Ok(levels) = state
            .permissions
            .allowed_permlevels(&pool, &user, &doctype, "write")
            .await
        {
            if let Some(field) =
                state
                    .permissions
                    .check_writable_fields(&meta, &levels, &doc.fields)
            {
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({ "error": format!("no permission to write field '{}'", field) })),
                );
            }
        }
    }

    // Password fields are stored as dummy placeholders in the data table,
    // with the real secret Fernet-encrypted in __auth (Frappe's
    // _save_passwords behaviour).
    if let Err(e) = orm::password::process_password_fields_for_save(
        &pool,
        &doctype,
        &doc.name,
        &site.config.encryption_key,
        &mut doc.fields,
    )
    .await
    {
        return frappe_error_response(e);
    }

    if is_new {
        match pool.insert_doc(&doc).await {
            Ok(saved_name) => doc.name = saved_name,
            Err(e) => return frappe_error_response(e),
        }
    } else {
        if let Err(e) = pool.save_doc(&doc).await {
            return frappe_error_response(e);
        }
    }

    if doctype == "User" {
        if user_doc_is_enabled(&doc) {
            state.permissions.clear_roles_cache(&doc.name);
        } else {
            contain_user_account(state, &pool, &doc.name).await;
        }
    }

    let permissions = {
        let ptypes = vec![
            "read", "write", "create", "delete", "submit", "cancel", "select", "report", "export",
            "import", "print", "email", "share",
        ];
        let mut perms = serde_json::Map::new();
        for ptype in ptypes {
            let allowed = state
                .permissions
                .has_permission(&pool, &user, &doctype, ptype, Some(&doc))
                .await
                .unwrap_or(false);
            perms.insert(ptype.to_string(), json!(if allowed { 1 } else { 0 }));
        }
        Value::Object(perms)
    };

    let docinfo = json!({
        "doctype": doctype,
        "name": doc.name,
        "attachments": [],
        "communications": [],
        "automated_messages": [],
        "versions": [],
        "assignments": [],
        "permissions": permissions,
        "shared": [],
        "views": [],
        "additional_timeline_content": [],
        "milestones": [],
        "is_document_followed": false,
        "tags": [],
        "document_email": Value::Null,
        "custom_perm_types": [],
        "comments": [],
        "assignment_logs": [],
        "attachment_logs": [],
        "user_info": {},
    });

    let mut saved = match serde_json::to_value(&doc) {
        Ok(Value::Object(m)) => m,
        Ok(v) => {
            let mut resp = serde_json::Map::new();
            resp.insert("docs".to_string(), json!([v]));
            resp.insert("docinfo".to_string(), docinfo);
            return (StatusCode::OK, Json(Value::Object(resp)));
        }
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("{}", e) })),
            )
        }
    };

    // Desk needs these UI state flags cleared after a successful save,
    // otherwise the form still behaves as if it is a new unsaved document.
    saved.insert("__islocal".to_string(), json!(0));
    saved.insert("__unsaved".to_string(), json!(0));

    // For newly-created documents, include the original temporary name so
    // Frappe's form JS can rename the route from /new-<doctype>-<random>
    // to the persisted document name.
    if is_new {
        saved.insert("localname".to_string(), json!(name));
    }

    let mut resp = serde_json::Map::new();
    resp.insert("docs".to_string(), json!([Value::Object(saved)]));
    resp.insert("docinfo".to_string(), docinfo);
    (StatusCode::OK, Json(Value::Object(resp)))
}

async fn method_response(
    state: &AppState,
    method: &str,
    params: HashMap<String, Value>,
    headers: &axum::http::HeaderMap,
) -> axum::response::Response {
    // The Frappe desk UI invokes deletes through frappe.client.delete rather
    // than the REST DELETE endpoint. Route that through the same Python-then-
    // native fallback so deletions don't fail when the Python shim cannot
    // complete the full Frappe delete flow (e.g. creating Deleted Document).
    if method == "frappe.client.delete" {
        if let (Some(Value::String(doctype)), Some(Value::String(name))) =
            (params.get("doctype"), params.get("name"))
        {
            if doctype == "Kiff Log Entry" {
                return virtual_doctype_error(doctype).into_response();
            }
            return delete_doc_inner(state, doctype, name, headers)
                .await
                .into_response();
        }
    }

    if method == "frappe.desk.form.save" || method == "frappe.desk.form.save.savedocs" {
        return desk_form_save(state, params, headers).await.into_response();
    }

    // frappe.client.save / insert are used by Desk's quick-entry modal and by
    // API callers. The embedded Python Frappe stack fails here for core doctypes
    // such as User because frappe.get_cached_doc returns None in the shim, so
    // route these through the native Rust save path and return the Frappe
    // { message: doc } shape the callers expect.
    if method == "frappe.client.save" || method == "frappe.client.insert" {
        let mut params = params;
        if method == "frappe.client.insert" {
            if let Some(raw_doc) = params.get("doc") {
                let mut doc_map = match raw_doc {
                    Value::String(s) => serde_json::from_str::<Value>(s)
                        .ok()
                        .and_then(|v| v.as_object().cloned())
                        .unwrap_or_default(),
                    Value::Object(m) => m.clone(),
                    _ => serde_json::Map::new(),
                };
                if !doc_map.is_empty() {
                    let name = doc_map
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if !name.starts_with("new-") {
                        let doctype = doc_map
                            .get("doctype")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let suffix = uuid::Uuid::new_v4().to_string();
                        doc_map.insert(
                            "name".to_string(),
                            json!(format!("new-{}-{}", doctype, suffix)),
                        );
                    }
                    params.insert("doc".to_string(), Value::Object(doc_map));
                }
            }
        }

        let (status, Json(body)) = desk_form_save(state, params, headers).await;
        if status != StatusCode::OK {
            return (status, Json(body)).into_response();
        }

        let message = body
            .get("docs")
            .and_then(|d| d.as_array())
            .and_then(|arr| arr.first().cloned())
            .unwrap_or(body);
        return (
            status,
            Json(json!({ "message": message, "_server_messages": "[]" })),
        )
            .into_response();
    }

    // Microsoft/Office365 OAuth login runs natively in Rust (state
    // validation, token exchange, JWT decode, session creation) instead of
    // falling through to the embedded Python OAuth flow.
    if method == "frappe.integrations.oauth2_logins.login_via_office365" {
        return crate::oauth_login::handle_office365_callback(state, headers, &params).await;
    }

    match call_rust_or_python_method(state, method, params, headers).await {
        Ok(result) => result.into_response(),
        Err(e) => frappe_error_response(e).into_response(),
    }
}

async fn call_rust_or_python_method(
    state: &AppState,
    method: &str,
    params: HashMap<String, Value>,
    headers: &axum::http::HeaderMap,
) -> error::Result<MethodResponse> {
    // Try Rust apps first.
    let user = session_user_from_request(state, headers).await;
    if let Some(result) = state
        .rust_apps
        .call_method(method, state.clone(), params.clone(), user.clone())
        .await?
    {
        // Frappe clients expect { "message": <value> } for /api/method/* calls.
        return Ok(MethodResponse::Json(
            serde_json::json!({ "message": result }),
        ));
    }

    // Fall back to Python method dispatcher.
    let body = serde_json::to_value(params).unwrap_or(Value::Object(Default::default()));
    let result = anri_core::call_method_with_user(method, &body, user.as_deref())?;

    // Frappe login/OAuth flows signal a redirect by setting
    // frappe.local.response["type"] == "redirect" with a "location" URL.
    // Detect that and return a real HTTP redirect (with a session cookie when
    // the Python flow just authenticated a user).
    if let Some(map) = result.as_object() {
        if map.get("type").and_then(|v| v.as_str()) == Some("redirect") {
            if let Some(location) = map.get("location").and_then(|v| v.as_str()) {
                let cookie = session_cookie_after_py_login(state, headers, user.as_deref()).await;
                return Ok(MethodResponse::Redirect {
                    location: location.to_string(),
                    cookie,
                });
            }
        }
    }

    // Real Frappe methods expect the framework to commit the transaction after
    // the method returns. The Rust runtime does not auto-commit, so persist any
    // writes now. SQLite auto-commits when no explicit transaction is open, so
    // this is a no-op for reads.
    // Bind before the `if let`: a temporary in the scrutinee (the
    // `DashMap::iter()`, which holds a shard read guard internally) would
    // otherwise live for the whole block — i.e. across the commit().await —
    // and a wedged commit would park the guard and block the pool
    // watchdog's heal indefinitely.
    let pool = resolve_site_pool(state, headers).map(|(_, p)| p);
    if let Some(pool) = pool {
        if let Err(e) = pool.commit().await {
            tracing::warn!(error = %e, "failed to commit transaction after Python method");
        }
    }

    Ok(MethodResponse::Json(result))
}

/// If the Python method just authenticated a user (request had no session but
/// frappe.session is now a real user), create a persisted Rust session and
/// return a formatted Set-Cookie header.
async fn session_cookie_after_py_login(
    state: &AppState,
    headers: &axum::http::HeaderMap,
    existing_user: Option<&str>,
) -> Option<String> {
    // Don't create a new session if the request already carried a valid one.
    if existing_user.is_some() {
        return None;
    }
    let (_, pool) = resolve_site_pool(state, headers)?;
    let py_user = anri_core::current_py_session_user()?;
    if py_user == "Guest" {
        return None;
    }
    let store = session::SessionStore::new();
    let session = store
        .create(&pool, py_user, "localhost".into())
        .await
        .ok()?;
    Some(crate::middleware::security_headers::session_cookie(
        &session.id,
        86400,
        headers,
    ))
}

fn parse_python_exception(msg: &str) -> (String, String) {
    // Traceback ends with lines like:
    //   _frappe_exceptions_real.InvalidEmailAddressError: ddd is not a valid Email Address
    //   _frappe_exceptions_real.PermissionError
    // Extract the short exception type and the human-readable message.
    let last_line = msg.lines().last().unwrap_or(msg).trim();
    let (type_part, message_part) = match last_line.split_once(": ") {
        Some((ty, message)) => (ty, Some(message)),
        None => (last_line, None),
    };

    let exc_type = type_part
        .split('.')
        .last()
        .filter(|s| s.ends_with("Error") || s.ends_with("Exception") || s.ends_with("Warning"))
        .unwrap_or("RuntimeError")
        .to_string();

    let exc_msg = message_part
        .map(|m| m.to_string())
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| exc_type.clone());

    (exc_type, exc_msg)
}

fn frappe_error_response(e: error::RuntimeError) -> (StatusCode, Json<serde_json::Value>) {
    // Python-level and business-rule exceptions are surfaced as HTTP 200 with
    // Frappe's expected `exc` / `exc_type` / `_server_messages` shape so the
    // desk JS error handler can parse and display them. Truly unrecoverable
    // server errors (DB pool missing, IO/serde failures, etc.) remain 500.
    let (exc_type, exc_json) = match &e {
        error::RuntimeError::Python(msg) => {
            let (exc_type, _exc_msg) = parse_python_exception(msg);
            // Frappe JS (request.js) calls JSON.parse(r.exc), so exc must be a
            // JSON-encoded array string e.g. '["Traceback..."]', not a raw string.
            let exc_json = serde_json::to_string(&serde_json::json!([msg.clone()]))
                .unwrap_or_else(|_| "[]".to_string());
            (exc_type, exc_json)
        }
        error::RuntimeError::Validation(msg) => {
            let exc_json = serde_json::to_string(&serde_json::json!([msg]))
                .unwrap_or_else(|_| "[]".to_string());
            ("ValidationError".to_string(), exc_json)
        }
        error::RuntimeError::Permission(msg) | error::RuntimeError::PermissionDenied(msg) => {
            let exc_json = serde_json::to_string(&serde_json::json!([msg]))
                .unwrap_or_else(|_| "[]".to_string());
            ("PermissionError".to_string(), exc_json)
        }
        error::RuntimeError::Auth(msg) => {
            let exc_json = serde_json::to_string(&serde_json::json!([msg]))
                .unwrap_or_else(|_| "[]".to_string());
            ("AuthenticationError".to_string(), exc_json)
        }
        error::RuntimeError::NotFound(msg) => {
            let exc_json = serde_json::to_string(&serde_json::json!([msg]))
                .unwrap_or_else(|_| "[]".to_string());
            ("DoesNotExistError".to_string(), exc_json)
        }
        _ => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": format!("{}", e) })),
            );
        }
    };

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "exc": exc_json,
            "exc_type": exc_type,
            "_server_messages": "[]",
        })),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    #[test]
    fn parse_query_preserving_plus_keeps_literal_plus_in_values() {
        // Microsoft's personal-account authorization codes are long,
        // custom-format strings that can contain an unescaped '+'. axum's
        // default Query extractor (via serde_urlencoded/form_urlencoded)
        // decodes '+' as a space -- correct for POST bodies, wrong for URI
        // query strings -- silently corrupting the code before we ever send
        // it to Microsoft.
        let params = parse_query_preserving_plus("code=abc+def&state=xyz");
        assert_eq!(params.get("code").map(String::as_str), Some("abc+def"));
        assert_eq!(params.get("state").map(String::as_str), Some("xyz"));
    }

    #[test]
    fn parse_query_preserving_plus_still_decodes_percent_encoding() {
        let params = parse_query_preserving_plus("code=abc%2Bdef&note=a%20b");
        assert_eq!(params.get("code").map(String::as_str), Some("abc+def"));
        assert_eq!(params.get("note").map(String::as_str), Some("a b"));
    }

    #[tokio::test]
    async fn method_response_redirect_sets_location_and_cookie() {
        let response = MethodResponse::Redirect {
            location: "/desk".to_string(),
            cookie: Some("sid=abc123; Path=/; HttpOnly; SameSite=Lax; Max-Age=86400".to_string()),
        }
        .into_response();

        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(
            response
                .headers()
                .get("location")
                .unwrap()
                .to_str()
                .unwrap(),
            "/desk"
        );
        assert!(
            response
                .headers()
                .get_all("set-cookie")
                .iter()
                .any(|c| c.to_str().unwrap().starts_with("sid=abc123")),
            "redirect should set sid cookie"
        );
    }

    #[tokio::test]
    async fn method_response_json_returns_ok() {
        let response = MethodResponse::Json(serde_json::json!({ "message": "ok" })).into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["message"], "ok");
    }

    #[test]
    fn parse_filters_preserves_array_operators() {
        let raw = r#"{"status":["in",["Draft","Submitted"]],"age": [">", 18]}"#;
        let parsed = parse_filters(raw).unwrap();
        assert!(matches!(parsed["status"], FilterCondition::In(_)));
        assert!(matches!(parsed["age"], FilterCondition::Gt(_)));
    }

    #[test]
    fn parse_fields_to_fetch_parses_json_array_and_drops_bad_identifiers() {
        let raw = r#"["hostname","ip_address"]"#.to_string();
        assert_eq!(
            parse_fields_to_fetch(Some(&raw)),
            vec!["hostname".to_string(), "ip_address".to_string()]
        );
        // Non-JSON, empty, and unsafe identifiers all yield nothing usable.
        assert!(parse_fields_to_fetch(None).is_empty());
        assert!(parse_fields_to_fetch(Some(&"hostname".to_string())).is_empty());
        assert!(
            parse_fields_to_fetch(Some(&r#"["name\"; DROP TABLE x --"]"#.to_string())).is_empty()
        );
    }

    #[test]
    fn frappe_error_response_returns_frappe_shape_for_python() {
        let err = error::RuntimeError::Python("ValueError: invalid email".into());
        let (status, Json(body)) = frappe_error_response(err);
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["exc_type"], "ValueError");
        assert!(body["exc"].as_str().unwrap().contains("invalid email"));
        assert_eq!(body["_server_messages"], "[]");
    }

    #[test]
    fn search_link_select_columns_includes_title_field() {
        assert_eq!(
            search_link_select_columns(Some("title")),
            r#""name", "title""#
        );
        assert_eq!(search_link_select_columns(None), r#""name""#);
        assert_eq!(search_link_select_columns(Some("")), r#""name""#);
        assert_eq!(search_link_select_columns(Some("name")), r#""name""#);
    }

    #[test]
    fn search_link_row_to_json_uses_title_as_description() {
        let mut row = HashMap::new();
        row.insert("name".to_string(), Value::String("uuid-1234".into()));
        row.insert("title".to_string(), Value::String("Web Server 01".into()));
        let result = search_link_row_to_json(row, Some("title")).unwrap();
        assert_eq!(result["value"], "uuid-1234");
        assert_eq!(result["description"], "Web Server 01");
    }

    #[test]
    fn search_link_row_to_json_falls_back_to_name() {
        // No title field configured.
        let mut row = HashMap::new();
        row.insert("name".to_string(), Value::String("uuid-1234".into()));
        let result = search_link_row_to_json(row, None).unwrap();
        assert_eq!(result["description"], "uuid-1234");

        // Title column missing from the row.
        let mut row = HashMap::new();
        row.insert("name".to_string(), Value::String("uuid-1234".into()));
        let result = search_link_row_to_json(row, Some("title")).unwrap();
        assert_eq!(result["description"], "uuid-1234");

        // Null title.
        let mut row = HashMap::new();
        row.insert("name".to_string(), Value::String("uuid-1234".into()));
        row.insert("title".to_string(), Value::Null);
        let result = search_link_row_to_json(row, Some("title")).unwrap();
        assert_eq!(result["description"], "uuid-1234");

        // Empty title.
        let mut row = HashMap::new();
        row.insert("name".to_string(), Value::String("uuid-1234".into()));
        row.insert("title".to_string(), Value::String(String::new()));
        let result = search_link_row_to_json(row, Some("title")).unwrap();
        assert_eq!(result["description"], "uuid-1234");
    }

    #[test]
    fn search_link_row_to_json_skips_rows_without_name() {
        let row = HashMap::new();
        assert!(search_link_row_to_json(row, Some("title")).is_none());
    }

    #[test]
    fn title_or_name_prefers_non_empty_title() {
        assert_eq!(
            title_or_name(Some("Web Server 01"), "uuid-1234"),
            "Web Server 01"
        );
        assert_eq!(title_or_name(Some(""), "uuid-1234"), "uuid-1234");
        assert_eq!(title_or_name(None, "uuid-1234"), "uuid-1234");
    }

    #[test]
    fn doctype_table_name_matches_existing_derivation() {
        assert_eq!(
            doctype_table_name("Infrastructure Server"),
            "infrastructure_server"
        );
        assert_eq!(
            doctype_table_name("Kubernetes-Cluster"),
            "kubernetes_cluster"
        );
        assert_eq!(doctype_table_name("tabUser"), "user");
    }

    #[test]
    fn any_body_to_params_reads_flat_and_args_envelope() {
        let body = serde_json::json!({"doctype": "Infrastructure Server", "docname": "uuid-1234"});
        let params = any_body_to_params(&body);
        assert_eq!(params.get("doctype").unwrap(), "Infrastructure Server");
        assert_eq!(params.get("docname").unwrap(), "uuid-1234");

        let body = serde_json::json!({"args": "{\"doctype\":\"User\",\"docname\":\"a@b.c\"}"});
        let params = any_body_to_params(&body);
        assert_eq!(params.get("doctype").unwrap(), "User");
        assert_eq!(params.get("docname").unwrap(), "a@b.c");
        assert!(!params.contains_key("args"));
    }

    #[tokio::test]
    async fn load_doctype_from_content_merges_dynamic_fields() {
        let path = format!("/tmp/http_doctype_merge_{}.db", std::process::id());
        let _ = std::fs::remove_file(&path);
        let pool = orm::DatabasePool::connect_sqlite(&path).await.unwrap();

        pool.execute_sql(
            r#"CREATE TABLE "docfield" (
                name TEXT PRIMARY KEY,
                parent TEXT,
                parentfield TEXT,
                parenttype TEXT,
                idx INTEGER DEFAULT 0,
                fieldname TEXT,
                fieldtype TEXT,
                label TEXT,
                options TEXT,
                description TEXT,
                permlevel INTEGER DEFAULT 0,
                reqd INTEGER DEFAULT 0,
                read_only INTEGER DEFAULT 0,
                hidden INTEGER DEFAULT 0,
                in_list_view INTEGER DEFAULT 0,
                in_standard_filter INTEGER DEFAULT 0,
                in_preview INTEGER DEFAULT 0,
                in_global_search INTEGER DEFAULT 0,
                in_filter INTEGER DEFAULT 0,
                bold INTEGER DEFAULT 0,
                italic INTEGER DEFAULT 0,
                no_copy INTEGER DEFAULT 0,
                allow_in_quick_entry INTEGER DEFAULT 0,
                translatable INTEGER DEFAULT 0,
                collapsible INTEGER DEFAULT 0,
                "unique" INTEGER DEFAULT 0,
                set_only_once INTEGER DEFAULT 0,
                remember_last_selected_value INTEGER DEFAULT 0,
                ignore_user_permissions INTEGER DEFAULT 0,
                allow_on_submit INTEGER DEFAULT 0,
                report_hide INTEGER DEFAULT 0,
                search_index INTEGER DEFAULT 0,
                show_dashboard INTEGER DEFAULT 0,
                "default" TEXT,
                depends_on TEXT,
                fetch_from TEXT,
                fetch_if_empty INTEGER DEFAULT 0,
                mandatory_depends_on TEXT,
                read_only_depends_on TEXT,
                placeholder TEXT,
                tooltip TEXT,
                is_system_generated INTEGER DEFAULT 0
            )"#,
            vec![],
        )
        .await
        .unwrap();

        pool.execute_sql(
            r#"INSERT INTO "docfield" (
                name, parent, parentfield, parenttype, idx, fieldname, fieldtype, label, description
            ) VALUES (
                'User-logger_tab', 'User', 'fields', 'DocType', 100,
                'logger_tab', 'Tab Break', 'Logger', 'Log service settings'
            )"#,
            vec![],
        )
        .await
        .unwrap();

        pool.execute_sql(
            r#"INSERT INTO "docfield" (
                name, parent, parentfield, parenttype, idx, fieldname, fieldtype, label, options, description
            ) VALUES (
                'User-sebrus_log_viewer_service', 'User', 'fields', 'DocType', 101,
                'sebrus_log_viewer_service', 'Table MultiSelect', 'Sebrus Log Viewer Services',
                'User Sebrus Log Viewer Service',
                'Services this user may view logs for.'
            )"#,
            vec![],
        )
        .await
        .unwrap();

        let content = r#"{
            "name": "User",
            "doctype": "DocType",
            "field_order": ["enabled"],
            "fields": [
                {"fieldname": "enabled", "fieldtype": "Check", "label": "Enabled"}
            ]
        }"#;

        let docs = load_doctype_from_content("User", content, "", None, None, Some(&pool))
            .await
            .unwrap();
        let meta = &docs[0];
        let fields = meta.get("fields").unwrap().as_array().unwrap();
        let field_names: Vec<&str> = fields
            .iter()
            .filter_map(|f| f.get("fieldname").and_then(|v| v.as_str()))
            .collect();

        assert!(field_names.contains(&"enabled"));
        assert!(field_names.contains(&"logger_tab"));
        assert!(field_names.contains(&"sebrus_log_viewer_service"));

        let field_order = meta.get("field_order").unwrap().as_array().unwrap();
        let order_names: Vec<&str> = field_order.iter().filter_map(|v| v.as_str()).collect();
        assert!(order_names.contains(&"logger_tab"));
        assert!(order_names.contains(&"sebrus_log_viewer_service"));

        let _ = std::fs::remove_file(&path);
    }
}
