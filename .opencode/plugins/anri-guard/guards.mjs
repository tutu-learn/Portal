// Anri strict-mode guards.
//
// Pure ESM, no dependencies. Imported by the OpenCode plugin (`index.ts`)
// and by the standalone CLI (`scripts/anri-check.mjs`), so the checks the
// model sees are exactly the checks CI sees.

import { existsSync, readFileSync, readdirSync, statSync } from "node:fs";
import { basename, dirname, join, relative, resolve, sep } from "node:path";

/* ---------------------------------------------------------------------------
 * Repo detection
 * ------------------------------------------------------------------------- */

const ANRI_MARKERS = [
  "crates/anri", // framework facade
  "rust_apps/core", // app SDK
  "documents/AI_CONTEXT.md",
];

export function findAnriRoot(startDir) {
  let dir = resolve(startDir || ".");
  for (;;) {
    for (const marker of ANRI_MARKERS) {
      if (existsSync(join(dir, marker))) return dir;
    }
    // Anri_runtime publisher repo has no facade, but has this layout.
    if (existsSync(join(dir, "apps/frappe/frappe")) && existsSync(join(dir, "Cargo.toml"))) {
      return dir;
    }
    const parent = dirname(dir);
    if (parent === dir) return null;
    dir = parent;
  }
}

export function isAnriRepo(dir) {
  return findAnriRoot(dir) !== null;
}

/* ---------------------------------------------------------------------------
 * Strict-mode preamble injected into every model request
 * ------------------------------------------------------------------------- */

export const STRICT_PREAMBLE = `ANRI STRICT MODE — enforced by the anri-guard plugin. Non-negotiable:

1. PERSISTENCE = DOCTYPE. Every table you add must have a DocType JSON (doctype:"DocType") under <crate>/src/doctypes/<module>/, a DoctypeFixture registered in the app's RustApp::doctypes(), a unique non-empty \`name\` on every row, and permissions. No raw SQL-only tables.
2. AUTHZ ON EVERY BOUNDARY. Every HTTP handler and API method authenticates the caller and calls has_permission(..., "read"|"write"|"create"|"delete") before returning or mutating a document. Deny by default; never trust body-supplied \`owner\`, \`docstatus\`, or role.
3. SQL SAFETY. Bind every value. Validate every identifier with the ORM helpers (\`validate_doctype\`, \`validate_column_name\`). Never build SQL with format!/concat from request data. Quote identifiers with double quotes (split-DB routing depends on it).
4. SECRETS. Never persist plaintext secrets. Store hashes (argon2/sha256) or Password fields. Never put tokens, passwords, keys, or session ids in logs, errors, DocType Data fields, or client responses.
5. NO STUBS. \`todo!\`, \`unimplemented!\`, \`dbg!\`, placeholder handlers, and "returns fake success" code are rejected. If something cannot be finished, say so instead of shipping a stub.
6. PROTECTED PATHS. Never edit apps/frappe/** (upstream), target/**, sites/**, site_config.json, *.db, *.pem, *.key, or .env*. Ask before editing python/frappe/** or crates/orm/**, crates/permissions/**, crates/python-bridge/** (security-critical).
7. VERIFY BEFORE DONE. Run: \`cargo fmt --all\`, \`cargo check -p <crate>\`, \`cargo clippy -p <crate> -- -D warnings\` (if available), the relevant \`cargo test\`, and the \`anri_check\` tool. Report exact results. Never claim a check passed if you did not run it.
8. FRAMEWORK FIRST. Read documents/AI_CONTEXT.md, docs/multi-db-approach.md, and the nearest existing implementation before writing. Match the existing crate layout, naming, error types, and test style.

If a rule blocks you, stop and explain the conflict. Do not work around the guard.`;

/* ---------------------------------------------------------------------------
 * Protected paths
 * ------------------------------------------------------------------------- */

const PROTECTED_DIRS = [
  ["apps/frappe", "upstream Frappe clone — never edit; patch the shim or runtime instead"],
  ["target", "build output"],
  [".git", "git internals"],
  ["sites", "live tenant data and site secrets"],
];

const PROTECTED_FILES = [
  [/(^|\/)site_config\.json$/, "site_config.json holds the Fernet/secret keys"],
  [/(^|\/)\.env(\..*)?$/, "environment files may contain secrets"],
  [/\.(db|sqlite|sqlite3)$/, "database files are live tenant state"],
  [/\.(pem|key|p12|pfx)$/, "private key material"],
  [/(^|\/)Cargo\.lock$/, "Cargo.lock is generated — use cargo, not hand edits"],
  [/(^|\/)runtime\.log$/, "runtime logs are generated"],
];

export function protectionReason(root, absPath) {
  const rel = relative(root, absPath).split(sep).join("/");
  if (rel.startsWith("..")) return null; // outside the repo; leave to permissions
  for (const [prefix, why] of PROTECTED_DIRS) {
    if (rel === prefix || rel.startsWith(prefix + "/")) {
      return `${rel} is protected: ${why}.`;
    }
  }
  for (const [re, why] of PROTECTED_FILES) {
    if (re.test(rel)) return `${rel} is protected: ${why}.`;
  }
  return null;
}

/* ---------------------------------------------------------------------------
 * DocType validation
 * ------------------------------------------------------------------------- */

const FIELDNAME_RE = /^[a-z][a-z0-9_]*$/;
const SECRETISH_RE =
  /(^|_)(password|passwd|secret|token|api_?key|private_?key|client_?secret|access_?key)(_|$)/i;
const HASH_SUFFIX_RE = /(_hash|_digest|_sha256|_fingerprint)$/i;

/** "Kiff Logger Token" -> "kiff_logger_token" (the ORM table name). */
export function deriveTableName(doctypeName) {
  return String(doctypeName || "")
    .toLowerCase()
    .replace(/\s+/g, "_")
    .replace(/[^a-z0-9_]/g, "");
}

function finding(severity, rule, message, file, line) {
  return { severity, rule, message, file, line };
}

/**
 * Validate one DocType JSON document.
 * Returns { errors, warnings, doc } — errors block a write; warnings are reported.
 */
export function validateDoctypeJson(raw, filePath) {
  const errors = [];
  const warnings = [];
  let doc;
  try {
    doc = JSON.parse(raw);
  } catch (e) {
    return {
      errors: [finding("error", "doctype.json", `invalid JSON: ${e.message}`, filePath)],
      warnings,
      doc: null,
    };
  }

  if (doc === null || typeof doc !== "object" || Array.isArray(doc)) {
    return {
      errors: [finding("error", "doctype.shape", "DocType JSON must be an object", filePath)],
      warnings,
      doc: null,
    };
  }

  if (doc.doctype !== "DocType") {
    errors.push(
      finding("error", "doctype.kind", `"doctype" must be "DocType", got ${JSON.stringify(doc.doctype)}`, filePath),
    );
  }

  if (typeof doc.name !== "string" || doc.name.trim() === "") {
    errors.push(finding("error", "doctype.name", 'missing required string "name"', filePath));
  } else {
    const expected = deriveTableName(doc.name) + ".json";
    const actual = basename(filePath);
    if (expected !== actual) {
      warnings.push(
        finding(
          "warn",
          "doctype.filename",
          `filename does not match the DocType Name: expected ${expected} for "${doc.name}" (table: ${deriveTableName(doc.name)})`,
          filePath,
        ),
      );
    }
    if (doc.name !== doc.name.trim()) {
      warnings.push(finding("warn", "doctype.name-space", "name has leading/trailing whitespace", filePath));
    }
  }

  if (typeof doc.module !== "string" || doc.module.trim() === "") {
    warnings.push(finding("warn", "doctype.module", 'missing "module" — Desk grouping will be wrong', filePath));
  }

  const isChild = doc.istable === 1 || doc.istable === true;
  const isSingle = doc.issingle === 1 || doc.issingle === true;

  if (!Array.isArray(doc.fields) || doc.fields.length === 0) {
    errors.push(
      finding("error", "doctype.fields", '"fields" must be a non-empty array', filePath),
    );
  } else {
    const seen = new Map();
    doc.fields.forEach((field, index) => {
      const where = `fields[${index}]`;
      if (!field || typeof field !== "object") {
        errors.push(finding("error", "doctype.field", `${where} must be an object`, filePath));
        return;
      }
      const fieldname = field.fieldname;
      if (typeof fieldname !== "string" || fieldname === "") {
        errors.push(finding("error", "doctype.fieldname", `${where} has no fieldname`, filePath));
        return;
      }
      if (seen.has(fieldname)) {
        errors.push(
          finding(
            "error",
            "doctype.fieldname-dup",
            `duplicate fieldname "${fieldname}" (also at fields[${seen.get(fieldname)}])`,
            filePath,
          ),
        );
      }
      seen.set(fieldname, index);
      if (!FIELDNAME_RE.test(fieldname)) {
        warnings.push(
          finding(
            "warn",
            "doctype.fieldname-format",
            `fieldname "${fieldname}" should be snake_case (^[a-z][a-z0-9_]*$)`,
            filePath,
          ),
        );
      }
      if (typeof field.fieldtype !== "string" || field.fieldtype === "") {
        errors.push(finding("error", "doctype.fieldtype", `${where} ("${fieldname}") has no fieldtype`, filePath));
      }
      if (field.fieldtype === "Table" || field.fieldtype === "Table MultiSelect") {
        if (typeof field.options !== "string" || field.options === "") {
          errors.push(
            finding("error", "doctype.table-options", `${where} ("${fieldname}") Table field needs "options" = child DocType`, filePath),
          );
        }
      }
      if (field.fieldtype === "Link" && (typeof field.options !== "string" || field.options === "")) {
        errors.push(
          finding("error", "doctype.link-options", `${where} ("${fieldname}") Link field needs "options"`, filePath),
        );
      }
      if (
        SECRETISH_RE.test(fieldname) &&
        field.fieldtype === "Data" &&
        !field.read_only &&
        !HASH_SUFFIX_RE.test(fieldname) &&
        !/(_name|_label|_description|_kind|_type|_url|_id|_at|_by|_count)$/i.test(fieldname)
      ) {
        warnings.push(
          finding(
            "warn",
            "doctype.secret-field",
            `"${fieldname}" looks secret but is a writable Data field — store a hash (name it *_hash) or use fieldtype Password`,
            filePath,
          ),
        );
      }
    });
  }

  if (!isChild) {
    if (!Array.isArray(doc.permissions) || doc.permissions.length === 0) {
      errors.push(
        finding("error", "doctype.permissions", '"permissions" must be non-empty for a non-child DocType', filePath),
      );
    } else {
      doc.permissions.forEach((perm, index) => {
        if (!perm || typeof perm !== "object" || typeof perm.role !== "string" || perm.role === "") {
          errors.push(finding("error", "doctype.perm-role", `permissions[${index}] has no role`, filePath));
          return;
        }
        const broad = perm.role === "All" || perm.role === "Guest";
        if (broad && (perm.write || perm.create || perm.delete)) {
          errors.push(
            finding(
              "error",
              "doctype.perm-broad-write",
              `permissions[${index}] grants write/create/delete to "${perm.role}" — deny by default`,
              filePath,
            ),
          );
        }
        if (perm.role === "Guest" && perm.read) {
          warnings.push(
            finding("warn", "doctype.perm-guest-read", "Guest read permission on this DocType — confirm it is public", filePath),
          );
        }
      });
      const hasManager = doc.permissions.some((p) =>
        ["System Manager", "Administrator"].includes(p && p.role),
      );
      if (!hasManager) {
        warnings.push(
          finding("warn", "doctype.perm-manager", 'no "System Manager" permission row — admins may be locked out', filePath),
        );
      }
    }

    if (!isSingle && !doc.autoname) {
      warnings.push(
        finding(
          "warn",
          "doctype.autoname",
          'no "autoname" — inserts must set `name` explicitly (AI_CONTEXT hard rule)',
          filePath,
        ),
      );
    }
    if (doc.is_submittable && !doc.track_changes) {
      warnings.push(
        finding("warn", "doctype.track-changes", "submittable DocType without track_changes — no audit trail", filePath),
      );
    }
  }

  return { errors, warnings, doc };
}

/* ---------------------------------------------------------------------------
 * Rust source scan
 * ------------------------------------------------------------------------- */

function isOrmCore(rel) {
  return (
    rel.startsWith("crates/orm/src/") ||
    rel === "crates/python-bridge/src/db.rs" ||
    rel.startsWith("crates/sql-translator/src/") ||
    rel.startsWith("crates/orm/src/migrations")
  );
}

const HARD_RULES = [
  {
    re: /\btodo!\(/,
    rule: "rust.todo",
    message: "todo!() is forbidden in strict mode — implement it or report the blocker",
  },
  {
    re: /\bunimplemented!\(/,
    rule: "rust.unimplemented",
    message: "unimplemented!() is forbidden in strict mode",
  },
  { re: /\bdbg!\(/, rule: "rust.dbg", message: "dbg!() must not be committed" },
  {
    re: /CorsLayer::permissive\(\)/,
    rule: "security.cors",
    message: "CorsLayer::permissive() is a known vulnerability (M12) — use an explicit origin allow-list",
  },
];

const SOFT_RULES = [
  {
    re: /\.unwrap\(\)/,
    rule: "rust.unwrap",
    message: "unwrap() in server code — propagate with ? or map to RuntimeError",
    paths: (rel) => /(^|\/)(handlers?|methods?|routes?)(\/|\.rs$)/.test(rel) || rel.startsWith("rust_apps/"),
  },
  {
    re: /\.expect\(/,
    rule: "rust.expect",
    message: "expect() in server code — prefer a typed error",
    paths: (rel) => /(^|\/)(handlers?|methods?|routes?)(\/|\.rs$)/.test(rel) || rel.startsWith("rust_apps/"),
  },
  {
    re: /\bunsafe\s*\{/,
    rule: "rust.unsafe",
    message: "unsafe block — needs a // SAFETY: justification",
  },
  {
    re: /std::process::Command|Command::new\(/,
    rule: "security.command",
    message: "process execution — allow-list the binary and arguments, never interpolate request data",
  },
  {
    re: /(password|secret|api[_-]?key|access[_-]?token|client[_-]?secret)\s*(?::\s*&(?:'static\s+)?str\s*)?=\s*"[^"]{6,}"/i,
    rule: "security.hardcoded-secret",
    message: "possible hardcoded credential literal",
  },
];

export function scanRustSource(text, relPath) {
  const findings = [];
  const lines = text.split(/\r?\n/);
  const sqlRe =
    /\b(format|format_args)!\s*\(\s*"[^"]*\b(SELECT\b[^"]*\bFROM\b|INSERT\s+INTO\b|UPDATE\b[^"]*\bSET\b|DELETE\s+FROM\b|DROP\s+TABLE\b|ALTER\s+TABLE\b)/i;

  lines.forEach((line, i) => {
    const trimmed = line.trim();
    if (trimmed.startsWith("//") || trimmed.startsWith("//!")) return;
    for (const rule of HARD_RULES) {
      if (rule.re.test(line)) {
        findings.push(finding("error", rule.rule, rule.message, relPath, i + 1));
      }
    }
    if (sqlRe.test(line) && !isOrmCore(relPath)) {
      findings.push(
        finding(
          "error",
          "security.sql-format",
          "SQL built with format!() outside the ORM — bind values and validate identifiers",
          relPath,
          i + 1,
        ),
      );
    }
    for (const rule of SOFT_RULES) {
      if (rule.paths && !rule.paths(relPath)) continue;
      if (rule.re.test(line)) {
        findings.push(finding("warn", rule.rule, rule.message, relPath, i + 1));
      }
    }
  });

  // allow the next line to suppress a soft finding via `// anri-allow: rule`
  return findings.filter((f) => {
    if (f.severity === "error") return true;
    const prev = lines[(f.line || 1) - 2] || "";
    return !prev.includes(`anri-allow: ${f.rule}`);
  });
}

/* ---------------------------------------------------------------------------
 * Repo scan
 * ------------------------------------------------------------------------- */

const SKIP_DIRS = new Set([
  "node_modules",
  ".git",
  "target",
  ".idea",
  "dist",
  "build",
  "__pycache__",
  ".venv",
  "logengine-data",
  "sites",
  "apps",
]);

function walk(dir, out, filter) {
  let entries;
  try {
    entries = readdirSync(dir, { withFileTypes: true });
  } catch {
    return;
  }
  for (const entry of entries) {
    if (entry.name.startsWith(".") && entry.name !== ".opencode") continue;
    if (SKIP_DIRS.has(entry.name)) continue;
    const full = join(dir, entry.name);
    if (entry.isDirectory()) {
      walk(full, out, filter);
    } else if (entry.isFile() && filter(full)) {
      out.push(full);
    }
  }
}

function nearestCrateRoot(root, absFile) {
  let dir = dirname(absFile);
  for (;;) {
    if (existsSync(join(dir, "Cargo.toml"))) return dir;
    if (dir === root || dir === dirname(dir)) return root;
    dir = dirname(dir);
  }
}

export function scanRepo(root, options = {}) {
  const doctypeFiles = [];
  const rustFiles = [];
  walk(root, doctypeFiles, (p) => /(^|\/)doctypes(\/.*)?\.json$/.test(p.replace(/\\/g, "/")) && /\.json$/.test(p));
  walk(root, rustFiles, (p) => p.endsWith(".rs"));

  const findings = [];
  const doctypes = [];

  for (const file of doctypeFiles) {
    const rel = relative(root, file).split(sep).join("/");
    const raw = readFileSync(file, "utf8");
    const result = validateDoctypeJson(raw, rel);
    findings.push(...result.errors, ...result.warnings);
    if (result.doc && !result.errors.length) {
      const crate = nearestCrateRoot(root, file);
      const crateRel = relative(crate, file).split(sep).join("/");
      // include_str! is relative to the .rs file, so accept the path as written
      // from src/ as well as from the crate root.
      const needles = new Set([crateRel, crateRel.replace(/^src\//, ""), basename(file)]);
      let registered = false;
      for (const rs of rustFiles) {
        if (!rs.startsWith(crate + sep)) continue;
        const body = readFileSync(rs, "utf8");
        for (const needle of needles) {
          if (body.includes(needle)) {
            registered = true;
            break;
          }
        }
        if (registered) break;
      }
      if (!registered) {
        findings.push(
          finding(
            "warn",
            "doctype.unregistered",
            `no include_str!("${crateRel}") found in this crate — the DocType will not sync unless registered in RustApp::doctypes()`,
            rel,
          ),
        );
      }
      doctypes.push({
        file: rel,
        name: result.doc.name,
        module: result.doc.module,
        table: deriveTableName(result.doc.name),
        child: result.doc.istable === 1 || result.doc.istable === true,
        single: result.doc.issingle === 1 || result.doc.issingle === true,
        registered,
      });
    }
  }

  for (const file of rustFiles) {
    const rel = relative(root, file).split(sep).join("/");
    if (rel.startsWith("apps/") || rel.startsWith("python/")) continue;
    const text = readFileSync(file, "utf8");
    findings.push(...scanRustSource(text, rel));
  }

  const errors = findings.filter((f) => f.severity === "error");
  const warnings = findings.filter((f) => f.severity === "warn");
  return {
    root,
    doctypes,
    findings,
    stats: {
      doctypeCount: doctypeFiles.length,
      rustFileCount: rustFiles.length,
      errors: errors.length,
      warnings: warnings.length,
    },
  };
}

export function formatReport(result, limit = 200) {
  const { root, doctypes, findings, stats } = result;
  const lines = [];
  lines.push(`ANRI CHECK — ${root}`);
  lines.push(
    `DocTypes ${stats.doctypeCount} · Rust files ${stats.rustFileCount} · errors ${stats.errors} · warnings ${stats.warnings}`,
  );
  if (doctypes.length) {
    lines.push("");
    lines.push("DocType registry:");
    for (const d of doctypes.slice(0, 60)) {
      lines.push(
        `  ${d.registered ? "ok " : "!! "} ${d.name} -> ${d.table}${d.child ? " (child)" : d.single ? " (single)" : ""}`,
      );
    }
    if (doctypes.length > 60) lines.push(`  … ${doctypes.length - 60} more`);
  }
  const shown = findings
    .slice()
    .sort((a, b) => (a.severity === b.severity ? 0 : a.severity === "error" ? -1 : 1))
    .slice(0, limit);
  if (shown.length) {
    lines.push("");
    for (const f of shown) {
      const loc = f.line ? `${f.file}:${f.line}` : f.file || "";
      lines.push(`${f.severity === "error" ? "ERROR" : "WARN "} [${f.rule}] ${loc} — ${f.message}`);
    }
    if (findings.length > shown.length) lines.push(`… ${findings.length - shown.length} more findings`);
  }
  if (!stats.errors && !stats.warnings) lines.push("\nPASS — no findings.");
  return lines.join("\n");
}

/* ---------------------------------------------------------------------------
 * Edit helpers
 * ------------------------------------------------------------------------- */

export function applyStringEdit(original, oldString, newString, replaceAll = false) {
  if (typeof oldString !== "string" || oldString === "") return null;
  if (!original.includes(oldString)) return null;
  return replaceAll ? original.split(oldString).join(newString) : original.replace(oldString, newString);
}

/** Return the paths touched by an apply_patch style patch body. */
export function patchPaths(patchText) {
  const out = [];
  const re = /^\*\*\*\s+(?:Update|Add|Delete) File:\s+(.+)$/gm;
  let m;
  while ((m = re.exec(patchText || ""))) out.push(m[1].trim());
  return out;
}
