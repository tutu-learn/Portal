---
description: Security-review the current Anri diff (read-only)
agent: anri-auditor
subagent: true
---

Review $ARGUMENTS against the Anri security contract.

If no path is given, review the working tree diff (`git status --short`,
`git diff`). If there is no diff, review the current branch's changes against
`master`.

Load the `anri-security-review` skill and follow its checklist. Trace each
changed boundary from the caller to the data sink. Run `anri_audit` for the
mechanical checks.

Report findings by severity with `file:line`, the exploit or failure mode, and
the fix. State what you verified and what you could not verify. Do not edit
files.
