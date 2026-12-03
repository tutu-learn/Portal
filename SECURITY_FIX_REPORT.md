# Account-Containment Security Fix — Report

**Date:** 2026-12-03  
**Target of the original assessment:** `https://compliance-system.sebrus.dev`  
**Codebase fixed:** `RustroverProjects/PortalAnri/Portal` (Anri framework, Rust crates and HTTP layer)

---

## 1. Executive summary

The reported defect was reproduced in code: the custom Frappe-compatible backend authenticated a password but never consulted `User.enabled`, and session records were not linked to the User document's lifecycle. Deleting or disabling a User therefore did not revoke an issued `sid`.

The framework has been fixed at four layers:

1. **Login/session creation** refuses to mint a session for a missing or disabled User.
2. **Every authenticated request** re-checks that the session's User still exists and is enabled; a stale `sid` is rejected and purged.
3. **Disable and delete handlers** proactively revoke every session for the affected User.
4. **Administrator tooling** now includes a page at `/admin/sessions` to see all live sessions and kill one session, all sessions for one user, or all sessions site-wide.

No database schema change is required.

---

## 2. Root causes found in the code

### 2.1 Login ignored `User.enabled`

File: `crates/session/src/auth.rs`

`AuthService::login_with_metadata` looked up the password hash and verified it, then immediately created a session:

```rust
let (canonical_user, hash) = self.find_user_credentials(pool, username).await?;
if !self.verify_password(password, &hash).await? {
    return Err(RuntimeError::Auth("invalid password".into()));
}
self.store.create_with_metadata(pool, canonical_user, site.into(), metadata).await
```

There was no check of `User.enabled`. A disabled account could therefore obtain fresh 24-hour sessions indefinitely.

### 2.2 Session creation itself had no account-state gate

File: `crates/session/src/session.rs`

`SessionStore::create_with_metadata` inserted into `__kiff_sessions` and `tabSessions` without checking whether the user existed or was enabled. Even if the login handler had been fixed, other login flows (`oauth_login.rs`, `session_cookie_after_py_login`) called `create` directly.

### 2.3 No session revocation by user

`SessionStore` had `get`, `delete` (single sid), and metadata updates, but no operation that deleted all sessions for a User. The User delete and update handlers only mutated the User row:

- `crates/http/src/handlers/api.rs` — `update_doc` saved the User and cleared the role cache.
- `crates/http/src/handlers/api.rs` — `delete_doc_inner` deleted the User row and cleared the role cache.
- `desk_form_save` (the Desk save path) did the same.

Neither touched `__kiff_sessions` or `tabSessions`.

### 2.4 Request authentication trusted any unexpired sid

File: `crates/http/src/middleware/auth.rs`

`authenticate_request` accepted a cookie session whenever `store.get` returned a non-expired row. It never loaded the User document, so a deleted User's retained sid continued to authenticate.

### 2.5 Two independent cookie readers bypassed the central middleware

- `crates/http/src/handlers/desk.rs` — `extract_user_from_request` read the sid directly to serve `/desk`.
- `crates/kiff_logger/src/page.rs` — `session_user_from_cookie` read the sid directly for the Kiff Logger token page.

Both would have continued to accept a stale session even after the central middleware was fixed.

### 2.6 No administrative visibility or revocation surface

There was no page or API for an Administrator / System Manager to list all live sessions or revoke them. `logout` was the only revocation primitive and requires the account owner to cooperate.

### 2.7 Related issue not fixed in this change

The assessment also reported a permission bypass on `frappe.client.get_list` (finding #8) and missing CSRF enforcement on state-changing requests. Those are separate defects. This change adds an XMLHttpRequest-header requirement to the new session-kill endpoint, but it does not introduce a general CSRF-token system for the rest of the app, and it does not fix the `get_list` permission bypass.

---

## 3. Changes made

### 3.1 Session crate (`crates/session`)

**`src/auth.rs`**

- Added `is_enabled_value(Option<&Value>) -> bool`:
  - truthy for `1`, `"1"`, `"true"`, `"yes"`, `"on"`, boolean `true`;
  - false for `0`, empty, null, missing, or any other value (fail closed).
- Added `user_is_enabled(pool, username) -> Result<bool>`:
  - resolves the User by `name`, then by `email` (needed because this deployment can name User documents by UUID while the login string is the email);
  - returns false when no row exists, so a deleted User is inactive.
- `login_with_metadata` now rejects a disabled User with a generic auth error before creating a session.

**`src/session.rs`**

- `create_with_metadata` now refuses to create a session unless the User exists and is enabled. This covers every login flow, including OAuth and the Python shim.
- Added `delete_user_sessions(pool, user)` — deletes from `__kiff_sessions` and `tabSessions` by user.
- Added `list_user_sessions(pool, user)` and `list_all_sessions(pool)` — live sessions only, expired rows filtered out.
- Added `delete_all_sessions(pool)` — clears both session tables.
- Added `session_ref(session_id)` — a SHA-256/base64url digest used as a non-secret handle for a session. The raw sid is a bearer credential and is never returned by the admin API.
- Added `delete_session_by_ref(pool, reference)` — finds the matching live session and deletes it.
- Refactored row parsing into `session_from_row` / `sessions_from_rows`.

**`src/lib.rs`**

- Re-exports `is_enabled_value`, `user_is_enabled`, and `session_ref`.

### 3.2 Request boundary (`crates/http/src/middleware/auth.rs`)

- Split cookie authentication into `authenticate_cookie`.
- After loading the session, it now calls `session::user_is_enabled`:
  - enabled → continue;
  - disabled/deleted → delete all sessions for that user and return `None` (Guest);
  - lookup error → fail closed.
- Bearer-token authentication behaviour is unchanged.

### 3.3 User lifecycle handlers (`crates/http/src/handlers/api.rs`)

Added `contain_user_account(state, pool, user)`:

- deletes every session for the user;
- clears the permissions role cache.

Called from:

- `update_doc` native save when `User.enabled` becomes false;
- `update_doc` Python fallback when the returned User payload is disabled;
- `desk_form_save` after a User create/update where the saved document is disabled;
- `delete_doc_inner` on both the Python success path and the native fallback delete path.

`user_doc_is_enabled(doc)` wraps `is_enabled_value(doc.fields.get("enabled"))`.

### 3.4 Desk and Kiff Logger cookie readers

- `crates/http/src/handlers/desk.rs` — `extract_user_from_request` now checks `user_is_enabled` and purges sessions for a disabled/deleted user before returning `None`.
- `crates/kiff_logger/src/page.rs` — `session_user_from_cookie` now does the same.

### 3.5 Administrative session console

New files:

- `crates/http/src/handlers/admin_sessions.rs`
- `crates/http/src/handlers/admin_sessions.html`

New routes:

| Method | Path | Purpose |
|---|---|---|
| `GET` | `/admin/sessions` | HTML console |
| `GET` | `/admin/sessions/list` | JSON list of live sessions (no raw sids) |
| `POST` | `/admin/sessions/kill` | Kill `{ref}`, `{user}`, or `{all:true}` |

Access:

- `Administrator` or any user with the `System Manager` role, via the existing `require_permission_manager`.
- A stale/disabled session is rejected by `authenticate_request` before the role check.

Page features:

- active session count, unique-user count, most recent activity;
- table of User, IP, User agent, Created, Last active, Expires;
- filter by user / IP / user agent;
- **Kill** one session;
- **Kill user** (all sessions for that user);
- **Kill all sessions**;
- confirmation dialog, 30-second auto-refresh, escaped HTML rendering.

Mutation requests must include `X-Requested-With: XMLHttpRequest`. A cross-site HTML form cannot set that header, and a cross-origin fetch would have to pass CORS.

### 3.6 Native user-management console

To replace the Frappe User form for day-to-day administration, a native user
screen was added:

- `crates/http/src/handlers/admin_users.rs`
- `crates/http/src/handlers/admin_users.html`

Routes:

| Method | Path | Purpose |
|---|---|---|
| `GET` | `/admin/users` | HTML user-management page |
| `GET` | `/admin/users/list` | users, roles, status, live session counts |
| `GET` | `/admin/users/roles` | roles available for assignment |
| `POST` | `/admin/users/create` | create a User (hashed password + roles) |
| `POST` | `/admin/users/toggle` | enable / disable a User |
| `POST` | `/admin/users/delete` | permanently delete a User |

Behaviour:

- Administrator / System Manager only.
- Create validates email uniqueness, requires a first name and an 8+ character
  password, resolves roles against the `role` table, hashes the password through
  `orm::password::process_password_fields_for_save`, and inserts the User plus
  its `Has Role` child rows through the native ORM.
- Disable revokes all sessions for the user; delete removes the User, its common
  child rows (`has_role`, `user_email`, `user_social_login`, `defaultvalue`,
  `block_module`), its `__auth` password entries, and all sessions.
- `Administrator` and `Guest` are protected from delete/disable, and an admin
  cannot delete or disable their own account.
- Mutations require `X-Requested-With: XMLHttpRequest`.
- The UI supports search, status/session counts, role display, add-user modal,
  enable/disable, and delete with confirmation.

### 3.7 Existing `/api/method` endpoints

Also added in `crates/http/src/handlers/auth.rs`:

| Method | Path | Purpose |
|---|---|---|
| `POST` | `/api/method/frappe.sessions.get_sessions` | list own sessions, or another user's if admin |
| `POST` | `/api/method/frappe.sessions.clear_sessions` | admin-only, clear all sessions for `user` |

These return metadata only, never raw session ids.

---

## 4. Verification performed

Commands run from `/Users/johannnefdt/RustroverProjects/PortalAnri/Portal`:

```bash
cargo check -p session -p kiff_logger -p http@0.1.0
cargo test -p session
cargo test -p http@0.1.0 --lib
cargo test -p kiff_logger
cargo test -p open_frappe --test http
cargo test --workspace
node scripts/anri-check.mjs
```

Results:

- `cargo check` — passed. Only pre-existing workspace/manifest warnings (`anyhow`, `rayon`, `tokio-util`, `jsonwebtoken`).
- `cargo test -p session` — 2 unit tests + 6 lifecycle tests passed.
- `cargo test -p http@0.1.0 --lib` — 45 tests passed.
- `cargo test -p kiff_logger` — passed (no tests).
- `cargo test -p open_frappe --test http` — 23 tests passed after updating the session fixtures to seed an enabled `testuser` (session creation now requires a live User).
- `cargo test --workspace` — passed.
- `node scripts/anri-check.mjs` — no errors; only pre-existing warnings in unrelated files.

New regression tests in `crates/session/tests/account_lifecycle.rs`:

1. `enabled_value_fails_closed`
2. `user_state_resolves_by_email_for_uuid_named_users`
3. `disabled_user_cannot_log_in_or_keep_a_session`
4. `deleted_user_cannot_log_in_and_sessions_are_revocable`
5. `admin_refs_can_list_and_kill_individual_sessions`
6. `admin_can_kill_every_session`

`cargo clippy -p session --all-targets --no-deps -- -D warnings` is clean apart from the pre-existing unused `jsonwebtoken` manifest warning. Full-workspace clippy is not clean today: `sql-translator`, `log_engine`, and `http` contain pre-existing clippy findings unrelated to this change.

---

## 5. Behaviour after the fix

- **Disabled account:** `POST /api/method/login` returns 401 and no `Set-Cookie`. Existing sessions are revoked on disable, and any request with a retained sid is rejected at the boundary.
- **Deleted account:** login already failed with “user not found”; now the retained sid is also rejected, and all sessions are purged on delete.
- **Session creation:** any flow that tries to create a session for a missing/disabled User (password, OAuth, Python shim) fails.
- **Administrator:** `GET /admin/sessions` shows all live sessions; kill actions revoke immediately.
- **Expired sessions:** filtered from listings and still cleaned up on `get`.

---

## 6. Deployment notes

1. Rebuild and redeploy the affected crates/binary (`session`, `kiff_logger`, `http`).
2. No migration is required; the fix uses the existing `__kiff_sessions` and `tabSessions` tables.
3. On redeploy, existing stale sessions are not proactively purged for every user, but they become unusable immediately because every request re-validates the User state. The first request with a stale sid also purges that user's sessions.
4. The disabled test account from the assessment (`3c86679d-ed0a-4ba4-abae-21714c29cdda`) should still be removed by the site owner. With this fix it can no longer log in or use an existing session, but the row remains.
5. If a reverse proxy caches `/admin/sessions` responses, exclude it. The page and JSON are per-session/admin.

---

## 7. Remaining work / not covered

- **General CSRF protection:** only the new session-kill endpoint has the XMLHttpRequest requirement. Other cookie-authenticated state-changing endpoints still need a CSRF-token design.
- **`frappe.client.get_list` permission bypass (finding #8):** separate authorization defect, not changed here.
- **API keys / Kiff Logger bearer tokens:** user lifecycle revocation currently covers `sid` sessions. Machine tokens should be reviewed separately if they are meant to be tied to User state.
- **Python shim:** `python/frappe/**` was intentionally not modified; the fix is in the Rust framework layer as requested. If another code path deletes Users without going through the HTTP handlers, the request-boundary check still blocks retained sessions, but proactive purge would need a shim/ORM hook.
- **Live verification:** the original assessment was against `compliance-system.sebrus.dev`; these changes were verified with unit/integration tests locally, not by re-running the live proof against the deployed host. The new `/admin/users` flows (create/delete/toggle) compile and the page is wired, but were not exercised against a live site in this session. User creation depends on the site's DocField metadata for `new_password` and the `Has Role` child table being present, as the existing native insert path does.

---

## 8. Key files changed

```
crates/session/src/auth.rs                 account-state gate + enabled parsing
crates/session/src/session.rs              session purge/list/ref/delete-by-ref
crates/session/src/lib.rs                  exports
crates/http/src/middleware/auth.rs         per-request User enabled check
crates/http/src/handlers/api.rs            purge on User disable/delete
crates/http/src/handlers/auth.rs           frappe.sessions.get_sessions / clear_sessions
crates/http/src/handlers/desk.rs           desk cookie reader checks enabled
crates/http/src/handlers/mod.rs            admin_sessions module
crates/http/src/handlers/admin_sessions.rs admin session console handlers
crates/http/src/handlers/admin_sessions.html admin session console UI
crates/http/src/handlers/admin_users.rs    native user-management handlers
crates/http/src/handlers/admin_users.html  native user-management UI
crates/http/src/router.rs                  routes
crates/kiff_logger/src/page.rs             kiff logger cookie reader checks enabled
crates/session/tests/account_lifecycle.rs  regression tests
tests/http/test_auth.rs                    integration fixtures seed an enabled user
```

Reverted formatting-only churn in unrelated HTTP files so the diff contains only functional changes.
