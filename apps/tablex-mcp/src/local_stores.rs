//! The user's own stores the server reads for `query_history`, `list_snippets` and `get_snippet`:
//! the app's query history (the `query_history` table of `tablex.db`, searched, never written) and
//! its `snippets.json`. Both are the app's files, in the app data dir; the layer decides which
//! connections' runs may be shown and scrubs what comes back.

use engine_agent::stores::{HistoryQuery, HistoryReader, HistoryRecord, SnippetReader, SnippetRecord};
use engine_agent::AgentError;
use engine_storage::history::{self, HistoryFilter, Scope, StatusFilter};
use std::path::PathBuf;

/// The query history of the app, read through `engine_storage::history::search`.
#[derive(Debug, Clone, Copy, Default)]
pub struct StoredHistory;

impl HistoryReader for StoredHistory {
    fn search(&self, query: &HistoryQuery) -> Result<Vec<HistoryRecord>, AgentError> {
        let filter = HistoryFilter {
            text: query.text.clone(),
            scopes: query
                .scopes
                .iter()
                .map(|scope| Scope { conn_uuid: scope.connection_id.clone(), databases: scope.databases.clone() })
                .collect(),
            kind: query.kind.clone(),
            since: query.since,
            until: query.until,
            status: match query.failed {
                None => StatusFilter::Any,
                Some(true) => StatusFilter::Failed,
                Some(false) => StatusFilter::Ok,
            },
        };
        let limit = u32::try_from(query.limit).unwrap_or(u32::MAX);
        let entries = history::search(&filter, None, limit)
            .map_err(|error| AgentError::driver("history.unreadable", format!("the query history cannot be read: {error}"), false))?;
        Ok(entries
            .into_iter()
            .map(|entry| HistoryRecord {
                failed: entry.failed(),
                connection_id: entry.conn_uuid,
                connection_name: entry.conn_name,
                database: entry.database,
                collection: entry.collection,
                statement: entry.filter,
                timestamp: entry.timestamp,
                error: entry.error,
                duration_ms: entry.duration_ms.and_then(|ms| u64::try_from(ms).ok()),
                result_count: entry.result_count,
                kind: entry.kind,
            })
            .collect())
    }
}

/// The user's `snippets.json` (a Git project's snippet folders are not read).
#[derive(Debug, Clone, Default)]
pub struct StoredSnippets {
    path: Option<PathBuf>,
}

impl StoredSnippets {
    /// The file in the app data dir, where the app writes it.
    pub fn in_app_data_dir() -> Self {
        Self { path: engine_connect::platform::app_data_dir().map(|dir| dir.join("snippets.json")) }
    }
}

impl SnippetReader for StoredSnippets {
    fn list(&self) -> Result<Vec<SnippetRecord>, AgentError> {
        let Some(path) = &self.path else {
            return Ok(Vec::new());
        };
        let snippets = engine_storage::snippets::load(path).map_err(|error| AgentError::driver("snippets.unreadable", error.to_string(), false))?;
        Ok(snippets.into_iter().map(|snippet| SnippetRecord { id: snippet.id, name: snippet.name, prefix: snippet.prefix, body: snippet.body }).collect())
    }
}
