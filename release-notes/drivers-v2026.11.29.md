## Drivers and tools

tablex-mcp 0.1.9. Update it in **Driver Manager → Tools**, then restart your MCP client. The database drivers are unchanged.

## What's new

- **tablex-mcp on Windows** can ask the running tablex app to approve a change or to open a table or a query. Its token file is now private to your user.
- **Redis commands are an allowlist.** Only commands known to read, or to change data, run for an agent; every other command is refused at every access level.
- **Approve changes only in the app** (needs tablex 0.1.13). With **Settings → AI Assistant → Approve agent changes only in the tablex app** on, your client is never asked to approve; tablex asks you, and refuses the call when the app is not running.

## Fixes

- **tablex-mcp 0.1.9** refuses SQL that reads or writes files on the server or runs a program (SQLite `ATTACH` and `VACUUM INTO`, PostgreSQL `COPY` to or from a file or a program, and `file_fdw`: `CREATE EXTENSION file_fdw`, a server on it, a foreign table with a `filename` or `program` option), also inside a function body.
- A new connection added through MCP to an address that is already saved gets the production type and the lower agent access of the saved one.
- tablex-mcp keeps its data folder private to your user (macOS, Linux).
