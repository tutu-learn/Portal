---
name: Anri DocType contract
description: Use when adding or changing persistent state in Anri — creating a table, DocType JSON, doctype fixture, fields, permissions, child tables, or registering a DocType in a Rust app. Enforces the AI_CONTEXT hard rule that every table is a DocType.
---

# Anri DocType contract

Every persistent table in Anri is a **registered DocType**. Raw SQL-only tables
are rejected, because Desk CRUD, permissions, metadata, naming, and the split-DB
router all key off DocType metadata.

## Where the files live

```
<app-crate>/
├── Cargo.toml
└── src/
    ├── lib.rs                     # RustApp::doctypes() registers fixtures
    └── doctypes/
        └── <module_snake>/
            ├── <doctype_table>.json
            └── ...
```

- In-repo app: `rust_apps/<app>/src/doctypes/<module>/`.
- External app crate: `<crate>/src/doctypes/<module>/`.
- Framework-owned example: `crates/kiff_logger/src/doctypes/kiff_logger/`.
- `module` groups DocTypes in Desk; use the app's display module name
  (`"Audit Ready"`, `"Kiff Logger"`).

## Non-negotiable shape

```json
{
  "name": "Audit Finding",
  "doctype": "DocType",
  "module": "Audit Ready",
  "istable": 0,
  "issingle": 0,
  "is_submittable": 0,
  "track_changes": 1,
  "autoname": "field:finding_key",
  "fields": [
    {
      "fieldname": "finding_key",
      "fieldtype": "Data",
      "label": "Finding Key",
      "reqd": 1,
      "unique": 1,
      "in_list_view": 1
    },
    {
      "fieldname": "server",
      "fieldtype": "Link",
      "label": "Server",
      "options": "Infrastructure Server",
      "reqd": 1
    },
    {
      "fieldname": "severity",
      "fieldtype": "Select",
      "label": "Severity",
      "options": "critical\nhigh\nmedium\nlow",
      "default": "medium",
      "reqd": 1
    },
    {
      "fieldname": "details",
      "fieldtype": "Long Text",
      "label": "Details"
    },
    {
      "fieldname": "resolved",
      "fieldtype": "Check",
      "label": "Resolved",
      "default": "0"
    }
  ],
  "permissions": [
    {
      "role": "System Manager",
      "read": 1,
      "write": 1,
      "create": 1,
      "delete": 1
    },
    {
      "role": "Audit Viewer",
      "read": 1,
      "write": 0,
      "create": 0,
      "delete": 0
    }
  ]
}
```

### Rules the validator enforces

1. `doctype` is exactly `"DocType"`.
2. `name` is a non-empty string.
3. Filename is `name.toLowerCase().replace(/\s+/g, "_") + ".json"`.
   `"Audit Finding"` → `audit_finding.json` → table `audit_finding`.
4. `fields` is non-empty; every field has a `fieldname` and `fieldtype`.
5. Fieldnames are unique and snake_case (`^[a-z][a-z0-9_]*$`).
6. `Table` / `Table MultiSelect` fields have `options` = child DocType.
7. `Link` fields have `options` = target DocType.
8. Non-child DocTypes have a non-empty `permissions` array with roles.
9. `All` / `Guest` may not have write/create/delete.
10. No secret-looking writable `Data` field: use `*_hash` + `read_only`, or
    fieldtype `Password`.

Warnings worth fixing: missing `module`, no `System Manager` row, no
`autoname` (then inserts must set `name` explicitly), submittable without
`track_changes`, `Guest` read.

### Field-type selection

| Need | fieldtype |
|---|---|
| Short text / identifier | `Data` |
| Markdown / long text | `Text`, `Long Text`, `Small Text` |
| Whole number | `Int` |
| Decimal / money | `Float`, `Currency` |
| Boolean | `Check` (`"1"`/`"0"`) |
| Single date / timestamp | `Date`, `Datetime`, `Time` |
| Enum | `Select` with `\n`-separated `options` |
| Reference | `Link` + `options` |
| Child rows | `Table` + `options` |
| Encrypted secret | `Password` |
| Uploaded file | `Attach`, `Attach Image` |

Secrets: prefer storing only a hash in a `Data` field named `*_hash` with
`read_only: 1, hidden: 1`; never a plaintext `token`/`password`/`api_key`.

## Registration

Add the fixture in the app's `RustApp` impl — the DocType will not sync without
it:

```rust
fn doctypes(&self) -> Vec<DoctypeFixture> {
    vec![
        DoctypeFixture::new(
            "Audit Ready",                       // module
            "Audit Finding",                     // DocType name
            include_str!("doctypes/audit_ready/audit_finding.json"),
        ),
    ]
}
```

For external apps the path is relative to the file containing `include_str!`.
`DoctypeFixture::new(module, name, json)` fills `app` from `RustApp::name()`.

## Identity and upserts

- Every row needs a unique non-empty `name`. Desk addresses rows by it.
- Natural key present → `"autoname": "field:<fieldname>"` or explicit `name` in
  the insert.
- Composite key → put the composite (or a UUID) in `name`; keep the natural key
  in real fields.
- Do not rely on table PK/UNIQUE constraints: `doctype_sync` may have created
  the table first without them. Use `SELECT` → `UPDATE`/`INSERT`, or add
  equivalent unique indexes in `ensure_tables`.
- Migrations must be idempotent:
  `orm::doctype_sync::add_column_if_missing(...)`.

## Split-DB domains

Default is `Core` (`site.db`). If the table family belongs elsewhere, update
`DbDomain::for_table` (`crates/orm/src/domain.rs`) and add a routing test. A
DocType can also opt in with `"db_domain": "<name>"`. Quote table names in raw
SQL so routing works.

## Workflow

1. Read `documents/AI_CONTEXT.md` and the nearest existing DocType in the same
   app.
2. Decide: top-level DocType (permissions), child table (`istable: 1`), or single
   (`issingle: 1`).
3. Write the JSON with the exact filename.
4. Add the field(s) the code will read/write. No speculative fields.
5. Register the fixture.
6. If you also add a migration, make it idempotent and domain-aware.
7. Add a test that inserts a row and reads it back through the ORM.
8. Run `anri_check` and `cargo test -p <crate>`.

## Tests

At minimum:

- JSON parses and `anri_check` has no errors.
- Insert a row with an explicit `name`, read it via `get_doc`, assert fields.
- A permission test: an unauthorized user is denied; the intended role is
  allowed.

## Anti-patterns

- `CREATE TABLE` in a handler or migration without a DocType.
- A DocType JSON that is never `include_str!`-registered.
- Field names not matching columns (silent data loss).
- `permissions: []` or `All` write.
- Storing a raw bearer token or password in a `Data` field.
- Using `name` as a display label only and letting duplicates in.
