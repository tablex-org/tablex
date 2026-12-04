//! "Reset Saved Passwords…": the way out when the master key of the saved passwords is gone or
//! does not match (see `engine_connect::secret_store`). One confirmation, then the secrets table
//! of the app database is emptied off the UI thread. Connections, history, settings and every
//! other table are not touched.

use super::*;
use crate::credentials::CredentialError;

/// What the confirmation says. The names are the same as the error texts use.
pub(super) const RESET_WARNING: &str = "All saved connection passwords, SSH passwords and key \
    passphrases, and the AI API key are removed from tablex (the items older versions kept in the \
    system credential store included), and you have to enter them again. \
    Your connections, query history and settings are kept. This cannot be undone.";

/// Said when a reset or a move of the key is asked while one runs.
pub(super) const KEY_BEING_MOVED: &str = "The key of the saved passwords is being moved. Try again in a moment.";

impl AppRoot {
    /// Asks once; on confirmation resets the saved passwords.
    pub(super) fn confirm_reset_saved_passwords(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // With the master password on, a reset also removes the vault: the "forgot it" warning says so.
        if self.vault_status() != crate::credentials::VaultStatus::Off {
            self.confirm_forgot_master_password(window, cx);
            return;
        }
        let root = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let root = root.clone();
            dialog
                .title(t!("app_text.reset_saved_passwords"))
                .child(RESET_WARNING)
                .button_props(gpui_component::dialog::DialogButtonProps::default().ok_text(t!("app_text.reset")))
                .confirm()
                .on_ok(move |_, window, cx| {
                    let _ = root.update(cx, |this, cx| this.reset_saved_passwords(window, cx));
                    true
                })
        });
    }

    /// Empties the secrets table (the OS may be asked for the new master key: not on the UI
    /// thread) and says how it went.
    pub(super) fn reset_saved_passwords(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A move of the key and a reset both rewrite what the key opens: never at the same time.
        if self.connection_ui.key_home.changing {
            window.push_notification(KEY_BEING_MOVED, cx);
            return;
        }
        self.connection_ui.key_home.changing = true;
        let store = self.connection_ui.credentials.clone();
        let job = cx
            .background_executor()
            .spawn(async move { smol::unblock(move || store.reset()).await });
        cx.spawn_in(window, async move |this, cx| {
            let result = job.await;
            let _ = this.update_in(cx, |this, window, cx| this.saved_passwords_reset(result, window, cx));
        })
        .detach();
    }

    fn saved_passwords_reset(
        &mut self,
        result: Result<Vec<String>, CredentialError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.connection_ui.key_home.changing = false;
        // A reset that finds the master password on removes it with the passwords.
        self.vault_state_changed(cx);
        match result {
            Ok(leftovers) if leftovers.is_empty() => {
                self.sidebar.notice = Some(t!("app_text.saved_passwords_were_reset_enter_the").into());
                window.push_notification(t!("app_text.saved_passwords_were_reset_enter_the"), cx);
            }
            // The table is reset; items of an earlier version that the OS would not let go are said.
            Ok(leftovers) => {
                let message = t!("app_text.saved_passwords_were_reset_but_older", p1 = leftovers.len(), p2 = crate::platform::CREDENTIAL_STORE_LABEL, p3 = leftovers.join("; ")).into_owned();
                self.report_warning(Area::App, None, &message);
                self.sidebar.notice = Some(message.clone());
                window.push_notification(message, cx);
            }
            Err(error) => {
                let message = t!("app_text.could_not_reset_the_saved_passwords", error = error).into_owned();
                self.report_error(Area::App, None, message.clone());
                self.sidebar.notice = Some(message.clone());
                window.push_notification(message, cx);
            }
        }
        cx.notify();
    }
}
