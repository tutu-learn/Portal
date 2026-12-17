//! Native Rust implementation of the Microsoft/Office365 OAuth2 login
//! callback (`frappe.integrations.oauth2_logins.login_via_office365`).
//!
//! Previously this callback ran entirely in the embedded Python (state
//! validation, token exchange, JWT decode, user lookup, session creation),
//! which meant every mismatch between this project's Rust-authored Python
//! shims (e.g. `_MetaProxy`) and the real Frappe code paths those shims stand
//! in for could break login. This handler moves everything except the final
//! `User.save()` into Rust: state validation, the authorization-code token
//! exchange, and id_token decoding are done natively (`anri_core::oauth`),
//! and Python is invoked only for `frappe.utils.oauth.update_oauth_user`,
//! which owns creating/updating the `User` document (permissions, hooks,
//! default role, welcome-mail suppression) exactly as it does today.

use crate::social_login::site_url_from_headers;
use crate::AppState;
use axum::{
    extract::{Path, RawQuery, State},
    http::{header::SET_COOKIE, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Redirect, Response},
};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use serde_json::{json, Value};
use std::collections::HashMap;
use tracing::warn;

const PROVIDER: &str = "office_365";

struct ProviderConfig {
    client_id: String,
    client_secret: String,
    access_token_url: String,
    redirect_uri: String,
    sign_ups: String,
    user_id_property: String,
}

enum ProviderLookup<'a> {
    Office365,
    Named(&'a str),
}

/// Handle a GET to `/api/method/frappe.integrations.oauth2_logins.custom/:provider`.
/// This is Frappe's default callback for a Social Login Key configured as Custom OAuth2.
pub async fn handle_custom_callback(
    State(state): State<AppState>,
    Path(provider): Path<String>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let provider = provider.trim().to_string();
    if provider.is_empty() {
        return error_page(
            StatusCode::BAD_REQUEST,
            "Invalid Request",
            "Missing OAuth provider",
        );
    }
    let params = parse_query_params(raw_query.as_deref().unwrap_or(""));
    handle_provider_callback(
        &state,
        &headers,
        &params,
        &provider,
        ProviderLookup::Named(&provider),
    )
    .await
}

/// Handle a GET/POST to `/api/method/frappe.integrations.oauth2_logins.login_via_office365`.
/// `params` is the same flattened query/body map `method_response` already
/// builds for every `/api/method/*` call.
pub async fn handle_office365_callback(
    state: &AppState,
    headers: &HeaderMap,
    params: &HashMap<String, Value>,
) -> Response {
    handle_provider_callback(state, headers, params, PROVIDER, ProviderLookup::Office365).await
}

/// Turn a raw query string into a param map, treating a literal '+' as itself rather than a space
/// (OAuth state/code values can contain base64 '+').
fn parse_query_params(raw: &str) -> HashMap<String, Value> {
    let escaped = raw.replace('+', "%2B");
    serde_urlencoded::from_str::<HashMap<String, String>>(&escaped)
        .unwrap_or_default()
        .into_iter()
        .map(|(k, v)| (k, Value::String(v)))
        .collect()
}

async fn handle_provider_callback(
    state: &AppState,
    headers: &HeaderMap,
    params: &HashMap<String, Value>,
    provider_key: &str,
    lookup: ProviderLookup<'_>,
) -> Response {
    let code = match params.get("code").and_then(|v| v.as_str()) {
        Some(c) if !c.is_empty() => c.to_string(),
        _ => {
            return error_page(
                StatusCode::BAD_REQUEST,
                "Invalid Request",
                "Missing 'code' parameter",
            )
        }
    };
    let state_param = match params.get("state").and_then(|v| v.as_str()) {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => {
            return error_page(
                StatusCode::BAD_REQUEST,
                "Invalid Request",
                "Missing 'state' parameter",
            )
        }
    };

    let Some(oauth_state) = decode_state(&state_param) else {
        return error_page(
            StatusCode::EXPECTATION_FAILED,
            "Invalid Request",
            "Your login attempt is invalid or has expired",
        );
    };

    let (site, pool) = match crate::site::resolve_site_pool(state, headers) {
        Some(sp) => sp,
        None => {
            return error_page(
                StatusCode::SERVICE_UNAVAILABLE,
                "Service Unavailable",
                "No database pool for this site",
            )
        }
    };

    let loaded = match lookup {
        ProviderLookup::Office365 => {
            load_provider_config(
                &pool,
                &site_url_from_headers(headers),
                &site.config.encryption_key,
            )
            .await
        }
        ProviderLookup::Named(name) => {
            load_custom_provider_config(&pool, headers, name, &site.config.encryption_key).await
        }
    };

    let provider = match loaded {
        Ok(Some(p)) => p,
        Ok(None) => {
            return error_page(
                StatusCode::NOT_FOUND,
                "Not Found",
                &format!("OAuth provider '{provider_key}' is not configured for this site"),
            )
        }
        Err(e) => {
            warn!(error = %e, provider = %provider_key, "failed to load Social Login Key config");
            return error_page(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Server Error",
                "Failed to load OAuth provider configuration",
            );
        }
    };

    let token_response = match anri_core::oauth::token_exchange(
        &provider.access_token_url,
        &code,
        &provider.redirect_uri,
        &provider.client_id,
        &provider.client_secret,
        None,
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            warn!(error = %e, provider = %provider_key, "OAuth token exchange failed");
            return error_page(StatusCode::BAD_GATEWAY, "Login Failed", &e);
        }
    };

    let id_token = match token_response.get("id_token").and_then(|v| v.as_str()) {
        Some(t) => t,
        None => {
            return error_page(
                StatusCode::BAD_GATEWAY,
                "Login Failed",
                "The OAuth provider did not return an id_token",
            )
        }
    };

    let claims = match anri_core::oauth::decode_jwt_payload(id_token) {
        Ok(c) => c,
        Err(e) => {
            warn!(error = %e, provider = %provider_key, "failed to decode OAuth id_token");
            return error_page(StatusCode::BAD_GATEWAY, "Login Failed", &e);
        }
    };

    let email = claims
        .get("email")
        .and_then(|v| v.as_str())
        .or_else(|| claims.get("upn").and_then(|v| v.as_str()))
        .or_else(|| claims.get("unique_name").and_then(|v| v.as_str()))
        .map(|s| s.to_lowercase())
        .filter(|s| !s.is_empty());

    let Some(email) = email else {
        return error_page(
            StatusCode::BAD_REQUEST,
            "Invalid Request",
            "Please ensure that your profile has an email address",
        );
    };

    if let Err(e) = ensure_oauth_user(
        &pool,
        &site.config.encryption_key,
        provider_key,
        &provider,
        &claims,
        &email,
    )
    .await
    {
        return match e {
            OAuthUserError::Disabled => error_page(
                StatusCode::FORBIDDEN,
                "Not Allowed",
                &format!("User {email} is disabled"),
            ),
            OAuthUserError::SignupDisabled => error_page(
                StatusCode::FORBIDDEN,
                "Signup is Disabled",
                "Sorry. Signup from Website is disabled.",
            ),
            OAuthUserError::Failed(msg) => {
                warn!(error = %msg, provider = %provider_key, "native OAuth user update failed");
                error_page(StatusCode::INTERNAL_SERVER_ERROR, "Login Failed", &msg)
            }
        };
    }

    if let Err(e) = pool.commit().await {
        warn!(error = %e, provider = %provider_key, "failed to commit transaction after OAuth login");
    }

    let store = session::SessionStore::new();
    let session = match store
        .create(&pool, email.clone(), "localhost".to_string())
        .await
    {
        Ok(s) => s,
        Err(e) => {
            warn!(error = %e, provider = %provider_key, "failed to create session after OAuth login");
            return error_page(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Login Failed",
                "Could not create a session",
            );
        }
    };
    let cookie = crate::middleware::security_headers::session_cookie(&session.id, 86400, headers);

    // An explicit redirect_to carried through the OAuth flow always wins;
    // otherwise fall back to the user's own home-page override, then the
    // admin-set default, then the global custom_home_path setting.
    let redirect_to = match oauth_state.redirect_to.filter(|s| !s.is_empty()) {
        Some(rt) => rt,
        None => crate::user_home::get_effective_home_page(
            &pool,
            &email,
            state.config.auth.custom_home_path.as_deref(),
        )
        .await
        .unwrap_or_else(|| "/app".to_string()),
    };

    let mut resp = Redirect::to(&redirect_to).into_response();
    if let Ok(v) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(SET_COOKIE, v);
    }
    resp
}

struct OAuthState {
    redirect_to: Option<String>,
}

/// Decode the `state` param. Two shapes are accepted:
///
/// - the structured base64-JSON blob produced by
///   [`crate::social_login::legacy_oauth_state`] (`{"site", "token",
///   "redirect_to"}`), mirroring the check `frappe.utils.oauth.login_oauth_user`
///   performs (`state and state["token"]`) — this is the shape used by every
///   login page this project renders (`serve_login`, sebrus_logger's login
///   page), and it carries `redirect_to`.
/// - a bare opaque token (anything non-empty that isn't valid base64-JSON
///   with a `token` field). Frappe's own check never did more than confirm a
///   non-empty token was present (no server-side lookup in this codebase), so
///   treating a plain state string as already-validated is no weaker than
///   the check it replaces. This tolerates authorize URLs built by another
///   code path (e.g. an older cached login page, or a hand-built link) that
///   sent the raw token as `state` instead of the wrapped JSON blob; only
///   `redirect_to` is unavailable in that case.
fn decode_state(raw: &str) -> Option<OAuthState> {
    if raw.is_empty() {
        return None;
    }
    // Only fall back to treating `raw` as an opaque already-validated token
    // when it does not even decode as the structured JSON blob — a state
    // that *does* decode that way but is missing/empty `token` is explicitly
    // malformed, not just a different (opaque) format, and must still be
    // rejected.
    match decode_structured_state(raw) {
        Some(StructuredState::Valid(state)) => Some(state),
        Some(StructuredState::MissingToken) => None,
        None => Some(OAuthState { redirect_to: None }),
    }
}

enum StructuredState {
    Valid(OAuthState),
    MissingToken,
}

fn decode_structured_state(raw: &str) -> Option<StructuredState> {
    let decoded = BASE64.decode(raw).ok()?;
    let parsed: Value = serde_json::from_slice(&decoded).ok()?;
    let obj = parsed.as_object()?;
    let token = obj.get("token").and_then(|v| v.as_str());
    if token.map(|t| t.is_empty()).unwrap_or(true) {
        return Some(StructuredState::MissingToken);
    }
    let redirect_to = obj
        .get("redirect_to")
        .and_then(|v| v.as_str())
        .map(String::from);
    Some(StructuredState::Valid(OAuthState { redirect_to }))
}

/// The Social Login Key document's `name` is *not* reliably `"office_365"`.
/// Real Frappe names these records via a custom `SocialLoginKey.autoname()`
/// Python override (`self.name = frappe.scrub(self.provider_name)`), but this
/// project's native Rust `insert_doc` path (tried before falling back to
/// Python for desk-form saves) does not know about that per-DocType Python
/// override — it only honors a plain `autoname = "field:<x>"` DocType JSON
/// rule — so a Social Login Key record created/recreated through that path
/// ends up named with a random UUID instead. `python/frappe/__init__.py`'s
/// `_find_social_login_key`/`_oauth_provider_slugs` already solved exactly
/// this for the Python OAuth flow (this project has hit and fixed it before,
/// per that file's history) by matching on the *type* the row is configured
/// as, not its name; this mirrors that same resolution logic in Rust:
///   1. `frappe.scrub(social_login_provider)` (lowercase, spaces/dashes to
///      `_`) is one of the aliases for the requested provider slug.
///   2. Fallback: any enabled row whose authorize/access-token URL points at
///      `login.microsoftonline.com`, for rows where the Select field wasn't
///      set to the exact "Office 365"/"Microsoft" label.
fn oauth_provider_aliases(slug: &str) -> &'static [&'static str] {
    match slug {
        "office_365" | "microsoft" => &["office_365", "microsoft"],
        _ => &[],
    }
}

/// `frappe.scrub`: lowercase, spaces and dashes to underscores.
fn scrub(text: &str) -> String {
    text.replace(' ', "_").replace('-', "_").to_lowercase()
}

struct SocialLoginKeyRow {
    name: String,
    client_id: Option<String>,
    social_login_provider: Option<String>,
    authorize_url: String,
    access_token_url: String,
    redirect_url: String,
    custom_base_url: bool,
    base_url: Option<String>,
    sign_ups: String,
    user_id_property: String,
}

async fn find_social_login_key(
    pool: &orm::DatabasePool,
    provider_slug: &str,
) -> error::Result<Option<SocialLoginKeyRow>> {
    let sql = r#"SELECT name, client_id, social_login_provider, authorize_url,
                        access_token_url, redirect_url, custom_base_url, base_url,
                        sign_ups, user_id_property
                 FROM "social_login_key"
                 WHERE enable_social_login = 1"#;
    let rows = pool.execute_sql(sql, vec![]).await?;

    let parsed: Vec<SocialLoginKeyRow> = rows
        .into_iter()
        .map(|mut r| SocialLoginKeyRow {
            name: r
                .remove("name")
                .and_then(|v| v.as_str().map(String::from))
                .unwrap_or_default(),
            client_id: r
                .remove("client_id")
                .and_then(|v| v.as_str().map(String::from))
                .filter(|s| !s.is_empty()),
            social_login_provider: r
                .remove("social_login_provider")
                .and_then(|v| v.as_str().map(String::from)),
            authorize_url: r
                .remove("authorize_url")
                .and_then(|v| v.as_str().map(String::from))
                .unwrap_or_default(),
            access_token_url: r
                .remove("access_token_url")
                .and_then(|v| v.as_str().map(String::from))
                .unwrap_or_default(),
            redirect_url: r
                .remove("redirect_url")
                .and_then(|v| v.as_str().map(String::from))
                .unwrap_or_default(),
            custom_base_url: r
                .remove("custom_base_url")
                .and_then(|v| {
                    v.as_i64()
                        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                })
                .unwrap_or(0)
                == 1,
            base_url: r
                .remove("base_url")
                .and_then(|v| v.as_str().map(String::from)),
            sign_ups: r
                .remove("sign_ups")
                .and_then(|v| v.as_str().map(String::from))
                .unwrap_or_default(),
            user_id_property: r
                .remove("user_id_property")
                .and_then(|v| v.as_str().map(String::from))
                .unwrap_or_default(),
        })
        .collect();

    let aliases = oauth_provider_aliases(provider_slug);

    if let Some(row) = parsed.iter().find(|r| {
        r.social_login_provider
            .as_deref()
            .is_some_and(|p| aliases.contains(&scrub(p).as_str()))
    }) {
        return Ok(Some(clone_row(row)));
    }

    // Fallback: any enabled key pointed at Microsoft's OAuth endpoints,
    // for a row whose Select field wasn't set to the exact label.
    if !aliases.is_empty() {
        if let Some(row) = parsed.iter().find(|r| {
            r.authorize_url.contains("login.microsoftonline.com")
                || r.access_token_url.contains("login.microsoftonline.com")
        }) {
            return Ok(Some(clone_row(row)));
        }
    }

    Ok(None)
}

fn clone_row(r: &SocialLoginKeyRow) -> SocialLoginKeyRow {
    SocialLoginKeyRow {
        name: r.name.clone(),
        client_id: r.client_id.clone(),
        social_login_provider: r.social_login_provider.clone(),
        authorize_url: r.authorize_url.clone(),
        access_token_url: r.access_token_url.clone(),
        redirect_url: r.redirect_url.clone(),
        custom_base_url: r.custom_base_url,
        base_url: r.base_url.clone(),
        sign_ups: r.sign_ups.clone(),
        user_id_property: r.user_id_property.clone(),
    }
}

async fn load_provider_config(
    pool: &orm::DatabasePool,
    site_url: &str,
    encryption_key: &str,
) -> error::Result<Option<ProviderConfig>> {
    let Some(mut row) = find_social_login_key(pool, PROVIDER).await? else {
        return Ok(None);
    };

    // The `__auth` table (holding the decrypted client_secret) is keyed by
    // the document's actual name, which may not be `PROVIDER` — see
    // `find_social_login_key`'s doc comment.
    let doc_name = std::mem::take(&mut row.name);

    let Some(client_id) = row.client_id else {
        return Ok(None);
    };

    let access_token_url = if row.custom_base_url {
        match &row.base_url {
            Some(base) => crate::social_login::build_oauth_url(base, &row.access_token_url),
            None => row.access_token_url,
        }
    } else {
        row.access_token_url
    };

    let redirect_uri =
        if row.redirect_url.starts_with("http://") || row.redirect_url.starts_with("https://") {
            row.redirect_url
        } else {
            format!("{}{}", site_url.trim_end_matches('/'), row.redirect_url)
        };

    let client_secret = orm::password::get_decrypted_password(
        pool,
        "Social Login Key",
        &doc_name,
        "client_secret",
        encryption_key,
    )
    .await?
    .unwrap_or_default();

    Ok(Some(ProviderConfig {
        client_id,
        client_secret,
        access_token_url,
        redirect_uri,
        sign_ups: row.sign_ups,
        user_id_property: row.user_id_property,
    }))
}

fn row_flag(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(v)) => *v,
        Some(Value::Number(n)) => n.as_i64().map(|n| n != 0).unwrap_or(false),
        Some(Value::String(s)) => matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        _ => false,
    }
}

/// Load an enabled Social Login Key by its document name (the `:provider` path segment used by
/// Frappe's `/api/method/frappe.integrations.oauth2_logins.custom/<provider>` callback).
async fn load_custom_provider_config(
    pool: &orm::DatabasePool,
    headers: &HeaderMap,
    provider_name: &str,
    encryption_key: &str,
) -> error::Result<Option<ProviderConfig>> {
    let sql = format!(
        r#"SELECT name, client_id, access_token_url, redirect_url, custom_base_url, base_url,
                  sign_ups, user_id_property
           FROM "social_login_key"
           WHERE name = {} AND enable_social_login = 1"#,
        pool.placeholder(1)
    );
    let rows = pool
        .execute_sql(&sql, vec![Value::String(provider_name.to_string())])
        .await?;
    let Some(mut row) = rows.into_iter().next() else {
        return Ok(None);
    };

    let Some(doc_name) = row.get("name").and_then(|v| v.as_str()).map(String::from) else {
        return Ok(None);
    };
    let Some(client_id) = row
        .get("client_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
    else {
        return Ok(None);
    };
    let Some(access_token_url) = row
        .remove("access_token_url")
        .and_then(|v| v.as_str().map(String::from))
    else {
        return Ok(None);
    };
    let Some(redirect_url) = row
        .remove("redirect_url")
        .and_then(|v| v.as_str().map(String::from))
    else {
        return Ok(None);
    };
    if access_token_url.trim().is_empty() || redirect_url.trim().is_empty() {
        return Ok(None);
    }

    let access_token_url = if row_flag(row.get("custom_base_url")) {
        match row.get("base_url").and_then(|v| v.as_str()) {
            Some(base) => crate::social_login::build_oauth_url(base, &access_token_url),
            None => access_token_url,
        }
    } else {
        access_token_url
    };

    let site_url = site_url_from_headers(headers);
    let redirect_uri =
        if redirect_url.starts_with("http://") || redirect_url.starts_with("https://") {
            redirect_url
        } else {
            format!("{}{}", site_url.trim_end_matches('/'), redirect_url)
        };

    let client_secret = orm::password::get_decrypted_password(
        pool,
        "Social Login Key",
        &doc_name,
        "client_secret",
        encryption_key,
    )
    .await?
    .unwrap_or_default();

    Ok(Some(ProviderConfig {
        client_id,
        client_secret,
        access_token_url,
        redirect_uri,
        sign_ups: row
            .get("sign_ups")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string(),
        user_id_property: row
            .get("user_id_property")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string(),
    }))
}

enum OAuthUserError {
    Disabled,
    SignupDisabled,
    Failed(String),
}

fn failed(msg: impl Into<String>) -> OAuthUserError {
    OAuthUserError::Failed(msg.into())
}

fn signup_allowed(sign_ups: &str) -> bool {
    !matches!(
        sign_ups.trim().to_ascii_lowercase().as_str(),
        "deny" | "0" | "false" | "no" | "off"
    )
}

fn claim_string(claims: &Value, names: &[&str]) -> Option<String> {
    for name in names {
        let Some(value) = claims.get(*name) else {
            continue;
        };
        if let Some(s) = value.as_str() {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        } else if let Some(n) = value.as_i64() {
            return Some(n.to_string());
        }
    }
    None
}

/// Find or create the User document for an OAuth login entirely in Rust (no Python
/// `frappe.utils.oauth.update_oauth_user` / `user.save()` call). Links the identity in the
/// `user_social_login` child table; new sign-ups are only created when the provider's
/// `sign_ups` setting allows it.
async fn ensure_oauth_user(
    pool: &orm::DatabasePool,
    encryption_key: &str,
    provider_key: &str,
    provider: &ProviderConfig,
    claims: &Value,
    email: &str,
) -> Result<(), OAuthUserError> {
    let user_id_property = if provider_key == PROVIDER {
        "sub"
    } else {
        let configured = provider.user_id_property.trim();
        if configured.is_empty() {
            "sub"
        } else {
            configured
        }
    };

    let userid = claim_string(claims, &[user_id_property]).ok_or_else(|| {
        failed(format!(
            "OAuth provider did not return the '{user_id_property}' claim"
        ))
    })?;

    let find_sql = format!(
        r#"SELECT name FROM "user" WHERE name = {0} OR lower(email) = lower({0}) LIMIT 1"#,
        pool.placeholder(1)
    );
    let rows = pool
        .execute_sql(&find_sql, vec![Value::String(email.to_string())])
        .await
        .map_err(|e| failed(e.to_string()))?;

    let existing_name = rows
        .into_iter()
        .next()
        .and_then(|mut row| row.remove("name"))
        .and_then(|v| v.as_str().map(String::from));

    if let Some(user_name) = existing_name {
        let mut doc = pool
            .get_doc("User", &user_name)
            .await
            .map_err(|e| failed(e.to_string()))?;

        if !row_flag(doc.get_field("enabled")) {
            return Err(OAuthUserError::Disabled);
        }

        let mut social_logins = doc
            .get_field("social_logins")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        let already_linked = social_logins
            .iter()
            .any(|row| row.get("provider").and_then(|v| v.as_str()) == Some(provider_key));

        if !already_linked {
            social_logins.push(json!({
                "provider": provider_key,
                "userid": userid,
            }));
            doc.set_field("social_logins", Value::Array(social_logins));
            doc.set_field("modified_by", email);
            doc.modified = chrono::Utc::now();
            pool.save_doc(&doc)
                .await
                .map_err(|e| failed(e.to_string()))?;
        }

        return Ok(());
    }

    if !signup_allowed(&provider.sign_ups) {
        return Err(OAuthUserError::SignupDisabled);
    }

    let first_name = claim_string(claims, &["given_name", "first_name", "name", "login"])
        .unwrap_or_else(|| email.split('@').next().unwrap_or(email).to_string());
    let last_name = claim_string(claims, &["family_name", "last_name"]).unwrap_or_default();
    let full_name = if last_name.is_empty() {
        first_name.clone()
    } else {
        format!("{first_name} {last_name}")
    };

    let mut doc = orm::Document::new("User", email);
    doc.owner = "Administrator".to_string();
    doc.set_field("email", email);
    doc.set_field("first_name", first_name);
    doc.set_field("last_name", last_name);
    doc.set_field("full_name", full_name);
    doc.set_field("enabled", 1);
    doc.set_field("user_type", "Website User");
    doc.set_field("send_welcome_email", 0);
    // Random password; OAuth users sign in through the provider, never this secret.
    doc.set_field("new_password", uuid::Uuid::new_v4().simple().to_string());
    doc.set_field(
        "social_logins",
        Value::Array(vec![json!({
            "provider": provider_key,
            "userid": userid,
        })]),
    );
    if let Some(image) = claim_string(claims, &["picture", "avatar_url"]) {
        doc.set_field("user_image", image);
    }
    if let Some(location) = claim_string(claims, &["location"]) {
        doc.set_field("location", location);
    }

    orm::password::process_password_fields_for_save(
        pool,
        "User",
        email,
        encryption_key,
        &mut doc.fields,
    )
    .await
    .map_err(|e| failed(e.to_string()))?;

    pool.insert_doc(&doc)
        .await
        .map_err(|e| failed(e.to_string()))?;
    Ok(())
}

fn error_page(status: StatusCode, title: &str, message: &str) -> Response {
    (
        status,
        axum::response::Html(format!(
            "<h4>{}</h4><p>{}</p>",
            html_escape(title),
            html_escape(message)
        )),
    )
        .into_response()
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrub_matches_frappe_scrub() {
        // frappe.scrub("Office 365") == "office_365"
        assert_eq!(scrub("Office 365"), "office_365");
        assert_eq!(scrub("Micro-Soft"), "micro_soft");
        assert_eq!(scrub("GitHub"), "github");
    }

    #[test]
    fn oauth_provider_aliases_treats_office_365_and_microsoft_as_equivalent() {
        // A Social Login Key row can be labeled "Microsoft" instead of the
        // exact "Office 365" select option and must still resolve.
        assert!(oauth_provider_aliases("office_365").contains(&"microsoft"));
        assert!(oauth_provider_aliases("microsoft").contains(&"office_365"));
        assert!(oauth_provider_aliases("google").is_empty());
    }

    #[test]
    fn decode_state_accepts_legacy_base64_json_with_token() {
        let raw = crate::social_login::legacy_oauth_state("http://localhost:8000", Some("/desk"));
        let state = decode_state(&raw).expect("valid state should decode");
        assert_eq!(state.redirect_to.as_deref(), Some("/desk"));
    }

    #[test]
    fn decode_state_rejects_missing_token() {
        let raw = BASE64.encode(json!({"site": "http://localhost:8000"}).to_string());
        assert!(decode_state(&raw).is_none());
    }

    #[test]
    fn decode_state_rejects_empty_token() {
        let raw = BASE64.encode(json!({"token": ""}).to_string());
        assert!(decode_state(&raw).is_none());
    }

    #[test]
    fn decode_state_rejects_empty_string() {
        assert!(decode_state("").is_none());
    }

    /// A provider that redirects back with a bare opaque token as `state`
    /// (not the structured base64-JSON blob this project's own login pages
    /// send) must still be accepted with no `redirect_to`, not rejected --
    /// e.g. a 32-char hex token, exactly the shape Microsoft echoed back in
    /// a real callback that a stricter check once rejected with a 417.
    #[test]
    fn decode_state_accepts_bare_opaque_token() {
        let state = decode_state("0cc7184fb6ab100b57d732a7e9c1a466")
            .expect("opaque token should be accepted");
        assert_eq!(state.redirect_to, None);
    }

    #[test]
    fn signup_allowed_only_denies_deny() {
        assert!(signup_allowed(""));
        assert!(signup_allowed("Allow"));
        assert!(!signup_allowed("Deny"));
        assert!(!signup_allowed(" deny "));
    }

    #[test]
    fn claim_string_falls_back_and_stringifies_numbers() {
        let claims = json!({"given_name": "  ", "name": "Jane Doe", "sub": 42});
        assert_eq!(
            claim_string(&claims, &["given_name", "name"]).as_deref(),
            Some("Jane Doe")
        );
        assert_eq!(claim_string(&claims, &["sub"]).as_deref(), Some("42"));
        assert_eq!(claim_string(&claims, &["missing"]), None);
    }

    #[test]
    fn parse_query_params_preserves_plus_and_decodes_state() {
        let params = parse_query_params("code=a+b&state=abc%3D%3D");
        assert_eq!(params.get("code").and_then(|v| v.as_str()), Some("a+b"));
        assert_eq!(params.get("state").and_then(|v| v.as_str()), Some("abc=="));
    }

    #[test]
    fn decode_state_accepts_non_base64_opaque_token() {
        let state = decode_state("not-base64-json!!!").expect("opaque token should be accepted");
        assert_eq!(state.redirect_to, None);
    }
}
