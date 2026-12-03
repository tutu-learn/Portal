---
description: Scaffold a strict-mode Anri DocType (JSON + fixture + tests)
agent: anri
---

Create a fully compliant Anri DocType named **$1** in module **$2** (if no
module is given, infer it from the target app and say which you chose).

Load the `anri-doctype` skill first, then:

1. Inspect the target app (`rust_apps/<app>/` or the external crate) and the
   nearest existing DocType. Reuse its conventions.
2. Write `<crate>/src/doctypes/<module_snake>/<table>.json` with:
   - `doctype: "DocType"`, the exact `name`, `module`;
   - the minimum real fields the feature needs (no speculative fields);
   - `Table`/`Link` fields with `options`;
   - explicit `permissions` (no `All`/`Guest` write);
   - an identity plan: `autoname: "field:<key>"` or explicit `name` on insert.
3. Register it in the app's `RustApp::doctypes()` with `include_str!`.
4. Add the read/write code (handler or API method) with authentication and
   `has_permission` before touching the document. Mutations are POST-only.
5. Add a test that inserts a row with an explicit `name`, reads it back, and
   asserts the denial path for an unauthorized user.
6. Run `anri_check`, `cargo fmt --all`, `cargo check -p <crate>`,
   `cargo test -p <crate>`.

Stop and ask before editing `python/frappe/**`, `crates/orm/**`,
`crates/permissions/**`, or `crates/python-bridge/**`.

Do not report done until the checks above have actually run. Report the table
name, files changed, permissions added, and command results.
