//! What the Google Cloud drivers share (no Google SDK): the sign-in, REST requests with a cancel, and the rules of an
//! address's `endpoint` and `credentials`.

mod auth;
mod client;
mod config;
mod http;
#[cfg(test)]
mod signin_tests;
#[cfg(any(test, feature = "testing"))]
pub mod testing;

pub use auth::{load, Credentials, TokenSource, GOOGLE_TOKEN_URI};
pub use client::{Client, SendError, MAX_REPLY};
pub use config::{endpoint_of, is_google, is_loopback, secure_url, sign_in, Env, SignIn};
pub use http::{join_workers, shutdown_flag, track, Failure, Reply, POLL};

/// 32 hex digits nobody else has, for a request id or a job id.
pub fn unique_id() -> String {
    let mut bytes = [0_u8; 16];
    // Without the system's randomness TLS would not work either; the time still tells two calls apart.
    if ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes).is_err() {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        bytes = now.as_nanos().to_le_bytes();
    }
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
