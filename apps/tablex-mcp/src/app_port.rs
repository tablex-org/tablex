//! The MCP server's channel to the running tablex app: `open_table` and `execute_and_show` of the
//! tool layer go through [`AppChannel`] to the socket in the app data dir (see
//! `engine_connect::app_channel`). It decides nothing; the layer's access rules ran before a
//! request gets here, and the app's own rules run when it gets there.

use engine_agent::{AgentError, AppShow};
use engine_connect::app_channel::{AppClient, ClientError, Reply, Request};

use crate::app_launch::{AppOpener, OpenError};
use crate::approver::Caller;

/// [`AppShow`] over the app's socket.
pub struct AppChannel {
    /// `None`: this platform has no data directory, so no socket path.
    client: Option<AppClient>,
    /// Starts the app when a request finds it closed (see [`crate::app_launch`]).
    opener: AppOpener,
}

impl AppChannel {
    /// The socket in the app data dir (`TABLEX_DATA_DIR` moves it). The app is opened when it is
    /// closed.
    pub fn at_default_location() -> Self {
        Self {
            client: AppClient::at_default_location(),
            opener: AppOpener::system(),
        }
    }

    /// A channel to another socket (tests); it never opens the app.
    pub fn at(client: AppClient) -> Self {
        Self {
            client: Some(client),
            opener: AppOpener::none(),
        }
    }

    /// Opens the app with `opener` when it is closed.
    #[must_use]
    pub fn with_opener(mut self, opener: AppOpener) -> Self {
        self.opener = opener;
        self
    }

    fn send(&self, request: &Request) -> Result<Reply, AgentError> {
        let client = self.client.as_ref().ok_or_else(|| {
            AgentError::AppUnavailable(
                "this platform has no data directory, so there is no channel to tablex".into(),
            )
        })?;
        let sent = match client.send(request) {
            // Closed: open it (once, waiting for its channel) and send again. Nothing else
            // restarts an app.
            Err(ClientError::NotRunning) => match self.opener.reach(client, &Caller::current_cancelled) {
                Ok(_) => client.send(request),
                Err(OpenError::Unreachable(error)) => Err(error),
                Err(OpenError::Cancelled) => return Err(AgentError::Cancelled),
                Err(error) => return Err(AgentError::AppUnavailable(error.to_string())),
            },
            other => other,
        };
        sent.map_err(|error| match error {
            ClientError::Refused(reason) => {
                AgentError::AppRefused(format!("tablex could not do it: {reason}"))
            }
            other => AgentError::AppUnavailable(other.to_string()),
        })
    }
}

impl AppShow for AppChannel {
    fn open_object(
        &self,
        connection_id: &str,
        database: &str,
        schema: Option<&str>,
        object: &str,
    ) -> Result<(), AgentError> {
        self.send(&Request::OpenObject {
            connection_id: connection_id.to_owned(),
            database: Some(database.to_owned()),
            schema: schema.map(str::to_owned),
            object: object.to_owned(),
            nonce: String::new(),
            mac: String::new(),
        })
        .map(drop)
    }

    fn show_query(
        &self,
        connection_id: &str,
        database: Option<&str>,
        text: &str,
        run: bool,
    ) -> Result<Option<String>, AgentError> {
        self.send(&Request::ShowQuery {
            connection_id: connection_id.to_owned(),
            database: database.map(str::to_owned),
            text: text.to_owned(),
            run,
            nonce: String::new(),
            mac: String::new(),
        })
        .map(|reply| reply.not_run)
    }
}
