//! Ends a call whose server never reacts to its cancel, for the drivers whose client blocks a thread.
//!
//! A server that went away with nothing closed (a VPN that dropped, a laptop that slept) answers neither the statement nor
//! its cancel. The call would then hold the connection for ever, so the connection is given up after [`CANCEL_GRACE`].

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long a server may take to stop a cancelled call.
pub const CANCEL_GRACE: Duration = Duration::from_secs(10);

/// The calls of one connection, counted: up as a call takes the wire and again as it lets go, so odd while one runs and
/// another number for every call.
#[derive(Clone, Default)]
pub struct Calls(Arc<AtomicU64>);

/// A call that is on the wire, until it is dropped.
pub struct Running(Calls);

impl Drop for Running {
    fn drop(&mut self) {
        self.0 .0.fetch_add(1, Ordering::SeqCst);
    }
}

impl Calls {
    /// Marks a call as on the wire. Only for the holder of the connection's lock: one call runs at a time.
    #[must_use]
    pub fn start(&self) -> Running {
        self.0.fetch_add(1, Ordering::SeqCst);
        Running(self.clone())
    }

    /// Runs `abort` when the call that is on the wire now is still there after `grace`. Does not block; nothing happens when
    /// no call runs. Call it before the cancel is sent: sending may itself wait for the server.
    pub fn abort_if_stuck(&self, grace: Duration, abort: impl FnOnce() + Send + 'static) {
        let calls = self.clone();
        let seen = calls.0.load(Ordering::SeqCst);
        if seen.is_multiple_of(2) {
            return;
        }
        // Without the thread the cancel is still sent; only the last resort is missing.
        let _ = std::thread::Builder::new().name("tablex-cancel-grace".into()).spawn(move || {
            let until = Instant::now() + grace;
            while calls.0.load(Ordering::SeqCst) == seen {
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    abort();
                    return;
                }
                std::thread::sleep(left.min(Duration::from_millis(100)));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{channel, RecvTimeoutError};

    #[test]
    fn a_call_that_outlives_its_cancel_is_aborted() {
        let calls = Calls::default();
        let _running = calls.start();
        let (sender, aborted) = channel();
        calls.abort_if_stuck(Duration::from_millis(5), move || sender.send(()).unwrap());
        aborted.recv_timeout(Duration::from_secs(10)).expect("aborted");
    }

    #[test]
    fn a_call_that_ended_and_the_one_after_it_are_left_alone() {
        let calls = Calls::default();
        let (sender, aborted) = channel::<()>();
        // Nothing runs: `abort` is dropped at once.
        let none = sender.clone();
        calls.abort_if_stuck(Duration::ZERO, move || none.send(()).unwrap());
        let first = calls.start();
        calls.abort_if_stuck(Duration::from_secs(5), move || sender.send(()).unwrap());
        drop(first);
        let _second = calls.start();
        assert_eq!(aborted.recv_timeout(Duration::from_secs(10)), Err(RecvTimeoutError::Disconnected));
    }
}
