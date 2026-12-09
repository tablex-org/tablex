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
