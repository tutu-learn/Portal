#!/usr/bin/env node
// Standalone runner for the same checks the anri-guard plugin exposes.
//
//   node scripts/anri-check.mjs [path] [--errors-only] [--json]
//
// Exit code 1 when there are errors, 0 otherwise.

import { findAnriRoot, scanRepo, formatReport } from "../.opencode/plugins/anri-guard/guards.mjs";

const args = process.argv.slice(2);
const flags = new Set(args.filter((a) => a.startsWith("--")));
const positional = args.filter((a) => !a.startsWith("--"));
const start = positional[0] ?? process.cwd();

const root = findAnriRoot(start);
if (!root) {
  console.error(`anri-check: no Anri repo found from ${start}`);
  process.exit(2);
}

const report = scanRepo(root);

if (flags.has("--errors-only")) {
  report.findings = report.findings.filter((f) => f.severity === "error");
}

if (flags.has("--json")) {
  console.log(JSON.stringify(report, null, 2));
} else {
  console.log(formatReport(report));
}

process.exit(report.stats.errors > 0 ? 1 : 0);
