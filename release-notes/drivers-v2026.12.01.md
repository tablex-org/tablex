## Drivers and tools

tablex-mcp is 0.1.11. The database drivers are unchanged. Install and update it in **Driver Manager → Updates**.

## What's new

- **tablex-mcp 0.1.11**
  - **Changes run without a question on a `read_write` connection.** An insert, an update or delete with a filter, additive DDL (`CREATE`, `ALTER … ADD`), a script through `execute_batch` and a transaction now run as soon as the agent sends them, so an agent in a background session, or one whose client cannot show questions, is no longer refused. The audit log records them as "not asked". Dangerous changes are still put to you first, a production connection is still never changed, and changes to your saved connections still ask.
  - **Functions, procedures and triggers.** A PostgreSQL function or procedure in `plpgsql` (or `sql`) can be created, so a migration with an `updated_at` trigger runs through the agent. MySQL and MariaDB routines and triggers with a `BEGIN … END` body run as one statement. The body is checked like any other statement: one that drops, truncates, grants or changes the server makes the whole statement dangerous, and one that reads files, runs programs, loads native code or builds SQL at run time is refused.
  - **Opens tablex when it has to ask.** When a question has to go to the tablex app (a client that cannot ask, or **Approve agent changes only in the tablex app**) and the app is closed, tablex-mcp opens it and asks there. `open_table` and `execute_and_show` open it too.
  - **Ask before every change** (`ai.ask_every_change` in the settings file; a switch in Settings → AI from tablex 0.1.15) brings back a question for every change. It is on for anyone who turned on **Approve agent changes only in the tablex app**.

## Fixes

- Server administration statements (`SHUTDOWN`, `KILL`, `PURGE`, `FLUSH`, `INSTALL PLUGIN`, replication commands, `CREATE EXTENSION`, `CREATE ROLE`/`USER`, and anything tablex-mcp does not recognise) are dangerous, so they are always put to you.
- PostgreSQL `LOAD`, MySQL `CREATE FUNCTION … SONAME`, and `SET GLOBAL`/`SET PERSIST` inside a routine are refused.
- Writes to system tables (`pg_catalog`, `mysql`, `sys`, `performance_schema`, `information_schema`) and tables on the `FEDERATED` or `CONNECT` engines are dangerous.
