//! What a panel does when its server does not answer: one watchdog per read (a timer task, no polling), the read cancelled through
//! the driver off the UI thread, and a message with Retry.

use std::time::Duration;

use gpui::{ElementId, Task};
use gpui_component::button::{Button, ButtonVariants};

use super::*;

/// How long a panel's read may take before it is given up on (the Server Dashboard's limit).
pub(super) const READ_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a describe of a table (Properties, the folders of a table, Generate Code, the source tab) may take. The driver's describe
/// cannot be cancelled by an operation id, so past this the call is given up on and its late answer dropped.
pub(super) const DESCRIBE_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a load of the sidebar tree may take before its node fails with a Retry.
pub(super) const LOAD_TIMEOUT: Duration = Duration::from_secs(30);

/// "Retry", beside the message of a read that was given up on.
pub(super) fn retry_button(id: impl Into<ElementId>, selector: &'static str) -> Button {
    Button::new(id).debug_selector(move || selector.into()).label(t!("common.retry")).compact().ghost()
}

/// Starts the watchdog of a read: `on_timeout` runs on the view when `after` has passed. Dropping the returned task (the read ended)
/// stops it.
pub(super) fn watchdog<V: 'static>(cx: &mut gpui::Context<V>, after: Duration, on_timeout: impl FnOnce(&mut V, &mut gpui::Context<V>) + 'static) -> Task<()> {
    cx.spawn(async move |this, cx| {
        cx.background_executor().timer(after).await;
        let _ = this.update(cx, on_timeout);
    })
}

/// What cancels a driver operation, kept by the view that waits for it (see `DriverQueryOperation`, which the worker owns).
/// Cancelling is a round trip to the server, so it runs on a worker thread; and the handle it holds is let go there too, since the
/// last owner of a driver handle stops the driver's runtime.
pub(super) struct OperationCancel {
    handle: Option<std::sync::Arc<engine_driver_host::DriverHandle>>,
    connection_id: u64,
    operation_id: OperationId,
}

impl OperationCancel {
    pub(super) fn of(operation: &super::drivers::DriverQueryOperation) -> Self {
        Self { handle: Some(std::sync::Arc::clone(&operation.handle)), connection_id: operation.connection_id, operation_id: operation.operation_id }
    }

    /// Cancels the operation off the UI thread. A driver without the capability, or an operation that already ended, is not an error.
    pub(super) fn cancel(self) {
        std::thread::spawn(move || {
            if let Some(handle) = &self.handle {
                let _ = handle.cancel_operation(self.connection_id, &engine_driver_api::CancelRequest { operation_id: self.operation_id });
            }
        });
    }
}

impl Drop for OperationCancel {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            std::thread::spawn(move || drop(handle));
        }
    }
}
