## Drivers and tools

New patch versions: PostgreSQL 0.1.6, MySQL 0.1.4, MariaDB 0.1.4, ClickHouse 0.1.5, SQL Server 0.1.1, Redis 0.1.2, MongoDB 0.2.6 and DuckDB 0.1.1. tablex-mcp is 0.1.10. SQLite is unchanged. Install and update them in **Driver Manager → Updates**.

## What's new

- **A whole schema in a few requests** for PostgreSQL, MySQL, MariaDB and ClickHouse: the columns, keys, indexes and foreign keys of every table and view, paged. tablex 0.1.14 uses it for a faster Schema Compare; older versions keep reading each table on its own.
- **tablex-mcp 0.1.10**
  - Resources for the databases of a connection (`tablex://<id>/databases`) and the columns, keys and indexes of one table (`tablex://<id>/<database>/<table>/schema`).
  - Every tool carries the MCP annotations (read-only, destructive, idempotent, open world), so a client can tell a read from a change before it asks you.
  - Its token file keeps working on a disk that does not allow tightening folder permissions, when the folder is yours and nobody else can write in it.

## Fixes

- **MySQL, MariaDB, SQL Server, Redis and MongoDB** stop their worker threads when tablex unloads them, so updating a driver on Windows no longer risks a crash later.
- **MongoDB:** a cancel made just before the driver is unloaded still reaches the server.
- **DuckDB:** each open file starts 4 threads for remote reads instead of up to 4 for every CPU core.
