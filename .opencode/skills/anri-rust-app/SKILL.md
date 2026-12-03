---
name: Anri Rust app contract
description: Use when adding or changing an Anri Rust app, HTTP route, API method, document hook, scheduled job, or anything that reads/writes documents. Covers authentication, permission checks, error types, and test patterns.
---

# Anri Rust app contract

An Anri app is a crate implementing `RustApp`. In-repo apps live in
`rust_apps/<app>/`; external apps depend on the `anri` facade and ship their own
binary. Never add a table or a route without the checks below.

## Skeleton

```rust
use anri::prelude::*;

pub struct MyApp;

#[anri::async_trait]
impl RustApp for MyApp {
    fn name(&self) -> &'static str { "my_app" }
    fn version(&self) -> &'static str { "0.1.0" }

    fn doctypes(&self) -> Vec<DoctypeFixture> {
        vec![DoctypeFixture::new(
            "My Module",
            "My Thing",
            include_str!("doctypes/my_module/my_thing.json"),
        )]
    }

    fn routes(
        &self,
        _ctx: &AppContext,
        router: Router<AppState>,
    ) -> Router<AppState> {
        router.route("/my_app/things", axum::routing::get(list_things))
    }

    fn api_methods(&self) -> Vec<ApiMethod> {
        // POST-only by default. Only `.with_allow_get(true)` for pure reads.
        vec![ApiMethod::new("my_app.list_things", list_things_method)]
    }
}
```

`name()` is the stable app id (snake_case) and prefixes API methods. Add the app
to `rust_apps/apps.json` for in-repo apps.

## HTTP handler — authenticate, authorize, then act

Use the framework session middleware in-repo; for machine-to-machine endpoints
use an explicit bearer token and the same authorization step.

```rust
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use http::middleware::auth::authenticate_request;
use http::site::resolve_site_pool;

pub async fn list_things(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<serde_json::Value>>, (StatusCode, Json<serde_json::Value>)> {
    // 1. Authenticate.
    let session = authenticate_request(&state, &headers)
        .await
        .ok_or_else(|| (StatusCode::UNAUTHORIZED, Json(serde_json::json!({ "error": "authentication required" }))))?;

    // 2. Resolve the tenant pool for this request.
    let pool = resolve_site_pool(&state, &headers)
        .ok_or_else(|| (StatusCode::SERVICE_UNAVAILABLE, Json(serde_json::json!({ "error": "no database" }))))?;

    // 3. Authorize the DocType (and the row when you have one).
    let allowed = state
        .permissions
        .has_permission(&pool, &session.user, "My Thing", "read", None)
        .await
        .map_err(internal)?;
    if !allowed {
        return Err((StatusCode::FORBIDDEN, Json(serde_json::json!({ "error": "not permitted" }))));
    }

    // 4. Query with permission conditions for list paths.
    let conditions = state
        .permissions
        .get_permission_query_conditions(&pool, &session.user, "My Thing")
        .await
        .map_err(internal)?;

    let rows = pool
        .get_list("My Thing", Default::default(), conditions.as_deref())
        .await
        .map_err(internal)?;

    Ok(Json(rows.into_iter().map(|d| d.into_json()).collect()))
}

fn internal<E: std::fmt::Display>(e: E) -> (StatusCode, Json<serde_json::Value>) {
    // Log the detail; return a generic body (audit L1).
    tracing::error!(error = %e, "list_things failed");
    (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({ "error": "internal error" })))
}
```

Rules:

- Load the **stored** document before a write and check `has_permission` against
  it. Never check against a body-supplied `owner` (H4).
- Never accept `docstatus`, `owner`, `modified_by`, or roles from the body.
- Mutating routes are POST/PUT/PATCH; never GET (M2).
- Return generic error bodies to non-admins; details go to the log (L1).
- Private file downloads need a `PrivateFileGate` registration; do not reuse the
  public file path for user data.

## API method

```rust
pub async fn list_things_method(
    ctx: AppContext,
    params: HashMap<String, serde_json::Value>,
) -> error::Result<serde_json::Value> {
    let user = ctx.user.as_deref().ok_or_else(|| {
        error::RuntimeError::Auth("authentication required".into())
    })?;

    let pool = ctx
        .state
        .pools
        .iter()
        .next()
        .map(|e| e.value().core().clone())
        .ok_or_else(|| error::RuntimeError::Config("no database pool".into()))?;

    if !ctx
        .state
        .permissions
        .has_permission(&pool, user, "My Thing", "read", None)
        .await?
    {
        return Err(error::RuntimeError::Permission("not permitted".into()));
    }

    // ... query via the ORM, bind all values, validate identifiers.
    Ok(serde_json::json!({ "ok": true }))
}
```

- `AppContext.user` is `None` for guests — fail closed.
- Mutations keep `ApiMethod::new` (POST-only). `.with_allow_get(true)` is only
  for pure reads.
- Return `RuntimeError::{Auth, Permission, NotFound, Validation, Config}` so the
  HTTP layer maps them consistently.

## Document hooks

```rust
fn doc_hooks(&self) -> Vec<DocHook> {
    vec![DocHook::new(DocEvent::BeforeSave, "My Thing", |ctx, doc| {
        // Validate invariants, set derived fields, never trust client owner.
        Ok(())
    })]
}
```

Hooks receive `(&AppContext, &orm::Document)`. Keep them fast and side-effect
light; queue slow work. Do not recurse into saves.

## SQL and the split-DB router

- Prefer `get_doc` / `get_list` / `insert_doc` / `save_doc` / `delete_doc`.
- Raw SQL: bind values, double-quote table and column names
  (`SELECT * FROM "my_table" WHERE "name" = ?`), and let the pool route by the
  first quoted non-core table.
- Validate identifiers with the ORM helpers before interpolation.
- `format!` SQL outside `crates/orm`, the python-bridge DB layer, and the SQL
  translator is blocked by the strict-mode guard.

## Errors and logging

- Propagate with `?`; map to `RuntimeError` at the boundary.
- No `unwrap`/`expect` on request data, DB rows, or parse results.
- Use `tracing` (`tracing::error!`, `warn!`, `info!`), not `println!`.
- Do not log secrets, tokens, passwords, session ids, or raw request bodies.

## Tests

- Pure logic: unit tests in the same file.
- Route: build the router with a test `AppState` (see `crates/http` tests),
  assert 401 without a session, 403 without permission, 200 with both.
- API method: call the handler with a signed-in `AppContext` and assert the
  permission denial path.
- DocType round-trip: insert a row with an explicit `name`, read it back,
  assert fields.

## Checklist before saying done

- [ ] `RustApp` impl compiles; app listed in `apps.json` (in-repo).
- [ ] Every handler authenticates and authorizes.
- [ ] Mutations are POST-only; no client-controlled identity fields.
- [ ] No raw SQL interpolation; identifiers validated and quoted.
- [ ] No secrets in responses/logs; errors are generic at the boundary.
- [ ] `cargo fmt`, `cargo check -p <crate>`, `cargo test -p <crate>`, and
      `anri_check` pass.
