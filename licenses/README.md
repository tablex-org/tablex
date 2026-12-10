# Third-party licences

tablex is licensed under Apache-2.0 (releases up to 0.1.18: AGPL-3.0-only). The libraries it is built with keep their own licences; this
folder lists the ones its drivers bundle.

## Drivers

Every driver is tablex code and is released under Apache-2.0, like the app (drivers up to 0.1.18 were AGPL-3.0-only). Each one is built
with the client library of its database, which keeps its own licence:

| Driver | Client library it bundles | Licence of that library |
| --- | --- | --- |
| PostgreSQL | `tokio-postgres` | MIT OR Apache-2.0 |
| MySQL, MariaDB | `mysql_async` | MIT OR Apache-2.0 |
| SQLite | `rusqlite`, SQLite | MIT; SQLite is in the public domain |
| MongoDB | `mongodb` | Apache-2.0 |
| Redis | `redis` | BSD-3-Clause |
| DuckDB | `duckdb`, DuckDB | MIT |
| SQL Server | `tiberius` (vendored in `rust-engine/vendor/tiberius`, changed) | MIT OR Apache-2.0 |
| ClickHouse | none (HTTP with `ureq`) | MIT OR Apache-2.0 |
| IBM Db2 | `engine-drda` (our own clean-room DRDA client, `rust-engine/crates/engine-drda`; no IBM client libraries) | Apache-2.0 (the project's own) |
| Oracle | `oracledb` (Oracle's own pure-Rust client, vendored in `rust-engine/vendor/oracledb`, changed; no Oracle Client libraries) | UPL-1.0 OR Apache-2.0 |
| Firebird | `rsfbclient`, `rsfbclient-core`, `rsfbclient-rust` (the pure-Rust Firebird client, vendored in `rust-engine/vendor`, changed; no `fbclient` library), and what it brings in (`encoding-next` MIT, with its `encoding-next-index-*` tables CC0-1.0; `num_enum` BSD-3-Clause OR MIT OR Apache-2.0; `lru-cache` MIT OR Apache-2.0) | MIT |

## Vendored code

| Crate | Where | Licence | Change |
| --- | --- | --- | --- |
| `tiberius` 0.13.0 | `rust-engine/vendor/tiberius` | MIT OR Apache-2.0 | see its `PATCHES.md` |
| `oracledb` 26.0.0-beta.6 | `rust-engine/vendor/oracledb` | UPL-1.0 OR Apache-2.0 | see its `PATCHES.md` |
| `rsfbclient` 0.30.0, `rsfbclient-core` 0.30.0, `rsfbclient-rust` 0.30.0 | `rust-engine/vendor/rsfbclient`, `rust-engine/vendor/rsfbclient-core`, `rust-engine/vendor/rsfbclient-rust` | MIT | see `rust-engine/vendor/rsfbclient/PATCHES.md` |
| `gpui-pre-macros` 0.3.15 | `vendor/gpui-pre-macros` | Apache-2.0 | proc macros (build time only); test teardown changed, see its `PATCHES.md` |
