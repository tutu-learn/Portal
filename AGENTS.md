# Anri Strict Harness

This repository is operated under **Anri strict mode**. The agent's job is to
produce production-grade Anri framework code — DocType-backed, permission-gated,
audited, and verified — not prototypes.

The `anri-guard` plugin injects a condensed version of these rules into every
model request, blocks invalid DocType JSON and banned Rust patterns at write
time, and exposes `anri_check` / `anri_audit` tools. This file is the durable
contract; when in doubt, this file wins.

---

## 0. Read before writing

| Need | Source |
|---|---|
| Framework invariants and hard rules | `documents/AI_CONTEXT.md` |
| Threat model and known vulnerabilities | `documents/SECURITY_AUDIT_REPORT.md` |
| Split-DB / domain routing | `docs/multi-db-approach.md` |
| Runtime setup and site layout | `documents/RUNTIME_SETUP.md` |
| The closest existing implementation | the crate/app you are changing |

The publisher repo (`Anri_runtime`) does not contain `documents/` or `docs/`;
read those from the framework checkout (`PortalAnri/Portal`) and apply the same
rules to the vendored DocType JSONs. Never edit `apps/frappe/**` there either.

If a rule below conflicts with the codebase, **stop and report the conflict**;
do not silently copy a known-bad pattern. The audit report documents real
vulnerabilities in this tree — "it already does X" is not a justification.

---

## 1. What "strict mode" means

A change is **not done** until all of the following are true:

1. Persistence is DocType-backed (§2).
2. Every boundary is authenticated and permission-checked (§3).
3. No SQL identifier or value is interpolated from untrusted input (§3).
4. No plaintext secret is stored, logged, or returned (§3).
5. No `todo!`, `unimplemented!`, `dbg!`, placeholder handler, or fake-success
   stub remains.
6. DocType JSON passes `anri_check`; Rust passes `cargo check` and
   `cargo clippy -D warnings` (where the crate is clippy-clean today).
7. Relevant tests exist and pass, plus `cargo test -p <crate>`.
8. You report the exact commands you ran and their results. Never claim a check
   passed that you did not run.

When a requirement cannot be met, say so explicitly and stop. A truthful
blocker beats a plausible stub.

---

## 2. Persistence contract — everything is a DocType

> Hard rule from `documents/AI_CONTEXT.md`. No exceptions except secret/internal
> state that must never appear in Desk, and those must be documented.

Every table an app stores rows in MUST be backed by a registered DocType:

1. **JSON** at `rust_apps/<app>/src/doctypes/<module>/<table>.json` (in-repo
   apps) or the equivalent `src/doctypes/` path in an external app crate.
   - `"doctype": "DocType"`, non-empty `"name"`, `"module"`.
   - `<table>.json` filename **must** equal `name.lower().replace(" ", "_")`.
   - Fields match the real columns; `Table`/`Link` fields declare `options`.
   - Explicit `permissions` for non-child DocTypes; never `All`/`Guest` with
     write/create/delete.
2. **Registration** — a `DoctypeFixture` in the app's `RustApp::doctypes()`:
   ```rust
   DoctypeFixture::new(
       "Module Name",
       "DocType Name",
       include_str!("doctypes/module_name/doctype_name.json"),
   )
   ```
3. **Identity** — every row carries a unique, non-empty `name`. If the natural
   key is composite, store the composite (or a UUID) in `name` and keep the
   natural key in real fields. Code-path INSERTs set `name` explicitly.
4. **No constraint reliance** — do not rely on PK/UNIQUE for upsert dedup;
   `doctype_sync` may have created the table without them. Use
   `SELECT`→`UPDATE`/`INSERT` or equivalent unique indexes, and keep migrations
   idempotent (`orm::doctype_sync::add_column_if_missing`).
5. **New table family?** If it belongs in a non-core domain, update
   `DbDomain::for_table` in `crates/orm/src/domain.rs` and add a test.

Child tables use `"istable": 1` (no permissions block). Singles use
`"issingle": 1`. Submittable DocTypes set `track_changes`.

Full contract and template: `.opencode/skills/anri-doctype/SKILL.md`.

---

## 3. Security contract

Derived from `documents/SECURITY_AUDIT_REPORT.md`. These are the invariants the
remaining findings are about; do not reintroduce them.

### 3.1 Authorization

- **Authenticate at the boundary.** Every HTTP handler resolves a session/user
  (`http::middleware::auth::authenticate_request` in-repo, or an explicit
  bearer-token check for machine endpoints) and returns 401/403 before doing
  work. Never rely on the route table or middleware "somewhere else".
- **Authorize the document, not just the table.** Call
  `permissions.has_permission(&pool, user, doctype, "read"|"write"|"create"|"delete", Some(&doc))`
  before returning or mutating. For list/query paths, apply
  `get_permission_query_conditions`.
- **Never trust client-supplied identity fields.** `owner`, `docstatus`,
  `modified_by`, roles, and `if_owner` decisions must come from the stored row or
  the session — load the stored doc first (H4).
- **Deny by default.** A missing pool/whitelist/session must fail closed (M11,
  H3). No `Ok(true)` fallbacks.
- **Mutating API methods are POST-only.** Do not opt into `with_allow_get(true)`
  for state changes (M2).

### 3.2 SQL

- Bind **every value**. No request data in SQL text.
- Validate **every identifier** (`table`, column, order-by) with the ORM helpers
  (`validate_doctype`, `validate_column_name`) and quote identifiers with double
  quotes — split-DB routing scans for `"table"` (C4, C5, H2).
- `format!` SQL is only acceptable inside `crates/orm/src`, the python-bridge DB
  layer, and the SQL translator. Anywhere else, use the ORM or bound params.
- Do not add `unwrap`/`expect` on request-derived data; return a typed
  `error::RuntimeError`.

### 3.3 Secrets

- Never persist plaintext secrets. Tokens: generate 256-bit random, store only
  an argon2/sha256 hash, show the raw value once (see `kiff_logger::token`).
- Never put secrets, session ids, password hashes, or raw payloads in logs,
  errors, or API responses. Store redacted forms.
- Secret-bearing payloads (manifests, registry creds, request bodies) stay in
  memory (see `k8s::payloads` pattern) unless a deliberate, documented exception
  is approved.
- DocType fields named `*token*`, `*secret*`, `*password*`, `*key*` must be
  `Password` type or `*_hash` + `read_only`.
- Do not commit credentials, `.env`, keys, `site_config.json`, or databases.

### 3.4 Web / files / errors

- File paths: reject `..`, backslashes, NUL; canonicalize and confirm the result
  stays under the base directory; authenticate private files (C1).
- CORS: explicit origin allow-list — never `CorsLayer::permissive()` (M12).
- Errors: generic body for non-admins; details go to the server log (L1).
- WebSocket: authenticate before upgrade; only the caller's own `user:{name}`
  room plus rooms they are authorized for (H5).
- Outbound requests: allow-list hosts/schemes; never fetch a user-supplied URL
  from the server without SSRF controls.

---

## 4. Rust app contract

In-repo apps live under `rust_apps/<app>/` and are listed in
`rust_apps/apps.json`. External apps depend on the `anri` facade and call
`anri::run(vec![Box::new(MyApp)])`.

```rust
use anri::prelude::*;

pub struct MyApp;

#[anri::async_trait]
impl RustApp for MyApp {
    fn name(&self) -> &'static str { "my_app" }
    fn version(&self) -> &'static str { "0.1.0" }

    fn doctypes(&self) -> Vec<DoctypeFixture> { /* include_str! fixtures */ }
    fn routes(&self, _ctx: &AppContext, router: Router<AppState>) -> Router<AppState> { router }
    fn api_methods(&self) -> Vec<ApiMethod> { vec![] }
    fn doc_hooks(&self) -> Vec<DocHook> { vec![] }
    fn scheduled_jobs(&self) -> Vec<ScheduledJob> { vec![] }
}
```

Rules:

- `name()` is the stable app id (snake_case); it becomes the API-method prefix.
- `ApiMethod::new` is POST-only by default. Leave it that way for mutations.
- Handlers/API methods return `error::Result<T>`; use `RuntimeError::Validation`,
  `Permission`, `NotFound`, `Auth` — not stringly `anyhow` at the boundary.
- Register DocTypes/workspaces/pages via the trait; do not write ad-hoc DDL.
- Tests: at minimum a unit test for pure logic and an integration-style test for
  the route/method's auth + happy path. See `crates/http` tests for patterns.
- No `unsafe` without a `// SAFETY:` justification; no process spawning from
  request data; no `println!` (use `tracing`/`log`).

Full contract: `.opencode/skills/anri-rust-app/SKILL.md`.

---

## 5. Python shim contract

`python/frappe/` is the drop-in shim, not upstream Frappe.

- **Never edit `apps/frappe/**`.** It is a clone of upstream and is overwritten.
  Fix behavior in `python/frappe/` or the Rust crates.
- Changes to `python/frappe/` are **security-critical**: they affect every
  Frappe app. Ask first, keep the change minimal, add a regression test, and
  preserve Frappe's public API shape.
- Delegation rule: DB, sessions, permissions, and metadata go through
  `anri_core`; everything else falls back to real Frappe.
- Filter formats must pass through unchanged (`{"field": ["in", [...]]}`), not
  be flattened to equality.
- Never widen a whitelist or swallow a permission error in the shim.

---

## 6. Protected paths and escalation

Blocked by the plugin and by `opencode.jsonc` permissions:

- `apps/frappe/**` — upstream clone.
- `target/**`, `sites/**`, `.git/**`.
- `site_config.json`, `*.db`, `*.pem`, `*.key`, `.env*`, `Cargo.lock`,
  `runtime.log`, `axum_test`-style committed binaries.

**Ask before editing** (security-critical, requires explicit user approval):

- `python/frappe/**` — shim.
- `crates/orm/**` — SQL/identifier handling.
- `crates/permissions/**` — authz engine.
- `crates/python-bridge/**` — FFI boundary.
- `crates/http/src/middleware/**` and `crates/http/src/handlers/**` — request
  boundary.

When blocked, explain the invariant and ask. Do not disable the guard, rename
the file to dodge it, or move the code elsewhere.

---

## 7. Verification gate

Run from the repo root (adjust the crate):

```bash
cargo fmt --all
cargo check -p <crate>
cargo clippy -p <crate> --all-targets -- -D warnings
cargo test -p <crate>
```

Then call the `anri_check` tool (or `node scripts/anri-check.mjs`). For a
security-sensitive change, run the `anri_audit` tool and the `anri-auditor`
subagent on the diff.

Report:
- files changed and why,
- DocTypes added/changed and their tables,
- permission checks added,
- commands run and results,
- anything not verified, and why.

---

## 8. Harness map

| Path | Purpose |
|---|---|
| `AGENTS.md` | This contract (auto-loaded by OpenCode). |
| `.opencode/agents/anri.md` | Primary strict implementer. |
| `.opencode/agents/anri-architect.md` | Read-only planner. |
| `.opencode/agents/anri-auditor.md` | Read-only security reviewer. |
| `.opencode/commands/anri-doctype.md` | `/anri-doctype <Name>` scaffold workflow. |
| `.opencode/commands/anri-review.md` | `/anri-review` security review of the diff. |
| `.opencode/commands/anri-verify.md` | `/anri-verify` run the gate. |
| `.opencode/skills/anri-doctype/` | DocType contract + template. |
| `.opencode/skills/anri-rust-app/` | Rust app/handler contract. |
| `.opencode/skills/anri-security-review/` | Audit checklist (C1–H5). |
| `.opencode/skills/anri-verify/` | Build/test/check recipes. |
| `.opencode/plugins/anri-guard/` | Enforcement plugin (hooks + tools). |
| `scripts/anri-check.mjs` | Standalone CLI for the same checks. |

The harness is source-controlled at
`RustroverProjects/AnriHarness/`; re-run its `install.sh` to update.
