//! Signed requests to a Google REST API: the token in its header, renewed once on a 401. Nothing else is sent twice.

use crate::auth::{SignInError, Token, TokenSource};
use crate::http::{Call, Failure, Http, Reply};
use serde_json::Value;
use std::time::Duration;

/// A reply that is read whole (not a result stream).
pub const MAX_REPLY: usize = 64 * 1024 * 1024;

/// Why a request got no successful reply.
#[derive(Debug)]
pub enum SendError {
    /// The sign-in was refused: a whole sentence.
    SignIn(String),
    Transport(Failure),
    /// The server said no. `body` is its JSON (null when it sent none), with the token it may quote back masked.
    Rejected { status: u16, body: Value },
}

pub struct Client {
    http: Http,
    /// `None`: the emulator, which gets no `Authorization`.
    tokens: Option<TokenSource>,
}

impl Client {
    /// `name` is the driver's, for the user agent and the request threads.
    pub fn new(name: &'static str, tokens: Option<TokenSource>) -> Self {
        Self { http: Http::new(name), tokens }
    }

    /// Whether requests carry a token.
    pub fn signs_in(&self) -> bool {
        self.tokens.is_some()
    }

    /// Gets the token a request will carry, so that a caller can be cancelled here, where nothing of its request has left.
    pub fn sign_in(&self, cancelled: &dyn Fn() -> bool) -> Result<(), SendError> {
        self.token(cancelled).map(drop)
    }

    fn token(&self, cancelled: &dyn Fn() -> bool) -> Result<Option<Token>, SendError> {
        let Some(tokens) = &self.tokens else {
            return Ok(None);
        };
        tokens.token(&self.http, cancelled).map(Some).map_err(|error| match error {
            SignInError::Refused(sentence) => SendError::SignIn(sentence),
            // Nothing of the request itself has left yet.
            SignInError::Transport(Failure::Cancelled { .. }) => SendError::Transport(Failure::Cancelled { sent: false }),
            SignInError::Transport(failure) => SendError::Transport(Failure::NotSent(format!("the sign-in server: {failure}"))),
        })
    }

    /// Sends a request and returns its reply if the server accepted it.
    pub fn send(
        &self,
        method: &'static str,
        url: &str,
        body: Option<&Value>,
        idle: Duration,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Reply, SendError> {
        let body = body.map(|body| body.to_string().into_bytes());
        let mut renewed = false;
        loop {
            let token = self.token(cancelled)?;
            let bearer = token.as_ref().map(|token| format!("Bearer {}", token.value));
            let mut headers: Vec<(&'static str, &str)> = Vec::new();
            if body.is_some() {
                headers.push(("content-type", "application/json"));
            }
            if let Some(bearer) = &bearer {
                headers.push(("authorization", bearer));
            }
            if let Some(project) = self.tokens.as_ref().and_then(|tokens| tokens.credentials.quota_project.as_deref()) {
                headers.push(("x-goog-user-project", project));
            }
            let call = Call { method, url, headers: &headers, body: body.clone(), idle };
            let mut reply = self.http.send(call, cancelled).map_err(SendError::Transport)?;
            if (200..300).contains(&reply.status) {
                return Ok(reply);
            }
            if reply.status == 401 && !renewed {
                if let (Some(tokens), Some(token)) = (&self.tokens, &token) {
                    tokens.rejected(token.generation, cancelled);
                    renewed = true;
                    continue;
                }
            }
            let bytes = reply.read_all(MAX_REPLY, cancelled).map_err(SendError::Transport)?;
            let mut text = String::from_utf8_lossy(&bytes).into_owned();
            // A proxy or the server may quote the request back.
            if let Some(token) = &token {
                if text.contains(token.value.as_ref()) {
                    text = text.replace(token.value.as_ref(), "***");
                }
            }
            let body = serde_json::from_str(&text).unwrap_or(Value::Null);
            return Err(SendError::Rejected { status: reply.status, body });
        }
    }
}
