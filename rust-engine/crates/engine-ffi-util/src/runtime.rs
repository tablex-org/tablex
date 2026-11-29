//! The tokio runtime of a driver library.
//!
//! One multi-thread runtime drives a driver's connection I/O. It is created on first use and
//! stopped by `dbengine_shutdown` with its worker threads joined (bounded): the host may unload the
//! library afterwards, and a thread left running driver code in an unmapped image crashes the
//! process (an access violation on Windows). A later call, or the next `init`, builds a fresh
//! runtime, so shutdown -> init in the same loaded image works.

use std::future::Future;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;
use tokio::runtime::{Builder, Handle, Runtime};
use tokio::task::JoinHandle;

/// How long [`DriverRuntime::stop`] waits for the worker threads to end.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// A driver's runtime: a `static` slot that [`stop`](Self::stop) empties.
pub struct DriverRuntime {
    slot: Mutex<Option<Runtime>>,
    thread_name: &'static str,
    workers: usize,
}

impl DriverRuntime {
    pub const fn new(thread_name: &'static str, workers: usize) -> Self {
        Self {
            slot: Mutex::new(None),
            thread_name,
            workers,
        }
    }

    /// A handle to the runtime, building it if there is none.
    pub fn try_handle(&self) -> Result<Handle, String> {
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.is_none() {
            let runtime = Builder::new_multi_thread()
                .enable_all()
                .worker_threads(self.workers)
                .thread_name(self.thread_name)
                .build()
                .map_err(|error| format!("failed to create the driver runtime: {error}"))?;
            *slot = Some(runtime);
        }
        Ok(slot.as_ref().expect("the runtime was just built").handle().clone())
    }

    /// A handle to the runtime if there is one now; unlike [`try_handle`](Self::try_handle) it never
    /// builds one. After [`stop`](Self::stop) it is `None`: work that only cleans up (dropping a
    /// connection) must not start a runtime, and its threads, for that.
    pub fn running(&self) -> Option<Handle> {
        self.slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|runtime| runtime.handle().clone())
    }

    /// [`try_handle`](Self::try_handle); a runtime that cannot start panics (callers run under the
    /// FFI guard, which turns a panic into an error reply).
    pub fn handle(&self) -> Handle {
        self.try_handle().unwrap_or_else(|error| panic!("{error}"))
    }

    /// Runs `future` to completion on the calling thread, with the runtime driving the tasks it
    /// spawns.
    pub fn block_on<F: Future>(&self, future: F) -> F::Output {
        self.handle().block_on(future)
    }

    pub fn spawn<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.handle().spawn(future)
    }

    /// Stops the runtime and waits (bounded) for its threads; tasks still pending are dropped. Every
    /// connection is already closed when a driver calls this.
    pub fn stop(&self) {
        let runtime = self.slot.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(runtime) = runtime {
            runtime.shutdown_timeout(SHUTDOWN_GRACE);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn stop_joins_the_workers_and_a_later_call_builds_a_new_runtime() {
        static RUNTIME: DriverRuntime = DriverRuntime::new("driver-runtime-test", 2);
        assert_eq!(RUNTIME.block_on(async { 1 }), 1);
        let worker = RUNTIME.block_on(async {
            tokio::spawn(async { std::thread::current().name().map(str::to_owned) })
                .await
                .unwrap()
        });
        assert_eq!(worker.as_deref(), Some("driver-runtime-test"));
        RUNTIME.stop();
        assert!(RUNTIME.running().is_none(), "a stopped runtime is not built again by a look");
        RUNTIME.stop(); // stopping twice is harmless
        assert_eq!(RUNTIME.block_on(async { 2 }), 2);
        RUNTIME.stop();
    }

    /// A call blocked on the network when the runtime stops ends (with an error or a panic the FFI
    /// guard turns into one), not hangs.
    #[test]
    fn stop_ends_a_call_that_is_blocked_on_the_network() {
        static RUNTIME: DriverRuntime = DriverRuntime::new("driver-runtime-inflight", 2);
        // A server that accepts and never answers.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let caller = std::thread::spawn(move || {
            let outcome = std::panic::catch_unwind(|| {
                RUNTIME.block_on(async move {
                    use tokio::io::AsyncReadExt;
                    let mut stream = tokio::net::TcpStream::connect(address).await?;
                    started_tx.send(()).ok();
                    let mut byte = [0u8; 1];
                    stream.read(&mut byte).await
                })
            });
            done_tx.send(outcome.is_err() || matches!(outcome, Ok(Err(_)))).ok();
        });
        let (_peer, _) = listener.accept().unwrap();
        started_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let started = std::time::Instant::now();
        RUNTIME.stop();
        assert!(started.elapsed() < Duration::from_secs(5), "stop is bounded");
        let ended_with_error = done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the blocked call ends once the runtime stopped");
        assert!(ended_with_error, "the call failed instead of returning data");
        caller.join().unwrap();
        // A later call works on a fresh runtime.
        assert_eq!(RUNTIME.block_on(async { 3 }), 3);
        RUNTIME.stop();
    }
}
