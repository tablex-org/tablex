## Drivers and tools

PostgreSQL is 0.1.8, MySQL and MariaDB are 0.1.6, SQLite is 0.1.4 and DuckDB is 0.1.2. The other database drivers and tablex-mcp (0.1.13) are unchanged. Update them in **Driver Manager → Updates**.

## What's new

- **A new row's key comes back with Apply.** When tablex 0.1.17 applies the changes of a table's grid, it asks the driver which key the server gave each inserted row, and reads the new rows back by it so they stay where they were on the page:
  - MySQL and MariaDB report the auto-increment id, SQLite the rowid, PostgreSQL and DuckDB the key columns the insert left to the server (with `RETURNING`).
  - Only Apply asks for it. Other writes (scripts, imports, agents) run as before; MySQL and MariaDB still send the rows of a batch as one `INSERT`.
  - PostgreSQL leaves `RETURNING` out where it would fail or hide the row: a table you can insert into but not read, a table with an `INSTEAD` rule, and a table with row-level security. SQLite reports no rowid for an `INTEGER PRIMARY KEY DESC` key or a `WITHOUT ROWID` table. tablex then reads the page again.
  - With an earlier driver, tablex reads the page again after Apply, and a new row moves to where the table's order puts it.
- **Which columns the server fills.** MySQL, MariaDB and SQLite say which columns are auto-increment or generated when they list a table's columns, so **Clone as New Row** in tablex 0.1.17 works on their tables and leaves those columns to the server.
- **StarRocks and Apache Doris** (MySQL and MariaDB drivers), for the new choices in **New Connection** of tablex 0.1.17:
  - The table lists, properties and keys open although the servers lack parts of MySQL's catalog.
  - The key of an Apache Doris unique-key table is the key the grid edits by.
  - Apache Doris, which prepares almost no statements, gets its catalog reads and row edits as plain statements.
  - Edits are sent without `LIMIT 1`, which neither server takes.
  - Later pages of a read run without a read-only transaction, which neither server has.
- **Materialize and QuestDB** (PostgreSQL driver), for the new choices in **New Connection** of tablex 0.1.17: schemas, tables, views and their columns are read from `information_schema`, as these servers have only part of the PostgreSQL catalog (no keys, indexes or triggers are listed). On QuestDB a read is paged without wrapping it in a subquery.
- **MySQL servers without a catalog view.** On MySQL before 8.0.16 (no `information_schema.CHECK_CONSTRAINTS`) or before 8.0.13 (no `EXPRESSION` column in `STATISTICS`), a table's keys and indexes are listed without the check constraints or the functional key parts, instead of the whole list failing.

## Fixes

- **MySQL and MariaDB:** a `LOAD DATA LOCAL INFILE` statement no longer drops the connection when the server allows it (MariaDB does by default). The driver refuses to send a file from this computer, says so, and the session stays usable.
