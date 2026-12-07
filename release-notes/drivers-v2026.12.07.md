## Drivers and tools

IBM Db2 0.1.0 is new. PostgreSQL is 0.1.9, DuckDB is 0.1.3 and MongoDB is 0.2.8. The other database drivers and tablex-mcp (0.1.13) are unchanged. Install and update them in **Driver Manager**.

## What's new

- **IBM Db2** (Linux, Unix and Windows servers), for tablex 0.1.18. The driver talks to the server itself, so there is no IBM client or Java to install:
  - Sign in with a user and password. The password goes encrypted when the server offers it and in the clear otherwise; `security=encrypted` insists on encryption and `security=plain` sends it as typed. TLS (`tls=true`) checks the server's certificate, with `ca_cert` and `server_name` for a private certificate authority.
  - Schemas, tables, views, aliases, materialized query tables, functions, procedures, triggers and sequences are listed; a table's columns, keys, indexes and DDL are read from the catalog.
  - Rows are edited in the grid, a running statement can be cancelled, and `currentSchema` in the URL sets the schema unqualified names go to (a name in double quotes keeps its case).
  - Each statement is committed as it runs, unless the tab is in manual commit mode or a `BEGIN TRANSACTION` opened one. A run that stops on an error of its own (not the server's) is rolled back.

## Fixes

- **PostgreSQL, DuckDB and MongoDB:** an export to XLSX no longer fails on a text or JSON value longer than an XLSX cell holds (32,767 characters); the value is cut there.
