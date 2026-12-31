# Adding a database

What to go through when a new `ConnectionKind` gets its driver. The compiler finds only part of it: a `match` without a
wildcard stops the build, but `kind == ...`, `matches!(...)` and lists silently leave the new kind out. For each point
below either support it or write next to the code why it does not apply.

Start from the last database that was added. These places had to know Cloud Spanner:

    git grep -il spanner -- . ':!rust-engine/crates/dbengine-spanner' ':!fixtures' ':!release-notes'

## Rules

- Ask the kind in a `match` that names every kind, not with `_ =>` or a new `matches!` list.
- Put a rule used in several places in one helper.
- A feature that differs per database has a test over `ConnectionKind::ALL` that states what each kind gets.

## Driver and engine (`rust-engine/`)

- [ ] The driver crate, in the workspace, passing the conformance suite (`engine-driver-conformance`)
- [ ] `engine-connect`: the kind and its saved name, the address (parse, build, hide secrets, copy without secrets), sign-in, tunnel, import of a URL
- [ ] `engine-agent`: which statements read, change or are dangerous, hidden blanks and comments included; schema, DDL, dependencies, processes, statistics, generated code
- [ ] A lost connection during a write is reported as not confirmed and is not run again
- [ ] The server going away, in three ways: it closes the connection, it stops listening, it stops answering. Add the kind to `engine-driver-conformance/tests/cut.rs` and run it. Every call ends by itself or within 10 seconds of a cancel (`engine_driver_kit::calls` for a client that blocks a thread)

## App (`apps/tablex-gpui/`)

- [ ] New Connection: picker entry and category, icon (`assets.rs`, `assets/icons/PROVENANCE.md`), form fields, TLS and tunnel tabs, URL
- [ ] Navigator: the tree, its icons and its right-click menus (create, rename, drop, templates, generate SQL)
- [ ] Table tab: filter, database sort, paging, value types, time zones
- [ ] Results grid, right-click on one cell, one row, several rows and a cell block: Set NULL, Bulk Edit, Generate Value, Clone, Delete, Copy as SQL, Export, Sort. Items that can never work are not shown; items that cannot work now are disabled. Decided in `src/app/results/row_gate.rs` (`kind_rows`, `kind_inserts_with_sql`). The submenus follow it too: Copy As, Export, Generate Value, Sort
- [ ] Customize Menu lists only what a menu of this database can have: `src/app/menu_custom.rs` (`menu_can_have`)
- [ ] The editor a connection opens: `editor_family` in `src/app/editor_target.rs`
- [ ] Results grid, buttons under the grid and the keyboard: the same answers as the menu
- [ ] Column header menu, cell details, related rows, foreign keys
- [ ] Editing: key columns, generated and computed columns, NULL, the preview of affected rows, Commit and Rollback
- [ ] Editor: completion, statement splitting, comments and quotes, parameters, EXPLAIN, transactions
- [ ] Run SQL file, run on several connections, tasks
- [ ] Import, export, data transfer in both directions, schema compare, data compare, mock data, find data
- [ ] Structure editor, table statistics, diagrams, data dictionary, query builder
- [ ] A lost connection is recognised from the driver's own words (`src/sessions.rs`, with the messages `cut.rs` printed added to its test), so the next use reconnects, a read runs again by itself, a write does not, and the error is a readable sentence with the raw text in Details
- [ ] Dashboard, process list, accounts and privileges
- [ ] Assistant: mentions, tools, approvals
- [ ] Read-only and production connections refuse every change
- [ ] Text in English, Vietnamese and Chinese

## tablex-mcp

- [ ] Its tools on the new kind, `apps/tablex-mcp/README.md`, the server instructions

## Release

- [ ] Upgrade fixtures: a saved connection, its tabs and its driver entry (`fixtures/compat/README.md`)
- [ ] `.github/workflows/release-drivers.yml`, the scripts in `rust-engine/scripts`, `scripts/driver_manifest.py`, `scripts/size-budget.json`, `licenses/`
- [ ] `README.md`, `README.zh-CN.md`, release notes for the app and the driver
- [ ] Website: the search list with its picture, the descriptions, the docs (databases table, connection section, URL table)

## Before it ships

- [ ] Live tests against a real server or its emulator, on macOS, Linux and Windows. The release notes say what was tested with an emulator only
- [ ] The connection form, the tree, a table tab and the right-click menus looked at in the light and dark themes
