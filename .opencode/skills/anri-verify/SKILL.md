---
name: Anri verification gate
description: Use before declaring any Anri change complete, when a build/test fails, or when asked to verify the workspace. Covers cargo fmt/check/clippy/test, the anri_check tool/CLI, and how to report results honestly.
---

# Anri verification gate

Run from the repo root. Use the narrowest crate that covers the change, then the
workspace when the change crosses crates.

## 1. Format

```bash
cargo fmt --all
```

Formatting is not a failure signal, but do not leave unrelated reformatting in
the diff. If `cargo fmt --all` rewrites files you did not touch, say so.

## 2. Compile the touched crate

```bash
cargo check -p <crate>
```

Crate names: `error`, `config`, `orm`, `sql-translator`, `python-bridge`,
`permissions`, `session`, `queue`, `metadata`, `http`, `runtime`, `anri`,
`log_engine`, `kiff`, `kiff_logger`, `rust_apps_core`. External apps use their
own package name.

If the change touches shared types, also run `cargo check --workspace`.

## 3. Lints

```bash
cargo clippy -p <crate> --all-targets -- -D warnings
```

If the crate already has pre-existing clippy failures, record them and run
clippy without `-D warnings`; do not "fix" unrelated code to make the gate green.

## 4. Tests

```bash
cargo test -p <crate>
# or, for a cross-crate change:
cargo test --workspace
```

The Azure pipeline gate is `cargo test --workspace`; a PR is not mergeable until
that passes. Run at least the touched crate locally.

## 5. Anri checks

Call the tool:

```
anri_check
```

or run the CLI:

```bash
node scripts/anri-check.mjs        # from the repo root
node scripts/anri-check.mjs --errors-only
```

It validates every DocType JSON, checks fixture registration, and scans Rust for
banned patterns (`todo!`, `unimplemented!`, `dbg!`, permissive CORS,
SQL-format outside the ORM). Exit code 1 means errors.

For a security-sensitive change:

```
anri_audit
```

or launch the `anri-auditor` subagent on the diff.

## 6. Runtime smoke test (when applicable)

Only if the change affects startup, migrations, HTTP, auth, or the Python
bridge:

```bash
cargo build -p runtime --release
./target/release/kiff start
```

Do not touch `sites/**` or run destructive SQL against a live site. Ask first.

## Reporting

State exactly what you ran and what happened:

```
Verified:
- cargo fmt --all (clean)
- cargo check -p http (ok)
- cargo test -p http (14 passed)
- anri_check (0 errors, 2 warnings: ...)

Not verified:
- runtime smoke test (needs Python 3.14 + apps/frappe)
```

Never say "all checks pass" unless you ran them in this session. If a command
times out or is skipped, say so and why.
