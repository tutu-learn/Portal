import { existsSync, readFileSync } from "node:fs";
import { isAbsolute, relative, resolve, sep } from "node:path";
import { Plugin } from "@opencode/plugin";

import {
  STRICT_PREAMBLE,
  applyStringEdit,
  findAnriRoot,
  formatReport,
  patchPaths,
  protectionReason,
  scanRepo,
  scanRustSource,
  validateDoctypeJson,
} from "./guards.mjs";

const WRITE_TOOLS = new Set(["write", "edit", "patch", "apply_patch"]);
const DOCTYPE_JSON = /(^|\/)doctypes\/.+\.json$/;

function inputPath(input: any): string | undefined {
  return input?.path ?? input?.filePath ?? input?.file_path;
}

function inputContent(input: any): string | undefined {
  return input?.content ?? input?.newString ?? input?.new_string;
}

function relPath(root: string, abs: string) {
  return relative(root, abs).split(sep).join("/");
}

function formatFindings(findings: any[], limit = 40) {
  return findings
    .slice(0, limit)
    .map((f) => {
      const loc = f.line ? `${f.file}:${f.line}` : f.file || "";
      return `${f.severity === "error" ? "ERROR" : "WARN"} [${f.rule}] ${loc} — ${f.message}`;
    })
    .join("\n");
}

export default Plugin.define({
  id: "anri.guard",

  async setup(ctx) {
    const root = findAnriRoot(ctx.location.directory);
    if (!root) return;

    const base = ctx.location.directory;
    const disposers: Array<() => void> = [];

    /* -- 1. Always-on strict-mode system instructions ---------------------- */
    const contextReg = await ctx.session.hook("context", (event) => {
      event.system.push({ type: "text", text: STRICT_PREAMBLE });
    });
    disposers.push(() => void contextReg.dispose());

    /* -- 2. Compliance tools ---------------------------------------------- */
    const toolReg = await ctx.tool.transform((editor) => {
      editor.namespace({
        name: "anri",
        description: "Anri framework strict-mode compliance checks",
      });

      editor.add({
        name: "check",
        description:
          "Validate every DocType JSON in the repo and scan Rust sources for strict-mode violations. Run this before claiming any Anri change is done.",
        options: { namespace: "anri", codemode: true },
        input: {
          type: "object",
          properties: {
            path: {
              type: "string",
              description: "Optional file or directory to scope the scan to (defaults to the repo root).",
            },
          },
          additionalProperties: false,
        },
        execute: async (raw: any) => {
          const scoped = raw?.path ? resolve(base, raw.path) : root;
          const target = existsSync(scoped) ? scoped : root;
          const report = scanRepo(target);
          return { content: formatReport(report) };
        },
      });

      editor.add({
        name: "audit",
        description:
          "Run the Anri security checklist over the working tree or a given path. Reports findings with file:line; does not edit.",
        options: { namespace: "anri", codemode: true },
        input: {
          type: "object",
          properties: {
            path: { type: "string", description: "Optional file or directory (defaults to the repo root)." },
            errorsOnly: { type: "boolean", description: "Only show errors, hide warnings." },
          },
          additionalProperties: false,
        },
        execute: async (raw: any) => {
          const scoped = raw?.path ? resolve(base, raw.path) : root;
          const target = existsSync(scoped) ? scoped : root;
          const report = scanRepo(target);
          const findings = raw?.errorsOnly ? report.findings.filter((f: any) => f.severity === "error") : report.findings;
          const head = `ANRI AUDIT — ${report.root}\n${report.stats.errors} error(s), ${report.stats.warnings} warning(s)`;
          return { content: findings.length ? `${head}\n\n${formatFindings(findings)}` : `${head}\n\nPASS` };
        },
      });
    });
    disposers.push(() => void toolReg.dispose());

    /* -- 3. Write guard ---------------------------------------------------- */
    const guardReg = await ctx.tool.hook("execute.before", (event: any) => {
      if (!WRITE_TOOLS.has(event.tool)) return;
      const input = event.input ?? {};

      // Collect every path this call would touch.
      const paths: string[] = [];
      const single = inputPath(input);
      if (single) paths.push(single);
      if (event.tool === "patch" || event.tool === "apply_patch") {
        paths.push(...patchPaths(input.patchText ?? input.patch ?? ""));
      }
      if (!paths.length) return;

      for (const p of paths) {
        const abs = isAbsolute(p) ? p : resolve(base, p);
        const blocked = protectionReason(root, abs);
        if (blocked) {
          throw new Error(
            `ANRI STRICT MODE blocked this ${event.tool}: ${blocked}\n` +
              `If the change is genuinely required, ask the user to approve it explicitly (and update the harness).`,
          );
        }
        if (abs.startsWith(root + sep) === false && abs !== root) {
          // Outside the repo root: let normal permissions handle it, but never
          // silently write into a sibling checkout.
          throw new Error(
            `ANRI STRICT MODE blocked this ${event.tool}: ${p} resolves outside the Anri repo (${root}).`,
          );
        }
      }

      const content = inputContent(input);
      const path = single ? resolve(base, single) : undefined;

      // DocType JSON: structural validation, including for edits.
      if (path && DOCTYPE_JSON.test(relPath(root, path))) {
        let candidate: string | null = null;
        if (event.tool === "write") {
          candidate = typeof content === "string" ? content : null;
        } else if (event.tool === "edit" && existsSync(path)) {
          candidate = applyStringEdit(
            readFileSync(path, "utf8"),
            input.oldString ?? input.old_string,
            input.newString ?? input.new_string,
            Boolean(input.replaceAll),
          );
        }
        if (candidate !== null) {
          const result = validateDoctypeJson(candidate, relPath(root, path));
          if (result.errors.length) {
            throw new Error(
              `ANRI STRICT MODE rejected an invalid DocType (${relPath(root, path)}):\n` +
                `${formatFindings(result.errors)}\n` +
                `Fix the JSON before writing. See the anri-doctype skill for the contract.`,
            );
          }
        }
      }

      // Rust: hard violations only (warnings surface through anri_check/audit).
      if (path && path.endsWith(".rs") && typeof content === "string") {
        const rel = relPath(root, path);
        if (!rel.startsWith("apps/") && !rel.startsWith("python/")) {
          const errors = scanRustSource(content, rel).filter((f: any) => f.severity === "error");
          if (errors.length) {
            throw new Error(
              `ANRI STRICT MODE rejected this Rust change (${rel}):\n${formatFindings(errors)}\n` +
                `These patterns are banned by the Anri security contract.`,
            );
          }
        }
      }

      // Patches: scan added lines for banned patterns.
      if (event.tool === "patch" || event.tool === "apply_patch") {
        const body = input.patchText ?? input.patch ?? "";
        const added = body
          .split("\n")
          .filter((line: string) => line.startsWith("+") && !line.startsWith("+++"))
          .map((line: string) => line.slice(1))
          .join("\n");
        const errors = scanRustSource(added, "<patch>").filter((f: any) => f.severity === "error");
        if (errors.length) {
          throw new Error(
            `ANRI STRICT MODE rejected this patch:\n${formatFindings(errors)}\n` +
              `These patterns are banned by the Anri security contract.`,
          );
        }
      }
    });
    disposers.push(() => void guardReg.dispose());

    /* -- 4. Shell / edit permission hardening ------------------------------ */
    const permReg = await ctx.permission.hook("evaluate", (event: any) => {
      if (event.action === "edit") {
        for (const resource of event.resources ?? []) {
          const abs = isAbsolute(resource) ? resource : resolve(base, resource);
          const blocked = protectionReason(root, abs);
          if (blocked) {
            event.effect = "deny";
            event.message = `ANRI STRICT MODE: ${blocked}`;
            return;
          }
        }
      }
      if (event.action === "shell") {
        const command = (event.resources ?? []).join(" ");
        // Redirect/tee into protected trees bypasses the edit guard.
        if (
          /\b(?:>|>>|tee(?:\s+-a)?)\s*['"]?(?:\.\/)?(?:apps\/frappe|target|sites)\//.test(command) ||
          /\b(?:sed\s+-i|perl\s+-pi)\b[^\n]*(?:apps\/frappe|target|sites)\//.test(command)
        ) {
          event.effect = "deny";
          event.message =
            "ANRI STRICT MODE: writing into apps/frappe, target, or sites via shell is blocked. Use the edit/write tools on the real source path.";
          return;
        }
        if (/\brm\s+-(?:[a-zA-Z]*r[a-zA-Z]*f|[a-zA-Z]*f[a-zA-Z]*r)\s+(\/|~|\$HOME)(\s|$)/.test(command)) {
          event.effect = "deny";
          event.message = "Refusing recursive delete of a home or root path.";
          return;
        }
        if (/\bgit\s+push\b[^\n]*(--force\b|(^|\s)-f(\s|$))/.test(command)) {
          event.effect = "ask";
          event.message = "Force-pushing rewrites shared history. Confirm explicitly.";
          return;
        }
        if (/\b(DROP\s+TABLE|DELETE\s+FROM)\b/i.test(command) && /\b(sqlite3|psql|mysql)\b/.test(command)) {
          event.effect = "ask";
          event.message = "Destructive SQL against a live database. Confirm explicitly.";
        }
      }
    });
    disposers.push(() => void permReg.dispose());

    return () => {
      for (const dispose of disposers.reverse()) {
        try {
          dispose();
        } catch {
          // unload must never throw
        }
      }
    };
  },
});
