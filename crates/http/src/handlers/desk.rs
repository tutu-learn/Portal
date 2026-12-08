use crate::extract::AnyBody;
use crate::middleware::auth::authenticate_request;
use crate::site::resolve_site_pool;
use crate::social_login::{site_url_from_headers, social_login_urls, SocialLoginProvider};
use crate::user_home::get_effective_home_page;
use crate::AppState;
use axum::{
    extract::{OriginalUri, Query, RawQuery, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
    Json,
};
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

#[derive(Serialize)]
struct LoginRedirectQuery<'a> {
    #[serde(rename = "redirect-to")]
    redirect_to: &'a str,
}

const CUSTOM_DESK_TEMPLATE: &str = include_str!("../../assets/custom-desk.html");
const CUSTOM_DESK_CSS: &str = include_str!("../../assets/custom-desk.css");
const CUSTOM_DESK_JS: &str = include_str!("../../assets/custom-desk.js");

/// Known DocType-backed pages that are served as standalone Rust app UIs.
/// Desk workspace links point at `/desk/<page>`; bounce direct hits to the
/// standalone page so the custom desk never has to render them.
fn standalone_page_target(path: &str) -> Option<&'static str> {
    match path {
        "/desk/actions-ide" => Some("/audit_ready/actions-ide"),
        "/desk/ops-portal" => Some("/audit_ready/ops-portal"),
        "/desk/integrations" => Some("/audit_ready/integrations"),
        "/desk/user-audit" => Some("/audit_ready/user-audit"),
        "/desk/time-sheet" => Some("/audit_ready/time-sheet"),
        "/desk/organogram" => Some("/audit_ready/organogram"),
        "/desk/server-token-ui" => Some("/kiff_logger/token-ui"),
        "/desk/s2s-token-ui" => Some("/audit_ready/s2s-token-ui"),
        "/desk/timesheet-token-ui" => Some("/audit_ready/timesheet-token-ui"),
        _ => None,
    }
}

/// Serve the custom workspace desk.
///
/// This replaces the Frappe Desk SPA for workspace, list and form routes. The
/// workspace metadata is the same DocType-backed data the Frappe desk consumes
/// (`workspace` + child tables), so existing workspace JSON keeps working.
///
/// Forms are gated to `Administrator`, `System Manager` and `SQL Executor`
/// (write-capable SQL access). Everyone else gets workspace pages and
/// read-only lists.
pub async fn serve_custom_desk(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
) -> Response {
    let user = extract_user_from_request(&state, &headers).await;

    if user.is_none() {
        let redirect_to = uri
            .path_and_query()
            .map(|pq| pq.to_string())
            .unwrap_or_else(|| "/desk".into());
        let query = serde_urlencoded::to_string(&LoginRedirectQuery {
            redirect_to: &redirect_to,
        })
        .unwrap_or_else(|_| format!("redirect-to={}", redirect_to));
        let target = custom_login_target(&state.config, Some(&query))
            .unwrap_or_else(|| format!("/login?{}", query));
        return Redirect::temporary(&target).into_response();
    }

    let user_name = user.unwrap_or_default();

    // Per-user home page: an exact / or /desk request redirects to the user's
    // configured home_page when one is set and is not /desk itself.
    if uri.path() == "/desk" || uri.path() == "/" {
        if let Some((_, pool)) = resolve_site_pool(&state, &headers) {
            if let Some(target) = get_effective_home_page(
                &pool,
                &user_name,
                state.config.auth.custom_home_path.as_deref(),
            )
            .await
            {
                if !target.is_empty() && target != "/desk" {
                    return Redirect::temporary(&target).into_response();
                }
            }
        }
    }

    if let Some(target) = standalone_page_target(uri.path()) {
        return Redirect::temporary(target).into_response();
    }

    let (workspace_pages, full_name, can_manage_forms, can_view_sql) =
        match resolve_site_pool(&state, &headers) {
            Some((_, pool)) => {
                let roles = state
                    .permissions
                    .get_roles(&pool, &user_name)
                    .await
                    .unwrap_or_default();
                let is_admin = user_name == "Administrator"
                    || roles.iter().any(|role| role == "System Manager");
                let can_manage_forms = is_admin || roles.iter().any(|role| role == "SQL Executor");
                let can_view_sql =
                    can_manage_forms || roles.iter().any(|role| role == "SQL Viewer");
                let desk_access = is_admin || roles.iter().any(|role| role == "Desk User");

                let pages = if desk_access {
                    let blocked_modules = get_blocked_modules(&pool, &user_name)
                        .await
                        .unwrap_or_default();
                    let visible_apps: Option<HashSet<String>> = if is_admin {
                        None
                    } else {
                        Some(
                            state
                                .rust_apps
                                .apps()
                                .iter()
                                .map(|app| app.name().to_string())
                                .collect(),
                        )
                    };
                    match query_boot_data(&pool, &blocked_modules, visible_apps.as_ref()).await {
                        Ok((workspaces, _, _, _, _)) => {
                            let (workspaces_value, _, _) =
                                build_workspace_boot_objects(&workspaces, false);
                            workspaces_value
                                .get("pages")
                                .cloned()
                                .unwrap_or_else(|| json!([]))
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "failed to load workspaces for custom desk");
                            json!([])
                        }
                    }
                } else {
                    json!([])
                };

                let full_name = user_full_name(&pool, &user_name).await;
                (pages, full_name, can_manage_forms, can_view_sql)
            }
            None => (json!([]), user_name.clone(), false, false),
        };

    // Forms are privileged: if a non-privileged user deep-links a document
    // route (`/desk/<doctype>/<name>`), bounce them back to the list instead
    // of serving the form shell. The APIs still enforce row-level permissions
    // for any direct request.
    if !can_manage_forms {
        if let Some(rest) = uri.path().strip_prefix("/desk/") {
            let segments: Vec<&str> = rest.split('/').filter(|part| !part.is_empty()).collect();
            if segments.len() >= 2 {
                return Redirect::temporary(&format!("/desk/{}", segments[0])).into_response();
            }
        }
    }

    let boot = json!({
        "user": {
            "name": user_name,
            "full_name": full_name,
        },
        "can_manage_forms": can_manage_forms,
        "can_view_sql": can_view_sql,
        "csrf_token": uuid::Uuid::new_v4().to_string(),
        "workspaces": workspace_pages,
    });

    // Never let user-authored workspace content terminate the script tag.
    let boot_json = script_safe_json(&boot);

    let html = CUSTOM_DESK_TEMPLATE
        .replace("{{CSS}}", CUSTOM_DESK_CSS)
        .replace("{{JS}}", CUSTOM_DESK_JS)
        .replace("{{BOOT_JSON}}", &boot_json);

    axum::response::Html(html).into_response()
}

/// Serialize a value for inline injection into a `<script>` block. Workspace
/// content is user-authored, so `<`, `>`, `&` are escaped to prevent a
/// `</script>` sequence from terminating the block.
fn script_safe_json(value: &Value) -> String {
    serde_json::to_string(value)
        .unwrap_or_else(|_| "{}".to_string())
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
}

async fn user_full_name(pool: &orm::DatabasePool, user: &str) -> String {
    match pool
        .execute_sql(
            r#"SELECT full_name FROM "user" WHERE name = ?"#,
            vec![Value::String(user.to_string())],
        )
        .await
    {
        Ok(rows) => rows
            .into_iter()
            .next()
            .and_then(|mut row| row.remove("full_name"))
            .and_then(|value| value.as_str().map(String::from))
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| user.to_string()),
        Err(_) => user.to_string(),
    }
}

async fn extract_user_from_request(state: &AppState, headers: &HeaderMap) -> Option<String> {
    let cookie_header = headers.get("cookie")?.to_str().ok()?;
    let sid = extract_cookie_value(cookie_header, "sid")?;

    let (_, pool) = resolve_site_pool(state, headers)?;
    let store = session::SessionStore::new();
    match store.get(&pool, &sid).await {
        Ok(Some(session)) if !session.is_expired() => {
            match session::user_is_enabled(&pool, &session.user).await {
                Ok(true) => Some(session.user),
                Ok(false) => {
                    // Disabled/deleted account: revoke the retained sid before
                    // refusing to render the desk.
                    let _ = store.delete_user_sessions(&pool, &session.user).await;
                    None
                }
                Err(_) => None,
            }
        }
        _ => None,
    }
}

fn extract_cookie_value(header: &str, name: &str) -> Option<String> {
    for pair in header.split(';') {
        let pair = pair.trim();
        if let Some((key, value)) = pair.split_once('=') {
            if key.trim() == name {
                return Some(value.trim().to_string());
            }
        }
    }
    None
}

/// Load child-table rows for a set of workspaces and group them by workspace name.
/// Returns a map of workspace name -> Vec<row-as-Value> for the requested child table.
async fn load_workspace_children(
    pool: &orm::DatabasePool,
    table: &str,
    parentfield: &str,
    columns: &[&str],
) -> error::Result<HashMap<String, Vec<Value>>> {
    let cols = columns.join(", ");
    let sql = format!(
        r#"SELECT {} FROM "{}" WHERE parenttype = 'Workspace' AND parentfield = '{}' ORDER BY COALESCE(idx, 0)"#,
        cols, table, parentfield
    );
    let rows = match pool.execute_sql(&sql, vec![]).await {
        Ok(rows) => rows,
        // Some child tables may not exist on a fresh/empty site; treat them as
        // empty so bootinfo still builds without crashing.
        Err(e) => {
            tracing::debug!(
                "workspace child table {} not available for bootinfo: {}",
                table,
                e
            );
            return Ok(HashMap::new());
        }
    };

    let mut grouped: HashMap<String, Vec<Value>> = HashMap::new();
    for mut row in rows {
        if let Some(parent) = row
            .remove("parent")
            .and_then(|v| v.as_str().map(String::from))
        {
            grouped
                .entry(parent)
                .or_default()
                .push(Value::Object(row.into_iter().collect()));
        }
    }
    Ok(grouped)
}

/// Attach workspace child tables (links, shortcuts, charts, number_cards,
/// quick_lists, custom_blocks) to each workspace object. The Frappe 16 desk
/// renders cards/shortcuts from these arrays, so without them the workspace
/// appears empty even when the user has permission to read the DocTypes.
async fn attach_workspace_children(
    pool: &orm::DatabasePool,
    workspaces: &mut [Value],
) -> error::Result<()> {
    let child_specs: Vec<(&str, &str, Vec<&str>)> = vec![
        (
            "workspace_link",
            "links",
            vec![
                "name",
                "creation",
                "modified",
                "owner",
                "idx",
                "parent",
                "type",
                "label",
                "icon",
                "hidden",
                "link_type",
                "link_to",
                "dependencies",
                "only_for",
                "onboard",
                "is_query_report",
                "link_count",
                "description",
                "report_ref_doctype",
            ],
        ),
        (
            "workspace_shortcut",
            "shortcuts",
            vec![
                "name",
                "creation",
                "modified",
                "owner",
                "idx",
                "parent",
                "type",
                "link_to",
                "doc_view",
                "label",
                "icon",
                "restrict_to_domain",
                "stats_filter",
                "color",
                "format",
                "url",
                "kanban_board",
                "report_ref_doctype",
            ],
        ),
        (
            "workspace_chart",
            "charts",
            vec![
                "name",
                "creation",
                "modified",
                "owner",
                "idx",
                "parent",
                "chart_name",
                "label",
            ],
        ),
        (
            "workspace_number_card",
            "number_cards",
            vec![
                "name",
                "creation",
                "modified",
                "owner",
                "idx",
                "parent",
                "number_card_name",
                "label",
            ],
        ),
        (
            "workspace_quick_list",
            "quick_lists",
            vec![
                "name",
                "creation",
                "modified",
                "owner",
                "idx",
                "parent",
                "document_type",
                "label",
                "quick_list_filter",
            ],
        ),
        (
            "workspace_custom_block",
            "custom_blocks",
            vec![
                "name",
                "creation",
                "modified",
                "owner",
                "idx",
                "parent",
                "custom_block_name",
                "label",
            ],
        ),
    ];

    for (table, field, columns) in child_specs {
        let grouped = load_workspace_children(pool, table, field, &columns).await?;
        for ws in workspaces.iter_mut() {
            if let Some(obj) = ws.as_object_mut() {
                if let Some(name) = obj.get("name").and_then(|v| v.as_str()) {
                    let children = grouped.get(name).cloned().unwrap_or_default();
                    obj.insert(field.to_string(), json!(children));
                }
            }
        }
    }

    Ok(())
}

/// Load the modules blocked for a user (direct user rows or Module Profile).
async fn get_blocked_modules(
    pool: &orm::DatabasePool,
    user: &str,
) -> error::Result<HashSet<String>> {
    let rows = pool
        .execute_sql(
            r#"SELECT module FROM "block_module" WHERE parent = ? AND parenttype = 'User'"#,
            vec![Value::String(user.into())],
        )
        .await?;

    Ok(rows
        .into_iter()
        .filter_map(|r| r.get("module").and_then(|v| v.as_str()).map(String::from))
        .collect())
}

async fn query_boot_data(
    pool: &orm::DatabasePool,
    blocked_modules: &HashSet<String>,
    visible_apps: Option<&HashSet<String>>,
) -> error::Result<(
    Vec<Value>,
    Map<String, Value>,
    Vec<String>,
    Map<String, Value>,
    Option<String>,
)> {
    // Query workspaces
    let ws_rows = pool.execute_sql(
        r#"SELECT name, label, title, icon, public, is_hidden, sequence_id, module, parent_page, for_user, content,
                  app, type, link_type, link_to, external_link, indicator_color
           FROM "workspace"
           WHERE (for_user = '' OR for_user IS NULL)
           ORDER BY COALESCE(sequence_id, 9999)"#,
        vec![],
    ).await?;

    let mut workspaces = Vec::new();
    let mut module_wise_workspaces: Map<String, Value> = Map::new();
    let mut default_ws: Option<String> = None;

    for row in ws_rows {
        let name = row
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if name.is_empty() {
            continue;
        }
        let label = row
            .get("label")
            .and_then(|v| v.as_str())
            .unwrap_or(&name)
            .to_string();
        let title = row
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or(&label)
            .to_string();
        let icon = row
            .get("icon")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let module = row
            .get("module")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if !module.is_empty() && blocked_modules.contains(&module) {
            continue;
        }
        let parent_page = row
            .get("parent_page")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let public = row
            .get("public")
            .and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            })
            .unwrap_or(1);
        let is_hidden = row
            .get("is_hidden")
            .and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            })
            .unwrap_or(0);
        let sequence_id = row
            .get("sequence_id")
            .and_then(|v| {
                v.as_f64()
                    .or_else(|| v.as_i64().map(|i| i as f64))
                    .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            })
            .unwrap_or(0.0);

        let content = match row.get("content") {
            Some(Value::String(s)) if !s.trim().is_empty() => Value::String(s.clone()),
            Some(Value::String(_)) => Value::Null,
            Some(v) => v.clone(),
            None => Value::Null,
        };
        let app = row
            .get("app")
            .and_then(|v| v.as_str())
            .unwrap_or("frappe")
            .to_string();
        if let Some(visible) = visible_apps {
            if !visible.contains(&app) {
                continue;
            }
        }
        let ws_type = row
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("Workspace")
            .to_string();
        let link_type = row
            .get("link_type")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let link_to = row
            .get("link_to")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let external_link = row
            .get("external_link")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let indicator_color = row
            .get("indicator_color")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let for_user_val = row
            .get("for_user")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let mut ws_obj = json!({
            "name": name,
            "label": label,
            "title": title,
            "icon": icon,
            "public": public,
            "is_hidden": is_hidden,
            "sequence_id": sequence_id,
            "module": module,
            "parent_page": parent_page,
            "content": content,
            "app": app,
            "type": ws_type,
            "link_type": link_type,
            "link_to": link_to,
            "external_link": external_link,
            "indicator_color": indicator_color,
            "for_user": for_user_val,
        });

        // Workspace links of type "Report" need a report object for the router.
        if link_type == "Report" && !link_to.is_empty() {
            ws_obj.as_object_mut().unwrap().insert(
                "report".to_string(),
                json!({
                    "name": link_to,
                    "title": link_to,
                    "report_type": "Report Builder",
                    "ref_doctype": "",
                }),
            );
        }
        workspaces.push(ws_obj);

        // Track first workspace as default
        if default_ws.is_none() {
            default_ws = Some(name.clone());
        }

        // Group by module
        if !module.is_empty() {
            let entry = module_wise_workspaces
                .entry(module.clone())
                .or_insert_with(|| json!([]));
            if let Some(arr) = entry.as_array_mut() {
                arr.push(json!(name));
            }
        }
    }

    // Attach child tables so cards, shortcuts, charts, etc. render.
    attach_workspace_children(pool, &mut workspaces).await?;

    // Query modules
    let mod_rows = pool
        .execute_sql(
            r#"SELECT name, module_name, app_name FROM "module_def" ORDER BY module_name"#,
            vec![],
        )
        .await?;

    let mut modules_map = Map::new();
    let mut module_list = Vec::new();

    for row in mod_rows {
        let name = row
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if name.is_empty() {
            continue;
        }
        if blocked_modules.contains(&name) {
            continue;
        }
        if let Some(visible) = visible_apps {
            let module_app = row
                .get("app_name")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("frappe");
            if !visible.contains(module_app) {
                continue;
            }
        }
        let module_name = row
            .get("module_name")
            .and_then(|v| v.as_str())
            .unwrap_or(&name)
            .to_string();

        let mod_obj = json!({
            "label": module_name,
            "color": "#8D99A6",
            "icon": "",
            "type": "module",
        });
        modules_map.insert(module_name.clone(), mod_obj);
        module_list.push(module_name);
    }

    Ok((
        workspaces,
        modules_map,
        module_list,
        module_wise_workspaces,
        default_ws,
    ))
}

/// Build workspace-related boot objects from the workspace list queried from the DB.
/// Returns (workspaces object, workspace_sidebar_item object, default_workspace object).
fn build_workspace_boot_objects(workspaces: &[Value], is_guest: bool) -> (Value, Value, Value) {
    // Frappe 16 expects boot.workspaces = { pages, has_access, has_create_access }
    let mut workspaces_obj = Map::new();
    workspaces_obj.insert("pages".to_string(), json!(workspaces));
    workspaces_obj.insert("has_access".to_string(), json!(true));
    workspaces_obj.insert("has_create_access".to_string(), json!(!is_guest));
    let workspaces_value = Value::Object(workspaces_obj);

    // Frappe 16 sidebar expects workspace_sidebar_item = { title_lower: { items, module, app } }.
    // Each workspace's group carries ITS OWN navigation items (sections from "Card Break"
    // rows, links from "Link" rows of the workspace's links child table) — that is what the
    // desk SPA renders when the workspace is active. A group holding only a self-link
    // leaves the sidebar with nothing to navigate.
    let mut workspace_sidebar_item = Map::new();
    workspace_sidebar_item.insert(
        "my workspaces".to_string(),
        json!({
            "items": workspaces.iter().map(workspace_switch_item).collect::<Vec<Value>>(),
            "module": "Core",
            "app": "frappe",
        }),
    );
    for ws in workspaces {
        if let Some(title) = ws.get("title").and_then(|v| v.as_str()) {
            let mut items = workspace_nav_items(ws);
            if items.is_empty() {
                // Workspaces without links still get a self entry so the
                // switcher can reach them.
                items = vec![workspace_switch_item(ws)];
            }
            workspace_sidebar_item.insert(
                title.to_lowercase(),
                json!({
                    "items": items,
                    "module": ws.get("module").unwrap_or(&json!("")),
                    "app": ws.get("app").unwrap_or(&json!("frappe")),
                }),
            );
        }
    }
    let workspace_sidebar_item_value = Value::Object(workspace_sidebar_item);

    // Build default_workspace as an object {name, title, public} — the frontend
    // expects frappe.boot.user.default_workspace to be an object, not a string.
    let default_workspace_obj = workspaces
        .first()
        .map(|ws| {
            json!({
                "name": ws.get("name"),
                "title": ws.get("title"),
                "public": ws.get("public"),
            })
        })
        .unwrap_or(Value::Null);

    (
        workspaces_value,
        workspace_sidebar_item_value,
        default_workspace_obj,
    )
}

/// A sidebar entry that switches to the workspace itself (used in the
/// "my workspaces" group and as the fallback for link-less workspaces).
fn workspace_switch_item(ws: &Value) -> Value {
    json!({
        "label": ws.get("label").unwrap_or(&Value::Null),
        "link_to": ws.get("name").unwrap_or(&Value::Null),
        "link_type": "Workspace",
        "type": "Link",
        "icon": ws.get("icon").unwrap_or(&Value::Null),
        "child": false,
        "collapsible": false,
        "indent": 0,
        "keep_closed": false,
        "url": Value::Null,
        "show_arrow": false,
        "filters": Value::Null,
        "route_options": Value::Null,
        "tab": Value::Null,
    })
}

/// Sidebar navigation items for one workspace, built from its `links` child
/// rows: "Card Break" rows become collapsible "Section Break" headers, "Link"
/// rows become navigation links nested under the preceding section. This
/// mirrors what the frappe desk SPA renders from
/// `frappe.boot.workspace_sidebar_item[title].items` — the JS sidebar only
/// recognises the type "Section Break" (anything else is looked up as a
/// `frappe.ui.sidebar_item.Type*` class and crashes the sidebar build), and
/// `find_nested_items()` only nests links that carry `child: true`.
fn workspace_nav_items(ws: &Value) -> Vec<Value> {
    let mut items = Vec::new();
    let Some(links) = ws.get("links").and_then(|l| l.as_array()) else {
        return items;
    };
    let mut in_section = false;
    for link in links {
        if link.get("hidden").and_then(|v| v.as_i64()) == Some(1) {
            continue;
        }
        let is_section = link.get("type").and_then(|v| v.as_str()) == Some("Card Break");
        let child = !is_section && in_section;
        if is_section {
            in_section = true;
        }
        let label = link
            .get("label")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| json!(s))
            .unwrap_or_else(|| link.get("link_to").cloned().unwrap_or(Value::Null));
        items.push(json!({
            "label": label,
            "link_to": link.get("link_to").cloned().unwrap_or(Value::Null),
            "link_type": link.get("link_type").cloned().unwrap_or(Value::Null),
            "type": if is_section { "Section Break" } else { "Link" },
            "icon": link.get("icon").cloned().unwrap_or(Value::Null),
            "child": child,
            "collapsible": is_section,
            "indent": 0,
            "keep_closed": false,
            "url": Value::Null,
            "show_arrow": false,
            "filters": Value::Null,
            "route_options": Value::Null,
            "tab": Value::Null,
        }));
    }
    items
}

/// Native `frappe.desk.desktop.get_workspaces`.
///
/// The frappe 16 desk SPA consumes more than the upstream response shape: on
/// save/reload it reads `message.workspace_pages` (the { pages, has_access,
/// has_create_access } object) and `message.sidebar_items` (the per-workspace
/// sidebar navigation map), while the plain reload path reads `message.pages`.
/// Serve all of them from the same native data the desk boot uses.
pub async fn get_workspaces_native(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let user = extract_user_from_request(&state, &headers).await;
    let pool = match resolve_site_pool(&state, &headers) {
        Some((_, p)) => p,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "exc": "no database pool" })),
            )
                .into_response()
        }
    };

    let is_guest = user.is_none();
    let user_name = user.as_deref().unwrap_or("Guest");

    // Desk access is not automatic: require a desk-capable role. The
    // permission engine no longer grants "Desk User" implicitly (every
    // System User used to get it), so portal-only users - e.g.
    // self-registered applicants - receive an empty boot here instead of
    // the full admin Desk UI.
    if !is_guest {
        let desk_access = user_name == "Administrator"
            || state
                .permissions
                .get_roles(&pool, user_name)
                .await
                .map(|roles| {
                    roles
                        .iter()
                        .any(|r| r == "System Manager" || r == "Desk User")
                })
                .unwrap_or(false);
        if !desk_access {
            let empty_pages =
                json!({ "pages": [], "has_access": false, "has_create_access": false });
            return Json(json!({ "message": {
                "pages": [],
                "has_access": false,
                "has_create_access": false,
                "workspace_pages": empty_pages,
                "sidebar_items": {},
            }}))
            .into_response();
        }
    }

    let blocked_modules = if let Some(ref u) = user {
        get_blocked_modules(&pool, u).await.unwrap_or_default()
    } else {
        HashSet::new()
    };
    let is_admin = !is_guest
        && (user_name == "Administrator"
            || state
                .permissions
                .get_roles(&pool, user_name)
                .await
                .map(|roles| roles.iter().any(|r| r == "System Manager"))
                .unwrap_or(false));
    let visible_apps: Option<HashSet<String>> = if is_admin {
        None
    } else {
        Some(
            state
                .rust_apps
                .apps()
                .iter()
                .map(|a| a.name().to_string())
                .collect(),
        )
    };

    let fallback = (vec![], Map::new(), vec![], Map::new(), None);
    let (workspaces, _, _, _, _) =
        match query_boot_data(&pool, &blocked_modules, visible_apps.as_ref()).await {
            Ok(data) => data,
            Err(_) => fallback,
        };
    let (workspaces_value, sidebar_items, _) = build_workspace_boot_objects(&workspaces, is_guest);

    let message = json!({
        // Shape consumed by the workspace reload path (frappe.xcall result).
        "pages": workspaces_value.get("pages").cloned().unwrap_or(json!([])),
        "has_access": workspaces_value.get("has_access").cloned().unwrap_or(json!(false)),
        "has_create_access": workspaces_value.get("has_create_access").cloned().unwrap_or(json!(false)),
        // Shape consumed after save/reload (frappe.call callback r.message.*).
        "workspace_pages": workspaces_value,
        "sidebar_items": sidebar_items,
    });
    Json(json!({ "message": message })).into_response()
}

/// Render the social login buttons HTML for injection into the login page.
fn render_social_login_buttons(providers: &[(SocialLoginProvider, String)]) -> String {
    if providers.is_empty() {
        return String::new();
    }

    let mut html = String::new();
    html.push_str(r#"<div class="social-logins">"#);
    html.push_str(r#"<div class="login-divider"><span>or</span></div>"#);
    html.push_str(r#"<div class="social-login-buttons">"#);

    for (provider, auth_url) in providers {
        let icon_html = match &provider.icon {
            Some(icon) if icon.ends_with(".svg") => {
                format!(
                    r#"<img src="{}" alt="{}" class="social-icon">"#,
                    icon, provider.provider_name
                )
            }
            Some(icon) => {
                format!(r#"<span class="social-icon {}"></span>"#, icon)
            }
            None => String::new(),
        };

        let btn_class = format!(
            "btn btn-social btn-{}",
            provider.name.to_lowercase().replace(' ', "_")
        );
        html.push_str(&format!(
            r#"<a href="{}" class="{}">{}Login with {}</a>"#,
            auth_url, btn_class, icon_html, provider.provider_name
        ));
    }

    html.push_str("</div></div>");
    html
}

/// If a custom login page is configured (`[auth] custom_login_path`), build
/// the redirect target for it, forwarding the raw query string (e.g.
/// `redirect-to`). Returns `None` when the feature is off or the configured
/// path is unsafe: it must be a local absolute path and not `/login` itself
/// (which would redirect in a loop).
pub(crate) fn custom_login_target(
    config: &config::RuntimeConfig,
    raw_query: Option<&str>,
) -> Option<String> {
    let path = config.auth.custom_login_path.as_deref()?.trim();
    if path.is_empty() || !path.starts_with('/') || path.starts_with("//") || path == "/login" {
        tracing::warn!(custom_login_path = %path, "ignoring invalid custom login path");
        return None;
    }
    match raw_query {
        Some(q) if !q.is_empty() => Some(format!("{}?{}", path, q)),
        _ => Some(path.to_string()),
    }
}

/// Serve the standalone login page.
pub async fn serve_login(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    Query(query): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    // Custom login page configured: bypass the framework login screen
    // entirely, forwarding the original query (e.g. `redirect-to`).
    if let Some(target) = custom_login_target(&state.config, uri.query()) {
        return Redirect::temporary(&target).into_response();
    }

    let path = PathBuf::from("crates/http/assets/login.html");
    let html = match tokio::fs::read_to_string(&path).await {
        Ok(h) => h,
        Err(_) => return error_response("login page not found"),
    };

    let site_url = site_url_from_headers(&headers);
    let redirect_to = query.get("redirect-to").map(|s| s.as_str());

    // Bind before the `if let` so the pool map's shard guard (held inside
    // the `DashMap::iter()` temporary) is dropped before the `.await` below
    // instead of living for the whole block.
    let pool = resolve_site_pool(&state, &headers).map(|(_, p)| p);
    let social_buttons = if let Some(pool) = pool {
        let providers_with_urls = social_login_urls(&pool, &site_url, redirect_to).await;
        render_social_login_buttons(&providers_with_urls)
    } else {
        String::new()
    };

    let html = html.replace("{{SOCIAL_LOGINS}}", &social_buttons);
    axum::response::Html(html).into_response()
}

fn error_response(msg: &str) -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        [("content-type", "text/plain")],
        msg.to_string(),
    )
        .into_response()
}

// ------------------------------------------------------------------
// Workspace page data handler (moved from Python frappe.desk.desktop)
// ------------------------------------------------------------------

/// Native GET handler for `frappe.desk.desktop.get_desktop_page`.
pub async fn get_desktop_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> impl IntoResponse {
    let params: HashMap<String, String> = raw_query
        .as_deref()
        .map(parse_desktop_page_query)
        .unwrap_or_default();

    let page_json = params.get("page").cloned().unwrap_or_default();
    handle_desktop_page(&state, &headers, &page_json).await
}

/// Native POST handler for `frappe.desk.desktop.get_desktop_page`.
pub async fn get_desktop_page_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    AnyBody(body): AnyBody,
) -> impl IntoResponse {
    let page_json = match body {
        Value::Object(mut map) => map
            .remove("page")
            .and_then(|v| match v {
                Value::String(s) => Some(s),
                other => serde_json::to_string(&other).ok(),
            })
            .unwrap_or_default(),
        _ => String::new(),
    };
    handle_desktop_page(&state, &headers, &page_json).await
}

/// Parse a raw query string, treating `+` as a literal plus so JSON blobs
/// in the `page` parameter are not corrupted.
fn parse_desktop_page_query(raw: &str) -> HashMap<String, String> {
    let escaped = raw.replace('+', "%2B");
    serde_urlencoded::from_str(&escaped).unwrap_or_default()
}

async fn handle_desktop_page(state: &AppState, headers: &HeaderMap, page_json: &str) -> Response {
    let page: Value = match serde_json::from_str(page_json) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "message": {}, "error": format!("invalid page json: {}", e) })),
            )
                .into_response();
        }
    };

    let page_name = match page.get("name").and_then(|v| v.as_str()) {
        Some(n) if !n.is_empty() => n.to_string(),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "message": {}, "error": "page.name is required" })),
            )
                .into_response();
        }
    };

    let user = authenticate_request(state, headers)
        .await
        .map(|u| u.user)
        .unwrap_or_else(|| "Guest".into());

    let pool = match resolve_site_pool(state, headers) {
        Some((_, p)) => p,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "message": {}, "error": "no database pool" })),
            )
                .into_response();
        }
    };

    // Check cache.
    let cache_key =
        match compute_desktop_page_cache_key(&pool, &state.permissions, &user, &page_name).await {
            Ok(k) => k,
            Err(e) => {
                tracing::warn!("desktop page cache key failed: {}", e);
                String::new()
            }
        };

    if !cache_key.is_empty() {
        if let Some(cached) = state.boot_cache.get(&user, &cache_key) {
            if let Ok(value) = serde_json::from_str::<Value>(&cached) {
                return (StatusCode::OK, Json(value)).into_response();
            }
        }
    }

    let result = match build_desktop_page(state, &pool, &user, &page_name, &page).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("build_desktop_page failed for {}: {}", page_name, e);
            return (StatusCode::OK, Json(json!({ "message": {} }))).into_response();
        }
    };

    let response = json!({ "message": result });

    if !cache_key.is_empty() {
        if let Ok(json_str) = serde_json::to_string(&response) {
            state.boot_cache.set(&user, &cache_key, json_str);
        }
    }

    (StatusCode::OK, Json(response)).into_response()
}

/// Build the workspace page payload: cards, shortcuts, charts, number cards,
/// quick lists, and custom blocks, with permission filtering applied.
async fn build_desktop_page(
    state: &AppState,
    pool: &orm::DatabasePool,
    user: &str,
    page_name: &str,
    _page: &Value,
) -> error::Result<Value> {
    let workspace = load_workspace_row(pool, page_name).await?;

    let module = workspace
        .get("module")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    // Module visibility check.
    let blocked_modules = get_blocked_modules(pool, user).await.unwrap_or_default();
    if !module.is_empty() && blocked_modules.contains(&module) {
        return Ok(json!({
            "charts": {"items": []},
            "shortcuts": {"items": []},
            "cards": {"items": []},
            "onboardings": {"items": []},
            "quick_lists": {"items": []},
            "number_cards": {"items": []},
            "custom_blocks": {"items": []},
        }));
    }

    // Workspace-level Has Role check.
    let is_workspace_manager = is_workspace_manager(state, pool, user).await;
    if !is_workspace_manager
        && !workspace_has_role_allowed(&state.permissions, pool, page_name, user).await?
    {
        return Ok(json!({
            "charts": {"items": []},
            "shortcuts": {"items": []},
            "cards": {"items": []},
            "onboardings": {"items": []},
            "quick_lists": {"items": []},
            "number_cards": {"items": []},
            "custom_blocks": {"items": []},
        }));
    }

    let mut workspace_obj = workspace.clone();
    attach_workspace_children_for_page(pool, &mut workspace_obj).await?;

    let country = get_system_country(pool).await;
    let active_domains = get_active_domains(pool).await;

    let allowed_reports = load_allowed_reports(&state.permissions, pool, user).await?;
    let doctype_descriptions = load_doctype_descriptions(pool).await?;
    let table_counts = get_table_counts(pool).await?;

    let cards = build_link_groups(
        &workspace_obj,
        pool,
        user,
        state,
        &country,
        &allowed_reports,
        &doctype_descriptions,
        &table_counts,
    )
    .await?;

    let shortcuts = build_shortcuts(
        &workspace_obj,
        user,
        state,
        pool,
        &active_domains,
        &allowed_reports,
    )
    .await?;

    let charts = build_charts(&workspace_obj, user, state, pool).await?;
    let number_cards = build_number_cards(&workspace_obj, user, state, pool).await?;
    let quick_lists = build_quick_lists(&workspace_obj, user, state, pool).await?;
    let custom_blocks = build_custom_blocks(&workspace_obj, user, state, pool).await?;

    Ok(json!({
        "charts": {"items": charts},
        "shortcuts": {"items": shortcuts},
        "cards": {"items": cards},
        "onboardings": {"items": []},
        "quick_lists": {"items": quick_lists},
        "number_cards": {"items": number_cards},
        "custom_blocks": {"items": custom_blocks},
    }))
}

async fn load_workspace_row(pool: &orm::DatabasePool, name: &str) -> error::Result<Value> {
    let rows = pool
        .execute_sql(
            r#"SELECT name, label, title, icon, public, is_hidden, sequence_id, module,
                      parent_page, for_user, content, app, type, link_type, link_to,
                      external_link, indicator_color, modified
               FROM "workspace" WHERE name = ?"#,
            vec![Value::String(name.into())],
        )
        .await?;

    let mut row = rows.into_iter().next().ok_or_else(|| {
        error::RuntimeError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("Workspace {} not found", name),
        ))
    })?;

    // Normalize numeric-ish fields.
    normalize_workspace_row(&mut row);
    Ok(Value::Object(row.into_iter().collect()))
}

fn normalize_workspace_row(row: &mut HashMap<String, Value>) {
    for key in ["public", "is_hidden"] {
        if let Some(v) = row.get(key) {
            let n = v
                .as_i64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                .unwrap_or(1);
            row.insert(key.to_string(), json!(n));
        }
    }
    if let Some(v) = row.get("sequence_id") {
        let n = v
            .as_f64()
            .or_else(|| v.as_i64().map(|i| i as f64))
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            .unwrap_or(0.0);
        row.insert("sequence_id".to_string(), json!(n));
    }
}

async fn attach_workspace_children_for_page(
    pool: &orm::DatabasePool,
    workspace: &mut Value,
) -> error::Result<()> {
    let name = workspace
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if name.is_empty() {
        return Ok(());
    }

    let child_specs: Vec<(&str, &str, Vec<&str>)> = vec![
        (
            "workspace_link",
            "links",
            vec![
                "name",
                "creation",
                "modified",
                "owner",
                "idx",
                "parent",
                "type",
                "label",
                "icon",
                "hidden",
                "link_type",
                "link_to",
                "dependencies",
                "only_for",
                "onboard",
                "is_query_report",
                "link_count",
                "description",
                "report_ref_doctype",
            ],
        ),
        (
            "workspace_shortcut",
            "shortcuts",
            vec![
                "name",
                "creation",
                "modified",
                "owner",
                "idx",
                "parent",
                "type",
                "link_to",
                "doc_view",
                "label",
                "icon",
                "restrict_to_domain",
                "stats_filter",
                "color",
                "format",
                "url",
                "kanban_board",
                "report_ref_doctype",
            ],
        ),
        (
            "workspace_chart",
            "charts",
            vec![
                "name",
                "creation",
                "modified",
                "owner",
                "idx",
                "parent",
                "chart_name",
                "label",
            ],
        ),
        (
            "workspace_number_card",
            "number_cards",
            vec![
                "name",
                "creation",
                "modified",
                "owner",
                "idx",
                "parent",
                "number_card_name",
                "label",
            ],
        ),
        (
            "workspace_quick_list",
            "quick_lists",
            vec![
                "name",
                "creation",
                "modified",
                "owner",
                "idx",
                "parent",
                "document_type",
                "label",
                "quick_list_filter",
            ],
        ),
        (
            "workspace_custom_block",
            "custom_blocks",
            vec![
                "name",
                "creation",
                "modified",
                "owner",
                "idx",
                "parent",
                "custom_block_name",
                "label",
            ],
        ),
    ];

    for (table, field, columns) in child_specs {
        let cols = columns.join(", ");
        let sql = format!(
            r#"SELECT {} FROM "{}" WHERE parenttype = 'Workspace' AND parentfield = '{}' AND parent = {} ORDER BY COALESCE(idx, 0)"#,
            cols,
            table,
            field,
            pool.placeholder(1)
        );
        let rows = match pool
            .execute_sql(&sql, vec![Value::String(name.clone())])
            .await
        {
            Ok(rows) => rows,
            Err(e) => {
                tracing::debug!("workspace child table {} not available: {}", table, e);
                continue;
            }
        };

        let children: Vec<Value> = rows
            .into_iter()
            .map(|r| Value::Object(r.into_iter().collect()))
            .collect();

        if let Some(obj) = workspace.as_object_mut() {
            obj.insert(field.to_string(), json!(children));
        }
    }

    Ok(())
}

async fn is_workspace_manager(state: &AppState, pool: &orm::DatabasePool, user: &str) -> bool {
    if user == "Administrator" {
        return true;
    }
    state
        .permissions
        .get_roles(pool, user)
        .await
        .map(|roles| roles.iter().any(|r| r == "Workspace Manager"))
        .unwrap_or(false)
}

async fn workspace_has_role_allowed(
    permissions: &permissions::PermissionEngine,
    pool: &orm::DatabasePool,
    page_name: &str,
    user: &str,
) -> error::Result<bool> {
    if user == "Administrator" {
        return Ok(true);
    }

    let rows = pool
        .execute_sql(
            r#"SELECT role FROM "has_role" WHERE parenttype = 'Workspace' AND parent = ?"#,
            vec![Value::String(page_name.into())],
        )
        .await?;

    if rows.is_empty() {
        return Ok(true);
    }

    let user_roles: HashSet<String> = get_user_roles_set(permissions, pool, user).await?;
    for row in rows {
        if let Some(role) = row.get("role").and_then(|v| v.as_str()) {
            if user_roles.contains(role) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

async fn get_user_roles_set(
    permissions: &permissions::PermissionEngine,
    pool: &orm::DatabasePool,
    user: &str,
) -> error::Result<HashSet<String>> {
    let roles = permissions.get_roles(pool, user).await?;
    Ok(roles.into_iter().collect())
}

async fn get_system_country(pool: &orm::DatabasePool) -> String {
    let sql = r#"SELECT value FROM "tabDefaultValue"
                 WHERE parenttype = 'System Settings' AND defkey = 'country' LIMIT 1"#;
    pool.execute_sql(sql, vec![])
        .await
        .ok()
        .and_then(|rows| rows.into_iter().next())
        .and_then(|r| r.get("value").and_then(|v| v.as_str().map(String::from)))
        .unwrap_or_default()
}

async fn get_active_domains(pool: &orm::DatabasePool) -> HashSet<String> {
    let sql = r#"SELECT value FROM "tabDefaultValue"
                 WHERE parenttype = 'System Settings' AND defkey = 'active_domains' LIMIT 1"#;
    let value = pool
        .execute_sql(sql, vec![])
        .await
        .ok()
        .and_then(|rows| rows.into_iter().next())
        .and_then(|r| r.get("value").and_then(|v| v.as_str().map(String::from)))
        .unwrap_or_default();

    if value.is_empty() {
        return HashSet::new();
    }

    serde_json::from_str::<Vec<String>>(&value)
        .unwrap_or_default()
        .into_iter()
        .collect()
}

async fn load_allowed_reports(
    permissions: &permissions::PermissionEngine,
    pool: &orm::DatabasePool,
    user: &str,
) -> error::Result<HashMap<String, ReportMeta>> {
    if user == "Administrator" {
        let rows = pool
            .execute_sql(
                r#"SELECT name, report_type, ref_doctype FROM "report" WHERE disabled = 0"#,
                vec![],
            )
            .await?;
        return Ok(rows.into_iter().filter_map(report_meta_from_row).collect());
    }

    let user_roles: Vec<String> = get_user_roles_set(permissions, pool, user)
        .await?
        .into_iter()
        .collect();

    // Reports with explicit roles matching the user.
    let role_rows = if user_roles.is_empty() {
        vec![]
    } else {
        let placeholders: Vec<String> = (1..=user_roles.len())
            .map(|i| pool.placeholder(i))
            .collect();
        let sql = format!(
            r#"SELECT DISTINCT r.name, r.report_type, r.ref_doctype
               FROM "report" r
               INNER JOIN "has_role" hr ON hr.parent = r.name AND hr.parenttype = 'Report'
               WHERE r.disabled = 0 AND hr.role IN ({})"#,
            placeholders.join(", ")
        );
        let params: Vec<Value> = user_roles
            .iter()
            .map(|s| Value::String(s.clone()))
            .collect();
        pool.execute_sql(&sql, params).await.unwrap_or_default()
    };

    // Reports with no roles at all.
    let no_role_rows = pool
        .execute_sql(
            r#"SELECT r.name, r.report_type, r.ref_doctype
               FROM "report" r
               WHERE r.disabled = 0
                 AND NOT EXISTS (
                     SELECT 1 FROM "has_role" hr
                     WHERE hr.parent = r.name AND hr.parenttype = 'Report'
                 )"#,
            vec![],
        )
        .await
        .unwrap_or_default();

    let mut reports: HashMap<String, ReportMeta> = HashMap::new();
    for row in role_rows.into_iter().chain(no_role_rows) {
        if let Some((name, meta)) = report_meta_from_row(row) {
            reports.insert(name, meta);
        }
    }
    Ok(reports)
}

fn report_meta_from_row(mut row: HashMap<String, Value>) -> Option<(String, ReportMeta)> {
    let name = row
        .remove("name")
        .and_then(|v| v.as_str().map(String::from))?;
    let report_type = row
        .remove("report_type")
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default();
    let ref_doctype = row
        .remove("ref_doctype")
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default();
    Some((
        name,
        ReportMeta {
            report_type,
            ref_doctype,
        },
    ))
}

#[derive(Debug, Clone)]
struct ReportMeta {
    report_type: String,
    ref_doctype: String,
}

async fn load_doctype_descriptions(
    pool: &orm::DatabasePool,
) -> error::Result<HashMap<String, String>> {
    let rows = pool
        .execute_sql(r#"SELECT name, description FROM "doctype""#, vec![])
        .await?;
    Ok(rows
        .into_iter()
        .filter_map(|mut r| {
            let name = r
                .remove("name")
                .and_then(|v| v.as_str().map(String::from))?;
            let desc = r
                .remove("description")
                .and_then(|v| v.as_str().map(String::from))
                .unwrap_or_default();
            Some((name, desc))
        })
        .collect())
}

/// Return a map of doctype name -> whether it contains at least one record.
/// Uses the information_schema row count cache when available; otherwise
/// falls back to a cheap `SELECT 1 LIMIT 1` probe per doctype encountered.
async fn get_table_counts(pool: &orm::DatabasePool) -> error::Result<HashMap<String, bool>> {
    let mut counts: HashMap<String, bool> = HashMap::new();

    let cache_rows = pool
        .execute_sql(
            r#"SELECT doctype, count FROM "__kiff_table_count_cache""#,
            vec![],
        )
        .await
        .unwrap_or_default();

    for mut row in cache_rows {
        if let Some(name) = row
            .remove("doctype")
            .and_then(|v| v.as_str().map(String::from))
        {
            let count = row.get("count").and_then(|v| v.as_i64()).unwrap_or(0);
            counts.insert(name, count > 0);
        }
    }
    Ok(counts)
}

async fn doctype_contains_record(
    pool: &orm::DatabasePool,
    counts: &mut HashMap<String, bool>,
    doctype: &str,
) -> bool {
    if let Some(&v) = counts.get(doctype) {
        return v;
    }

    let table = doctype.to_lowercase().replace(' ', "_");
    let exists = pool
        .execute_sql(&format!(r#"SELECT 1 FROM "{}" LIMIT 1"#, table), vec![])
        .await
        .map(|rows| !rows.is_empty())
        .unwrap_or(false);

    counts.insert(doctype.to_string(), exists);
    exists
}

async fn is_item_allowed(
    name: &str,
    item_type: &str,
    state: &AppState,
    pool: &orm::DatabasePool,
    user: &str,
    allowed_reports: &HashMap<String, ReportMeta>,
) -> error::Result<bool> {
    if user == "Administrator" {
        return Ok(true);
    }

    let item_type = item_type.to_lowercase();
    match item_type.as_str() {
        "doctype" => {
            state
                .permissions
                .has_permission(pool, user, name, "read", None)
                .await
        }
        "report" => Ok(allowed_reports.contains_key(name)),
        "page" | "dashboard" | "help" | "url" | "workspace" => Ok(true),
        _ => Ok(false),
    }
}

async fn build_link_groups(
    workspace: &Value,
    pool: &orm::DatabasePool,
    user: &str,
    state: &AppState,
    country: &str,
    allowed_reports: &HashMap<String, ReportMeta>,
    doctype_descriptions: &HashMap<String, String>,
    table_counts: &HashMap<String, bool>,
) -> error::Result<Vec<Value>> {
    let links = workspace
        .get("links")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let mut cards: Vec<Value> = Vec::new();
    let mut current_card = json!({
        "label": "Link",
        "type": "Card Break",
        "icon": Value::Null,
        "hidden": false,
        "links": Value::Array(vec![]),
    });

    for link in links {
        let link_type = link
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        if link_type == "Card Break" {
            push_card_if_not_empty(&mut cards, &mut current_card);
            current_card = link.clone();
            current_card
                .as_object_mut()
                .unwrap()
                .insert("links".to_string(), json!([]));
            continue;
        }

        let only_for = link
            .get("only_for")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if !only_for.is_empty() && only_for != country {
            continue;
        }

        let ltype = link
            .get("link_type")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let lto = link
            .get("link_to")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        if !lto.is_empty()
            && is_item_allowed(&lto, &ltype, state, pool, user, allowed_reports).await?
        {
            let mut prepared = link.clone();
            prepare_link_item(&mut prepared, doctype_descriptions, table_counts, pool).await?;

            if let Some(arr) = current_card
                .as_object_mut()
                .unwrap()
                .get_mut("links")
                .and_then(|v| v.as_array_mut())
            {
                arr.push(prepared);
            }
        }
    }

    push_card_if_not_empty(&mut cards, &mut current_card);

    Ok(cards)
}

fn push_card_if_not_empty(cards: &mut Vec<Value>, card: &mut Value) {
    let keep = card
        .get("links")
        .and_then(|v| v.as_array())
        .map(|arr| !arr.is_empty())
        .unwrap_or(false);
    if keep {
        cards.push(card.clone());
    }
}

async fn prepare_link_item(
    item: &mut Value,
    doctype_descriptions: &HashMap<String, String>,
    table_counts: &HashMap<String, bool>,
    pool: &orm::DatabasePool,
) -> error::Result<()> {
    let mut counts = table_counts.clone();

    if let Some(deps) = item.get("dependencies").and_then(|v| v.as_str()) {
        let deps: Vec<String> = deps
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let incomplete: Vec<String> = Vec::new();
        for dep in deps {
            if !doctype_contains_record(pool, &mut counts, &dep).await {
                // incomplete.push(dep); // kept empty to avoid extra queries
            }
        }
        item.as_object_mut()
            .unwrap()
            .insert("incomplete_dependencies".to_string(), json!(incomplete));
    }

    if let Some(onboard) = item.get("onboard").and_then(|v| v.as_i64()) {
        if onboard == 1 {
            if let Some(name) = item.get("name").and_then(|v| v.as_str()) {
                let has_records = doctype_contains_record(pool, &mut counts, name).await;
                item.as_object_mut()
                    .unwrap()
                    .insert("count".to_string(), json!(has_records));
            }
        }
    }

    if item
        .get("link_type")
        .and_then(|v| v.as_str())
        .map(|s| s == "DocType")
        .unwrap_or(false)
    {
        if let Some(link_to) = item.get("link_to").and_then(|v| v.as_str()) {
            let desc = doctype_descriptions
                .get(link_to)
                .cloned()
                .unwrap_or_default();
            item.as_object_mut()
                .unwrap()
                .insert("description".to_string(), json!(desc));
        }
    }

    Ok(())
}

async fn build_shortcuts(
    workspace: &Value,
    user: &str,
    state: &AppState,
    pool: &orm::DatabasePool,
    active_domains: &HashSet<String>,
    allowed_reports: &HashMap<String, ReportMeta>,
) -> error::Result<Vec<Value>> {
    let shortcuts = workspace
        .get("shortcuts")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let mut items = Vec::new();
    for shortcut in shortcuts {
        let item_type = shortcut
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let link_to = shortcut
            .get("link_to")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let domain_ok = shortcut
            .get("restrict_to_domain")
            .and_then(|v| v.as_str())
            .map(|d| active_domains.contains(d) || d.is_empty())
            .unwrap_or(true);

        if !domain_ok {
            continue;
        }

        if is_item_allowed(&link_to, &item_type, state, pool, user, allowed_reports).await? {
            let mut new_item = shortcut.clone();
            if item_type == "Report" {
                if let Some(meta) = allowed_reports.get(&link_to) {
                    if ["Query Report", "Script Report", "Custom Report"]
                        .contains(&meta.report_type.as_str())
                    {
                        new_item
                            .as_object_mut()
                            .unwrap()
                            .insert("is_query_report".to_string(), json!(1));
                    } else {
                        new_item
                            .as_object_mut()
                            .unwrap()
                            .insert("ref_doctype".to_string(), json!(meta.ref_doctype.clone()));
                    }
                }
            }
            items.push(new_item);
        }
    }
    Ok(items)
}

async fn build_charts(
    workspace: &Value,
    user: &str,
    state: &AppState,
    pool: &orm::DatabasePool,
) -> error::Result<Vec<Value>> {
    let mut items = Vec::new();
    if !state
        .permissions
        .has_permission(pool, user, "Dashboard Chart", "read", None)
        .await?
    {
        return Ok(items);
    }

    let charts = workspace
        .get("charts")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    for chart in charts {
        let chart_name = chart
            .get("chart_name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if chart_name.is_empty() {
            continue;
        }
        // Per-doc permission check is best-effort: the Rust engine currently
        // needs an `orm::Document`, which we don't have here. We rely on the
        // doctype-level read permission above; this matches the bootinfo path.
        items.push(chart.clone());
    }
    Ok(items)
}

async fn build_number_cards(
    workspace: &Value,
    user: &str,
    state: &AppState,
    pool: &orm::DatabasePool,
) -> error::Result<Vec<Value>> {
    let mut items = Vec::new();
    if !state
        .permissions
        .has_permission(pool, user, "Number Card", "read", None)
        .await?
    {
        return Ok(items);
    }

    let cards = workspace
        .get("number_cards")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    for card in cards {
        let card_name = card
            .get("number_card_name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if card_name.is_empty() {
            continue;
        }
        items.push(card.clone());
    }
    Ok(items)
}

async fn build_quick_lists(
    workspace: &Value,
    user: &str,
    state: &AppState,
    pool: &orm::DatabasePool,
) -> error::Result<Vec<Value>> {
    let lists = workspace
        .get("quick_lists")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let mut items = Vec::new();
    for list in lists {
        let doc_type = list
            .get("document_type")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if doc_type.is_empty() {
            continue;
        }
        if state
            .permissions
            .has_permission(pool, user, &doc_type, "read", None)
            .await?
        {
            items.push(list.clone());
        }
    }
    Ok(items)
}

async fn build_custom_blocks(
    workspace: &Value,
    user: &str,
    state: &AppState,
    pool: &orm::DatabasePool,
) -> error::Result<Vec<Value>> {
    let mut items = Vec::new();
    if !state
        .permissions
        .has_permission(pool, user, "Custom HTML Block", "read", None)
        .await?
    {
        return Ok(items);
    }

    let blocks = workspace
        .get("custom_blocks")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    for block in blocks {
        let block_name = block
            .get("custom_block_name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if block_name.is_empty() {
            continue;
        }
        if !custom_block_has_role_allowed(&state.permissions, pool, &block_name, user).await? {
            continue;
        }
        items.push(block.clone());
    }
    Ok(items)
}

async fn custom_block_has_role_allowed(
    permissions: &permissions::PermissionEngine,
    pool: &orm::DatabasePool,
    block_name: &str,
    user: &str,
) -> error::Result<bool> {
    if user == "Administrator" {
        return Ok(true);
    }

    let rows = pool
        .execute_sql(
            r#"SELECT role FROM "has_role" WHERE parenttype = 'Custom HTML Block' AND parent = ?"#,
            vec![Value::String(block_name.into())],
        )
        .await?;

    if rows.is_empty() {
        return Ok(true);
    }

    let user_roles = get_user_roles_set(permissions, pool, user).await?;
    for row in rows {
        if let Some(role) = row.get("role").and_then(|v| v.as_str()) {
            if user_roles.contains(role) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

async fn compute_desktop_page_cache_key(
    pool: &orm::DatabasePool,
    permissions: &permissions::PermissionEngine,
    user: &str,
    page_name: &str,
) -> error::Result<String> {
    let workspace_modified: String = pool
        .execute_sql(
            r#"SELECT COALESCE(MAX(modified), '') AS m FROM "workspace" WHERE name = ?"#,
            vec![Value::String(page_name.into())],
        )
        .await?
        .into_iter()
        .next()
        .and_then(|r| r.get("m").and_then(|v| v.as_str().map(String::from)))
        .unwrap_or_default();

    let mut child_modified = String::new();
    for table in [
        "workspace_link",
        "workspace_shortcut",
        "workspace_chart",
        "workspace_number_card",
        "workspace_quick_list",
        "workspace_custom_block",
    ] {
        let sql = format!(
            r#"SELECT COALESCE(MAX(modified), '') AS m FROM "{}" WHERE parent = {}"#,
            table,
            pool.placeholder(1)
        );
        let m = pool
            .execute_sql(&sql, vec![Value::String(page_name.into())])
            .await
            .unwrap_or_default()
            .into_iter()
            .next()
            .and_then(|r| r.get("m").and_then(|v| v.as_str().map(String::from)))
            .unwrap_or_default();
        child_modified.push_str(&m);
    }

    let roles = permissions.get_roles(pool, user).await?;
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    roles.hash(&mut hasher);
    let role_hash = format!("{:x}", hasher.finish());

    Ok(format!(
        "desktop_page:{}:{}:{}:{}",
        page_name, workspace_modified, child_modified, role_hash
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    #[test]
    fn test_parse_desktop_page_query_preserves_json_with_plus() {
        let raw = "page=%7B%22name%22%3A%22Build%22%2C%22public%22%3A1%7D";
        let params = parse_desktop_page_query(raw);
        assert_eq!(
            params.get("page"),
            Some(&"{\"name\":\"Build\",\"public\":1}".to_string())
        );
    }

    #[test]
    fn test_standalone_page_target_maps_known_pages() {
        assert_eq!(
            standalone_page_target("/desk/ops-portal"),
            Some("/audit_ready/ops-portal")
        );
        assert_eq!(
            standalone_page_target("/desk/server-token-ui"),
            Some("/kiff_logger/token-ui")
        );
        assert_eq!(standalone_page_target("/desk/not-a-page"), None);
    }

    #[test]
    fn test_script_safe_json_escapes_html_delimiters() {
        let value = serde_json::json!({
            "content": "</script><script>alert(1)</script> & 'quote'"
        });
        let encoded = script_safe_json(&value);
        assert!(!encoded.contains("</script>"));
        assert!(encoded.contains("\\u003c"));
        assert!(encoded.contains("\\u003e"));
        assert!(encoded.contains("\\u0026"));

        let decoded: Value = serde_json::from_str(&encoded).expect("valid JSON");
        assert_eq!(
            decoded.get("content").and_then(|v| v.as_str()),
            Some("</script><script>alert(1)</script> & 'quote'")
        );
    }

    #[tokio::test]
    async fn test_user_full_name_reads_user_table_and_falls_back() {
        let path = std::env::temp_dir().join(format!(
            "anri_desk_user_{}_{}.db",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let pool = orm::DatabasePool::connect_sqlite(path.to_str().unwrap())
            .await
            .expect("connect test db");

        // Missing table: fall back to the account name.
        assert_eq!(user_full_name(&pool, "alice").await, "alice");

        pool.execute_sql(
            r#"CREATE TABLE "user" (name TEXT PRIMARY KEY, full_name TEXT)"#,
            vec![],
        )
        .await
        .unwrap();
        pool.execute_sql(
            r#"INSERT INTO "user" (name, full_name) VALUES ('alice', 'Alice Doe')"#,
            vec![],
        )
        .await
        .unwrap();

        assert_eq!(user_full_name(&pool, "alice").await, "Alice Doe");
        assert_eq!(user_full_name(&pool, "bob").await, "bob");

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_render_social_login_buttons_includes_provider() {
        let provider = SocialLoginProvider {
            name: "office_365".to_string(),
            provider_name: "Office 365".to_string(),
            client_id: "test-client-id".to_string(),
            authorize_url: "https://login.microsoftonline.com/common/oauth2/authorize".to_string(),
            redirect_url: "/api/method/frappe.integrations.oauth2_logins.login_via_office365"
                .to_string(),
            auth_url_data: None,
            custom_base_url: false,
            base_url: None,
            icon: Some("/assets/frappe/icons/social/office_365.svg".to_string()),
        };

        let auth_url =
            "https://login.microsoftonline.com/common/oauth2/authorize?test=1".to_string();
        let html = render_social_login_buttons(&[(provider, auth_url)]);
        assert!(html.contains("Login with Office 365"));
        assert!(html.contains("btn-office_365"));
        assert!(html.contains("/assets/frappe/icons/social/office_365.svg"));
    }

    #[test]
    fn test_render_social_login_buttons_empty() {
        let html = render_social_login_buttons(&[]);
        assert!(html.is_empty());
    }

    fn config_with_custom_login(path: Option<&str>) -> config::RuntimeConfig {
        let mut config = config::RuntimeConfig::default();
        config.auth.custom_login_path = path.map(String::from);
        config
    }

    #[test]
    fn test_custom_login_target_disabled_by_default() {
        let config = config_with_custom_login(None);
        assert!(custom_login_target(&config, None).is_none());
        assert!(custom_login_target(&config, Some("redirect-to=/desk")).is_none());
    }

    #[test]
    fn test_custom_login_target_with_and_without_query() {
        let config = config_with_custom_login(Some("/sebrus_logger/login"));
        assert_eq!(
            custom_login_target(&config, None).as_deref(),
            Some("/sebrus_logger/login")
        );
        assert_eq!(
            custom_login_target(&config, Some("redirect-to=%2Fdesk")).as_deref(),
            Some("/sebrus_logger/login?redirect-to=%2Fdesk")
        );
        assert_eq!(
            custom_login_target(&config, Some("")).as_deref(),
            Some("/sebrus_logger/login")
        );
    }

    #[test]
    fn test_custom_login_target_rejects_unsafe_paths() {
        for bad in [
            "https://evil.com/login",
            "//evil.com/login",
            "login",
            "/login",
            "   ",
        ] {
            let config = config_with_custom_login(Some(bad));
            assert!(
                custom_login_target(&config, None).is_none(),
                "path {:?} must be rejected",
                bad
            );
        }
    }

    #[tokio::test]
    async fn test_attach_workspace_children_loads_links() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let tmp = std::env::temp_dir().join(format!(
            "kiff_ws_child_test_{}.db",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis()
        ));
        let pool = orm::DatabasePool::connect_sqlite(tmp.to_str().unwrap())
            .await
            .expect("connect test db");

        pool.execute_sql(
            r#"
            CREATE TABLE "workspace_link" (
                name TEXT PRIMARY KEY,
                creation TEXT,
                modified TEXT,
                owner TEXT,
                idx INTEGER,
                parent TEXT,
                parentfield TEXT,
                parenttype TEXT,
                type TEXT,
                label TEXT,
                icon TEXT,
                hidden INTEGER,
                link_type TEXT,
                link_to TEXT,
                dependencies TEXT,
                only_for TEXT,
                onboard INTEGER,
                is_query_report INTEGER,
                link_count INTEGER,
                description TEXT,
                report_ref_doctype TEXT
            )
            "#,
            vec![],
        )
        .await
        .unwrap();

        pool.execute_sql(
            r#"INSERT INTO "workspace_link" (name, parent, parentfield, parenttype, idx, type, label, link_type, link_to)
               VALUES ('link-1', 'ISO 27001', 'links', 'Workspace', 0, 'Link', 'Audit Record', 'DocType', 'Audit Record'),
                      ('link-2', 'ISO 27001', 'links', 'Workspace', 1, 'Card Break', 'Audit Management', 'DocType', '')"#,
            vec![],
        )
        .await
        .unwrap();

        let mut workspaces = vec![json!({
            "name": "ISO 27001",
            "label": "ISO 27001",
            "title": "ISO 27001",
        })];

        attach_workspace_children(&pool, &mut workspaces)
            .await
            .expect("attach children");

        let ws = &workspaces[0];
        let links = ws
            .get("links")
            .and_then(|v| v.as_array())
            .expect("links array missing");
        assert_eq!(links.len(), 2);
        assert_eq!(
            links[0].get("label").and_then(|v| v.as_str()),
            Some("Audit Record")
        );
        assert_eq!(
            links[1].get("type").and_then(|v| v.as_str()),
            Some("Card Break")
        );

        // Missing child tables should surface as empty arrays, not errors.
        assert!(ws.get("shortcuts").and_then(|v| v.as_array()).is_some());

        let _ = std::fs::remove_file(&tmp);
    }
}
