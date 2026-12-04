## Drivers and tools

PostgreSQL is 0.1.7, MySQL and MariaDB are 0.1.5, Redis is 0.1.3, MongoDB is 0.2.7 and tablex-mcp is 0.1.13, and **Oracle** is new. The other database drivers are unchanged. Update them in **Driver Manager → Updates**.

## What's new

- **MySQL and MariaDB: a session time zone.** The drivers take the session time zone a connection sets in tablex 0.1.16 (**Advanced** tab) and run `SET time_zone` on every connection they open. An older driver refuses a connection that sets one.
- **Oracle driver.** A new driver for Oracle Database 12.2 to 23ai, installed from **Driver Manager**, with no Oracle Client to install. It connects with a service name, a SID or an Easy Connect string, with TLS (a CA file or an Oracle wallet) and as SYSDBA or SYSOPER. It lists schemas, tables, views, materialized views, sequences, functions, procedures, packages, triggers and types; reads table DDL from `DBMS_METADATA`; pages results; runs `;` and `/` scripts and PL/SQL blocks; edits rows by key or `ROWID`; and cancels a running statement. Each statement is committed unless you start a transaction with `SET TRANSACTION` or `SAVEPOINT`. It needs tablex 0.1.16.
- **PostgreSQL lists partitions apart from tables.** The navigator can leave the partitions of a partitioned table out of the **Tables** folder, so tablex 0.1.16 shows them in the **Partitions** folder under their parent table (see v0.1.16). The leaving out is done by the server query, so a long list of tables still fills each page. Older drivers ignore the request and keep listing partitions in **Tables**; older versions of tablex show them there as before.
- **Redis gets a Slowlog and Pub/Sub.** The driver can now read the server's slowlog together with its threshold and size, reset it, and hold a subscription to channels and patterns on a connection of its own, so the key browser and the console are never held up. tablex 0.1.16 uses them for **Redis Slowlog…** and **Redis Pub/Sub…**; older versions of tablex are not affected. In the console, `SUBSCRIBE` and `PSUBSCRIBE` now answer "use the Pub/Sub panel" instead of only saying they are not allowed.
- **PostgreSQL works with CockroachDB and YugabyteDB.** The driver takes the hints tablex 0.1.16 sends for a connection made from the **CockroachDB** or **YugabyteDB** choice: it reads whether a transaction is open the way CockroachDB answers it, and leaves out what those servers do not have (trigger definitions on CockroachDB, generated columns on YugabyteDB). Tables of a server that leaves `relispartition` empty are listed again (all of them were hidden on CockroachDB).
- **tablex-mcp 0.1.13 is on npm.** `npx -y @tablex/mcp-server` runs it, as well as installing it in **Driver Manager → Updates**; the last release was on GitHub only. It is the same signed binary.
- **tablex-mcp and the master password.** While the master password is on in tablex, tablex-mcp says the saved passwords are locked and that it can use them only once the master password is turned off (**Settings → Security**), instead of reporting that they cannot be read.

## Fixes

- **MongoDB:** the sidebar no longer shows an error when a list of databases or collections is read while a database or collection is being created or dropped (it said the connection changed during the request). The list is read again instead.
