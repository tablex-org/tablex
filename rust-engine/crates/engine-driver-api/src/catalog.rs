//! Text rows and errors shared by UI-free catalog and replication readers.

/// Why a catalog or replication read could not be completed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadError {
    /// The account the connection logs in as may not read the catalog (the server's own words).
    Denied(String),
    /// The query failed for another reason (the server's own words).
    Failed(String),
    /// A row did not have the shape the query asks for.
    Malformed(String),
}

impl ReadError {
    /// Sorts a server's message: a refusal of the privilege to read is `Denied`.
    pub fn from_server(message: String) -> Self {
        let lower = message.to_ascii_lowercase();
        if lower.contains("permission denied") || lower.contains("command denied") || lower.contains("access denied") || lower.contains("insufficient privilege") {
            Self::Denied(message)
        } else {
            Self::Failed(message)
        }
    }
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Denied(message) | Self::Failed(message) | Self::Malformed(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for ReadError {}

/// One row of text per row of the result, `None` for NULL.
pub type TextRows = Vec<Vec<Option<String>>>;
