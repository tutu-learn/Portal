---
name: Anri security review
description: Use when reviewing an Anri change, a diff, a new route, a DocType, the Python shim, or before merging. Runs the C1–H5 audit checklist from documents/SECURITY_AUDIT_REPORT.md and reports findings with file:line.
---

# Anri security review

Review the **change**, not the whole repo, unless asked for a full audit. Trace
from the HTTP boundary (or API method / queue job / scheduler) to the data sink.
Every finding needs a file:line and a concrete exploit or failure mode.

Severity: **Critical** = unauthenticated compromise; **High** = authenticated
privilege escalation / data exposure; **Medium** = needs a precondition or
weakens audit integrity; **Low/info** = hardening.

## Checklist

### Authorization (C2, C3, H1, H4, H5, M11)

- [ ] Every new route/method authenticates before doing work.
- [ ] Every read/write checks `has_permission` for the specific DocType and,
      for a single document, against the **stored** row.
- [ ] List/query paths apply `get_permission_query_conditions`.
- [ ] `owner`, `docstatus`, roles, and `if_owner` come from the session/stored
      doc, never the request body.
- [ ] No fail-open fallback when the pool/whitelist is unavailable.
- [ ] Websocket/subscription rooms are authorized for the caller.
- [ ] Private files require a session and a `PrivateFileGate`; no path traversal
      (`..`, `\`, NUL, encoded separators).

### SQL (C4, C5, H2, M10, L8)

- [ ] All values are bound parameters.
- [ ] All identifiers (table, column, order-by, select) are validated against
      `validate_doctype` / `validate_column_name` and double-quoted.
- [ ] No `format!`/`concat!` SQL from request data outside the ORM/bridge layer.
- [ ] DocType/field names from metadata are not emitted raw into DDL.
- [ ] Usernames in permission fragments are bound, not interpolated.

### Secrets and crypto (C6, M16, L14)

- [ ] No default or hardcoded credentials; no credential literals in code/tests.
- [ ] Passwords use argon2id; tokens are 256-bit random and stored hashed.
- [ ] Secrets are not logged, returned, or stored in writable `Data` fields.
- [ ] `site_config.json` / `private/` permissions are restrictive; no keys in git.
- [ ] Audit/log records are tamper-evident where the product promises it.

### Web boundary (C1, M2, M12, M13, M14)

- [ ] State-changing methods are POST-only; CSRF expectations are explicit.
- [ ] CORS is an explicit allow-list, never permissive.
- [ ] `X-Forwarded-For` is honored only from trusted proxies.
- [ ] Redirect URIs / OAuth state are server-derived and validated.
- [ ] TLS/proxy expectations are documented; bind defaults are loopback.

### Errors and DoS (L1, L5, L11, I5)

- [ ] Non-admin errors are generic; tracebacks/SQL/paths go to logs.
- [ ] List limits and payload sizes are clamped.
- [ ] Recursive/cyclic inputs are bounded.
- [ ] Rate limits exist on login/ingest where abuse is plausible.

### Persistence (hard rule)

- [ ] Every new table has a DocType JSON, fixture registration, explicit
      `name`, and permissions.
- [ ] No plaintext secret field; no `All`/`Guest` write.
- [ ] Migrations are idempotent and domain-aware.

## Grep starting points

```bash
rg -n 'format!\(.*(SELECT|INSERT|UPDATE|DELETE)' crates rust_apps --glob '!crates/orm/**'
rg -n 'CorsLayer::permissive|X-Forwarded-For|with_allow_get\(true\)'
rg -n 'unwrap\(\)|expect\(' crates/http/src/handlers rust_apps
rg -n 'owner|docstatus' crates/http/src/handlers/api.rs rust_apps --glob '*.rs'
rg -n '(password|secret|token|api_key)\s*[:=]\s*"' crates rust_apps
rg -n 'execute_sql\(|get_list\(|count\(' crates rust_apps | head -80
rg -n 'CREATE TABLE|ALTER TABLE' crates rust_apps --glob '!crates/orm/**'
```

## Report format

```
## Findings
1. [High] crates/http/src/handlers/foo.rs:42 — unauthenticated path
   - What: handler returns the row before authenticate_request.
   - Exploit: GET /foo?id=... leaks any tenant's row.
   - Fix: authenticate, resolve pool, has_permission("read", doc).

## Verified
- Auth checked at ...
- Values bound at ...

## Not verified
- Python shim callback path (needs runtime).
```

Do not edit files in a review. Report only. If asked to fix, switch to the
`anri` agent and apply the fixes with tests.
