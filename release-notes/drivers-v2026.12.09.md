    Changes since drivers-v2026.12.08:
    - AI Assistant / MCP (tablex-mcp 0.1.15):
        - Fixed SQLite and DuckDB connections of a Git project failing to open on Windows
    - Databases:
        - MongoDB 0.2.9: Showed a find's first page without waiting for a full-scan count
        - MongoDB 0.2.9: Fixed every MongoDB connection waiting while one built a wide result page
        - Other drivers: Unchanged; install and update them in Driver Manager
