## Drivers and tools

SQL Server is 0.1.2 and tablex-mcp is 0.1.12. The other database drivers are unchanged. Update them in **Driver Manager → Updates**.

## What's new

- **SQL Server names its CLR columns.** A `geometry` or `geography` column is reported under that name, and any other CLR user-defined type as `udt:<name>` (for example `udt:hierarchyid`), instead of a bare `udt`. tablex 0.1.15 uses it to offer the Map view on `geometry` and `geography` columns; older versions show the same values as before. A user type with a spatial-looking name (a CLR type called `point`) is not mistaken for a spatial one.

## Fixes

- **tablex-mcp:** a password, user name or database name with `%` reaches the server as typed. Before, a `%` followed by two hex digits was decoded on the way, so `a%41b` connected as `aAb`. This covers the connections agents open and the ones `add_connection` saves.
