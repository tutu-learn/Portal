use crate::handlers::{admin_sessions, admin_users, api, auth, desk, files, home_page, permissions, socketio, sql_console, thruster};
use crate::websocket::ws_handler;
use crate::AppState;
use axum::{
    extract::DefaultBodyLimit,
    response::Redirect,
    routing::{get, post},
    Router,
};
use tower_http::services::ServeDir;

/// Create the base router parameterized with [`AppState`].
///
/// The caller applies state via `.with_state(state)` after all apps have
/// contributed their routes.
pub fn create_router() -> Router<AppState> {
    let router = Router::new()
        .route(
            "/api/resource/:doctype",
            get(api::get_list).post(api::insert_doc),
        )
        .route(
            "/api/resource/:doctype/:name",
            get(api::get_doc)
                .put(api::update_doc)
                .delete(api::delete_doc),
        )
        .route("/api/method/login", post(auth::login))
        .route("/api/method/logout", post(auth::logout))
        .route(
            "/api/method/frappe.sessions.get_sessions",
            post(auth::get_sessions),
        )
        .route(
            "/api/method/frappe.sessions.clear_sessions",
            post(auth::clear_sessions),
        )
        .route(
            "/api/method/set_my_home_page",
            post(home_page::set_my_home_page),
        )
        .route(
            "/api/method/set_user_home_page",
            post(home_page::set_user_home_page_admin),
        )
        .route("/logout", get(auth::logout_redirect))
        // Admin SQL console (SQL Viewer / SQL Executor / System Manager).
        .route("/admin/sql", get(sql_console::page))
        .route("/admin/sql/schema", get(sql_console::schema))
        .route("/admin/sql/objects", get(sql_console::objects))
        .route("/admin/sql/columns", get(sql_console::columns))
        .route("/admin/sql/execute", post(sql_console::execute))
        // Admin session console (Administrator / System Manager).
        .route("/admin/sessions", get(admin_sessions::page))
        .route("/admin/sessions/list", get(admin_sessions::list))
        .route("/admin/sessions/kill", post(admin_sessions::kill))
        // Admin user management (Administrator / System Manager).
        .route("/admin/users", get(admin_users::page))
        .route("/admin/users/list", get(admin_users::list))
        .route("/admin/users/roles", get(admin_users::roles))
        .route("/admin/users/create", post(admin_users::create))
        .route("/admin/users/update", post(admin_users::update))
        .route("/admin/users/toggle", post(admin_users::toggle))
        .route("/admin/users/delete", post(admin_users::delete))
        .route("/api/method/upload_file", post(files::upload_file))
        .route(
            "/api/method/frappe.desk.desktop.get_workspaces",
            get(desk::get_workspaces_native).post(desk::get_workspaces_native),
        )
        .route(
            "/api/method/frappe.desk.form.load.getdoc",
            get(api::getdoc_native),
        )
        .route(
            "/api/method/frappe.desk.form.load.getdoctype",
            get(api::getdoctype_native),
        )
        .route(
            "/api/method/frappe.desk.form.load.getdoctypecolumns",
            get(api::getdoctype_columns_native),
        )
        .route(
            "/api/method/frappe.desk.search.search_link",
            get(api::search_link).post(api::search_link_post),
        )
        .route(
            "/api/method/frappe.desk.search.get_link_title",
            get(api::get_link_title).post(api::get_link_title_post),
        )
        .route(
            "/api/method/frappe.client.validate_link_and_fetch",
            get(api::validate_link_and_fetch).post(api::validate_link_and_fetch_post),
        )
        .route(
            "/api/method/frappe.desk.desk_page.getpage",
            get(api::getpage).post(api::getpage_post),
        )
        .route(
            "/api/method/frappe.core.page.permission_manager.permission_manager.get_roles_and_doctypes",
            get(permissions::get_roles_and_doctypes_get).post(permissions::get_roles_and_doctypes_post),
        )
        .route(
            "/api/method/frappe.core.page.permission_manager.permission_manager.get_permissions",
            get(permissions::get_permissions_get).post(permissions::get_permissions_post),
        )
        .route(
            "/api/method/frappe.core.page.permission_manager.permission_manager.add",
            post(permissions::add_permission_post),
        )
        .route(
            "/api/method/frappe.core.page.permission_manager.permission_manager.update",
            post(permissions::update_permission_post),
        )
        .route(
            "/api/method/frappe.core.page.permission_manager.permission_manager.remove",
            post(permissions::remove_permission_post),
        )
        .route(
            "/api/method/frappe.core.page.permission_manager.permission_manager.get_users_with_role",
            post(permissions::get_users_with_role_post),
        )
        .route(
            "/api/method/frappe.desk.reportview.get",
            get(api::reportview_get).post(api::reportview_get),
        )
        .route(
            "/api/method/frappe.desk.reportview.get_count",
            get(api::reportview_get_count).post(api::reportview_get_count),
        )
        .route(
            "/api/method/frappe.desk.desktop.get_desktop_page",
            get(desk::get_desktop_page).post(desk::get_desktop_page_post),
        )
        .route(
            "/api/method/thruster.upload",
            post(thruster::upload_binary).layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route(
            "/api/method/thruster.upload_chunk",
            post(thruster::upload_binary_chunk).layer(DefaultBodyLimit::max(20 * 1024 * 1024)),
        )
        .route(
            "/api/method/:method",
            get(api::call_method_get).post(api::call_method),
        )
        .route("/files/*filename", get(files::serve_public))
        .route("/private/files/*filename", get(files::serve_private))
        .route("/ws", get(ws_handler))
        .route(
            "/socket.io/",
            get(socketio::handle_get).post(socketio::handle_post),
        )
        .nest_service("/assets/frappe/dist", ServeDir::new("crates/http/assets/frappe/dist"))
        .nest_service("/assets/frappe/node_modules", ServeDir::new("apps/frappe/node_modules"))
        .nest_service("/assets/frappe", ServeDir::new("apps/frappe/frappe/public"))
        .route("/login", get(desk::serve_login))
        // The bundled Frappe Desk JS only strips the /desk prefix. Redirect
        // /app so the SPA sees a URL it can route correctly.
        .route("/app", get(|| async { Redirect::temporary("/desk") }))
        .route(
            "/app/*path",
            get(|path: axum::extract::Path<String>| async move {
                Redirect::temporary(&format!("/desk/{}", *path))
            }),
        )
        .route("/desk", get(desk::serve_desk_dispatch))
        .route("/desk/*path", get(desk::serve_desk_dispatch))
        // Escape hatch for reports / advanced Frappe Desk screens that the
        // custom workspace UI does not implement yet.
        .route(
            "/desk-classic",
            get(|| async { Redirect::temporary("/desk?classic=1") }),
        )
        .route(
            "/desk-classic/*path",
            get(|axum::extract::OriginalUri(uri): axum::extract::OriginalUri| async move {
                let path = uri.path().trim_start_matches("/desk-classic");
                Redirect::temporary(&format!("/desk{}?classic=1", path))
            }),
        )
        .route("/thruster/:platform/:filename", get(thruster::serve_binary))
        .fallback(desk::serve_custom_desk);

    // crates/http/assets holds the dev/test SPA (index.html, app.js) — a
    // development harness, not a production surface. Serve it from debug
    // builds only; release builds get no blanket /assets mount at all.
    #[cfg(debug_assertions)]
    let router = router.nest_service("/assets", ServeDir::new("crates/http/assets"));

    // Baseline security headers on every response (off via
    // ANRI_SECURITY_HEADERS=off for proxy-managed deployments).
    let router = if crate::middleware::security_headers::enabled() {
        router.layer(axum::middleware::from_fn(
            crate::middleware::security_headers::security_headers,
        ))
    } else {
        router
    };

    router
}
