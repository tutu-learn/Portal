---
description: Run the Anri verification gate (fmt, check, test, anri_check)
agent: anri
---

Run the Anri verification gate for $ARGUMENTS (default: the crate(s) touched by
the working tree; if unknown, use `--workspace`).

Load the `anri-verify` skill, then run and report:

1. `cargo fmt --all`
2. `cargo check -p <crate>` (or `--workspace`)
3. `cargo clippy -p <crate> --all-targets -- -D warnings` (note pre-existing
   failures instead of fixing unrelated code)
4. `cargo test -p <crate>` (or `--workspace`)
5. `anri_check` and, if the change touches auth/SQL/files/shim, `anri_audit`

For each: exact command, pass/fail, and the first actionable error. Do not claim
a check passed without running it. If something cannot run in this environment,
say why and mark it unverified.
