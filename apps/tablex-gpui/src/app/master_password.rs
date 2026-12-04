//! The master password (see `engine_connect::vault`): Settings > Security turns it on, changes it
//! and turns it off; with it on tablex starts locked and the first saved secret that is needed
//! (a connect, an SSH tunnel, the AI key) opens the unlock modal. "Lock now" in the command palette
//! and the idle lock drop the key from memory; connections that are open stay open.
//!
//! Every operation that derives a key (Argon2id, a fifth of a second) runs off the UI thread. The
//! dialogs keep what was typed in masked inputs, empty them when done, and hand it to the store as
//! [`Secret`]s that wipe themselves; nothing here logs or stores a password.

use super::*;
use crate::credentials::{CredentialError, CredentialStore, VaultStatus};
use engine_connect::vault::{self, Strength};
use engine_net::Secret;
use gpui::{Entity, SharedString, Subscription, WeakEntity};
use gpui_component::dialog::DialogFooter;
use gpui_component::input::InputEvent;
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::IndexPath;
use std::cell::Cell;
use std::rc::Rc;

use super::tunnel_ui::RootCallback;

/// What waits for an unlock: what to do when it is given, and when it is refused.
type Waiter = (Option<RootCallback>, Option<RootCallback>);

/// What the app keeps about the master password between frames.
pub(super) struct VaultUi {
    /// Who is waiting for the unlock modal that is open (or about to open): what to do on an
    /// unlock, and on a cancel. One modal serves them all.
    waiting: Vec<Waiter>,
    unlock_open: bool,
    /// Bumped whenever the idle timer is (re)started: an older timer stops itself.
    timer: u64,
    /// The idle lock's clock (tests hold their own).
    pub(super) clock: Rc<dyn Fn() -> Instant>,
    select: Option<Entity<SelectState<Vec<SharedString>>>>,
    _select_subscription: Option<Subscription>,
}

#[cfg(test)]
impl VaultUi {
    pub(super) fn select_for_tests(&self) -> Option<Entity<SelectState<Vec<SharedString>>>> {
        self.select.clone()
    }
}

impl Default for VaultUi {
    fn default() -> Self {
        Self {
            waiting: Vec::new(),
            unlock_open: false,
            timer: 0,
            clock: Rc::new(Instant::now),
            select: None,
            _select_subscription: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PasswordAction {
    Unlock,
    Enable,
    Change,
    Disable,
}

impl PasswordAction {
    fn title(self) -> std::borrow::Cow<'static, str> {
        match self {
            Self::Unlock => t!("vault.unlock_title"),
            Self::Enable => t!("vault.enable_title"),
            Self::Change => t!("vault.change_title"),
            Self::Disable => t!("vault.disable_title"),
        }
    }

    fn body(self) -> String {
        match self {
            Self::Unlock => t!("vault.unlock_body").into_owned(),
            Self::Enable => t!("vault.enable_body").into_owned(),
            Self::Change => t!("vault.change_body").into_owned(),
            Self::Disable => t!("vault.disable_body", store = crate::platform::CREDENTIAL_STORE_LABEL).into_owned(),
        }
    }

    fn ok_label(self) -> std::borrow::Cow<'static, str> {
        match self {
            Self::Unlock => t!("vault.ok_unlock"),
            Self::Enable => t!("vault.ok_enable"),
            Self::Change => t!("vault.ok_change"),
            Self::Disable => t!("vault.ok_disable"),
        }
    }

    /// The field that holds the password the vault is opened with.
    fn asks_current(self) -> bool {
        !matches!(self, Self::Enable)
    }

    /// The fields of a new password (and its repeat).
    fn asks_new(self) -> bool {
        matches!(self, Self::Enable | Self::Change)
    }
}

fn run(
    store: &dyn CredentialStore,
    action: PasswordAction,
    current: &Secret,
    new: &Secret,
) -> Result<Vec<String>, CredentialError> {
    match action {
        PasswordAction::Unlock => store.vault_unlock(current.expose()).map(|()| Vec::new()),
        PasswordAction::Enable => store.vault_enable(new.expose()),
        PasswordAction::Change => store.vault_change(current.expose(), new.expose()).map(|()| Vec::new()),
        PasswordAction::Disable => store.vault_disable(current.expose()).map(|()| Vec::new()),
    }
}

/// The body of the password modal: its fields, the strength hint and the error.
struct PasswordDialog {
    root: WeakEntity<AppRoot>,
    action: PasswordAction,
    current: Entity<InputState>,
    new: Entity<InputState>,
    confirm: Entity<InputState>,
    error: Option<String>,
    busy: bool,
    /// Set once the modal is decided (done or cancelled): the other path stays quiet.
    decided: Rc<Cell<bool>>,
    on_done: RootCallback,
    _subscriptions: Vec<Subscription>,
}

impl PasswordDialog {
    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let read = |input: &Entity<InputState>, cx: &mut Context<Self>| Secret::new(input.read(cx).value().to_string());
        let (current, new, confirm) = (read(&self.current, cx), read(&self.new, cx), read(&self.confirm, cx));
        let invalid = if self.action.asks_current() && current.expose().is_empty() {
            Some(t!("vault.enter_password"))
        } else if self.action.asks_new() && vault::check_new_password(new.expose()).is_err() {
            Some(t!("vault.too_short"))
        } else if self.action.asks_new() && new.expose() != confirm.expose() {
            Some(t!("vault.mismatch"))
        } else {
            None
        };
        if let Some(message) = invalid {
            self.error = Some(message.into_owned());
            cx.notify();
            return;
        }
        let Ok(store) = self.root.read_with(cx, |root, _| root.connection_ui.credentials.clone()) else {
            return;
        };
        self.busy = true;
        self.error = None;
        cx.notify();
        let action = self.action;
        let job = cx
            .background_executor()
            .spawn(async move { smol::unblock(move || run(&*store, action, &current, &new)).await });
        cx.spawn_in(window, async move |this, cx| {
            let result = job.await;
            let _ = this.update_in(cx, |this, window, cx| this.finished(result, window, cx));
        })
        .detach();
    }

    fn clear(&self, window: &mut Window, cx: &mut Context<Self>) {
        for input in [&self.current, &self.new, &self.confirm] {
            input.update(cx, |state, cx| state.set_value("", window, cx));
        }
    }

    fn finished(&mut self, result: Result<Vec<String>, CredentialError>, window: &mut Window, cx: &mut Context<Self>) {
        self.busy = false;
        let action = self.action;
        // What the vault is now may differ from what it was even when the answer is an error (a
        // key copy that could not be removed): the page and the timer read it again.
        let on_done = self.on_done.clone();
        match result {
            Ok(leftovers) => {
                self.clear(window, cx);
                self.decided.set(true);
                window.close_dialog(cx);
                let _ = self.root.update(cx, |root, cx| {
                    root.vault_changed(action, &leftovers, window, cx);
                    on_done(root, cx);
                });
            }
            Err(error) => {
                self.error = Some(match error {
                    CredentialError::WrongPassword => t!("vault.wrong_password").into_owned(),
                    other => other.to_string(),
                });
                // The password was wrong or the work failed: the field is emptied, never kept.
                self.current.update(cx, |state, cx| state.set_value("", window, cx));
                let _ = self.root.update(cx, |root, cx| root.vault_state_changed(cx));
                cx.notify();
            }
        }
    }
}

impl Render for PasswordDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let field = |label: std::borrow::Cow<'static, str>, input: &Entity<InputState>, selector: &'static str| {
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(div().text_size(px(12.0)).text_color(theme::text_muted()).child(label))
                .child(div().debug_selector(move || selector.into()).child(Input::new(input).mask_toggle()))
        };
        let typed = self.new.read(cx).value().to_string();
        let strength = (self.action.asks_new() && !typed.is_empty()).then(|| vault::strength(&typed));
        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(div().text_size(px(13.0)).text_color(theme::text()).child(self.action.body()))
            .when(self.action.asks_current(), |this| {
                let label = if self.action == PasswordAction::Change { t!("vault.current") } else { t!("vault.password") };
                this.child(field(label, &self.current, "vault-current"))
            })
            .when(self.action.asks_new(), |this| {
                this.child(field(t!("vault.new"), &self.new, "vault-new"))
                    .child(field(t!("vault.confirm"), &self.confirm, "vault-confirm"))
            })
            .children(strength.map(|strength| {
                let (text, color) = match strength {
                    Strength::Weak => (t!("vault.strength_weak"), theme::danger()),
                    Strength::Fair => (t!("vault.strength_fair"), theme::text_muted()),
                    Strength::Strong => (t!("vault.strength_strong"), theme::text()),
                };
                div().debug_selector(|| "vault-strength".into()).text_size(px(12.0)).text_color(color).child(text)
            }))
            .children(self.error.clone().map(|error| {
                div().debug_selector(|| "vault-error".into()).text_size(px(12.0)).text_color(theme::danger()).child(error)
            }))
            .children(self.busy.then(|| {
                div().text_size(px(12.0)).text_color(theme::text_faint()).child(t!("vault.working"))
            }))
    }
}

impl AppRoot {
    pub(super) fn vault_status(&self) -> VaultStatus {
        self.connection_ui.credentials.vault_status()
    }

    /// Opens the password modal of `action`. `on_done` runs once the store accepted it, `on_cancel`
    /// when the user backed out (Escape or Cancel).
    pub(super) fn open_password_dialog(
        &mut self,
        action: PasswordAction,
        on_done: Option<RootCallback>,
        on_cancel: Option<RootCallback>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        #[cfg(test)]
        self.tunnel_ui.opened_dialogs.push(match action {
            PasswordAction::Unlock => "vault-unlock",
            PasswordAction::Enable => "vault-enable",
            PasswordAction::Change => "vault-change",
            PasswordAction::Disable => "vault-disable",
        });
        let root = cx.entity().downgrade();
        let decided = Rc::new(Cell::new(false));
        let on_done = on_done.unwrap_or_else(|| Rc::new(|_, _| {}));
        let on_cancel = on_cancel.unwrap_or_else(|| Rc::new(|_, _| {}));
        let view = cx.new(|cx| {
            let masked = |cx: &mut Context<PasswordDialog>, window: &mut Window| cx.new(|cx| InputState::new(window, cx).masked(true));
            let (current, new, confirm) = (masked(cx, window), masked(cx, window), masked(cx, window));
            // The strength hint follows what is typed.
            let subscriptions = vec![cx.subscribe_in(&new, window, |_, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            })];
            PasswordDialog {
                root,
                action,
                current,
                new,
                confirm,
                error: None,
                busy: false,
                decided: decided.clone(),
                on_done: on_done.clone(),
                _subscriptions: subscriptions,
            }
        });
        let first = {
            let dialog = view.read(cx);
            if action.asks_current() { dialog.current.clone() } else { dialog.new.clone() }
        };
        let root = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            let (enter_view, ok_view, forgot_root) = (view.clone(), view.clone(), root.clone());
            let cancel = {
                let (view, decided, root, on_cancel) = (view.clone(), decided.clone(), root.clone(), on_cancel.clone());
                Rc::new(move |window: &mut Window, cx: &mut gpui::App| {
                    if decided.replace(true) {
                        return;
                    }
                    view.update(cx, |this, cx| this.clear(window, cx));
                    let on_cancel = on_cancel.clone();
                    let _ = root.update(cx, |this, cx| on_cancel(this, cx));
                })
            };
            let mut footer = DialogFooter::new();
            if action == PasswordAction::Unlock {
                let (decided, on_cancel) = (decided.clone(), on_cancel.clone());
                footer = footer.child(
                    Button::new("vault-forgot")
                        .debug_selector(|| "vault-forgot".into())
                        .label(t!("vault.forgot"))
                        .compact()
                        .ghost()
                        .on_click(move |_, window, cx| {
                            // Forgetting ends this attempt like a cancel; the confirmation is its own dialog.
                            if !decided.replace(true) {
                                let on_cancel = on_cancel.clone();
                                let _ = forgot_root.update(cx, |this, cx| on_cancel(this, cx));
                            }
                            window.close_dialog(cx);
                            let _ = forgot_root.update(cx, |this, cx| this.confirm_forgot_master_password(window, cx));
                        }),
                );
            }
            footer = footer
                .child({
                    let cancel = cancel.clone();
                    Button::new("vault-cancel")
                        .debug_selector(|| "vault-cancel".into())
                        .label(t!("vault.cancel"))
                        .compact()
                        .on_click(move |_, window, cx| {
                            cancel(window, cx);
                            window.close_dialog(cx);
                        })
                })
                .child(
                    Button::new("vault-ok")
                        .debug_selector(|| "vault-ok".into())
                        .label(action.ok_label())
                        .compact()
                        .primary()
                        .on_click(move |_, window, cx| ok_view.update(cx, |this, cx| this.submit(window, cx))),
                );
            dialog
                .title(action.title())
                .w(px(460.0))
                .overlay_closable(false)
                .child(view.clone())
                // Enter submits; the modal closes when the store accepted (or on Cancel / Escape).
                .on_ok(move |_, window, cx| {
                    enter_view.update(cx, |this, cx| this.submit(window, cx));
                    false
                })
                .on_cancel({
                    let cancel = cancel.clone();
                    move |_, window, cx| {
                        cancel(window, cx);
                        true
                    }
                })
                .footer(footer)
        });
        // Opening a dialog moves the focus to it: the password field takes it back.
        first.update(cx, |state, cx| state.focus(window, cx));
    }

    /// A saved secret is needed and the vault is locked: asks for the password. `on_unlocked`
    /// continues what waited, `on_cancel` drops it. One modal serves every request that comes
    /// while it is open. `false` when there is no window to ask in (neither callback runs).
    pub(super) fn request_unlock(
        &mut self,
        on_unlocked: Option<RootCallback>,
        on_cancel: Option<RootCallback>,
        cx: &mut Context<Self>,
    ) -> bool {
        let vault = &mut self.connection_ui.vault;
        if vault.unlock_open {
            vault.waiting.push((on_unlocked, on_cancel));
            return true;
        }
        vault.unlock_open = true;
        vault.waiting.push((on_unlocked, on_cancel));
        let root = cx.entity().downgrade();
        let asked = self.with_ui_window(cx, move |window, cx| {
            let on_done: RootCallback = Rc::new(|this, cx| {
                for (done, _) in this.take_unlock_waiting() {
                    if let Some(done) = done {
                        done(this, cx);
                    }
                }
            });
            let on_cancel: RootCallback = Rc::new(|this, cx| {
                for (_, cancel) in this.take_unlock_waiting() {
                    if let Some(cancel) = cancel {
                        cancel(this, cx);
                    }
                }
            });
            let _ = root.update(cx, |this, cx| {
                this.open_password_dialog(PasswordAction::Unlock, Some(on_done), Some(on_cancel), window, cx)
            });
        });
        if !asked {
            self.connection_ui.vault.unlock_open = false;
            self.connection_ui.vault.waiting.clear();
        }
        asked
    }

    fn take_unlock_waiting(&mut self) -> Vec<Waiter> {
        self.connection_ui.vault.unlock_open = false;
        std::mem::take(&mut self.connection_ui.vault.waiting)
    }

    /// A connect is about to read saved secrets (the password, an SSH password or passphrase) and
    /// the vault is locked: asks for the master password first and then continues the attempt; a
    /// cancel leaves the vault locked and the connection disconnected. `false` when the connect
    /// needs no saved secret or the vault is not locked.
    pub(super) fn ask_unlock_for_attempt(
        &mut self,
        saved: &SavedConnection,
        uri_override: &Option<engine_connect::records::RuntimeUri>,
        attempt: u64,
        cx: &mut Context<Self>,
    ) -> bool {
        let needs_secret = saved.ssh_tunnel || (saved.save_password && uri_override.is_none());
        if !needs_secret || self.vault_status() != VaultStatus::Locked {
            return false;
        }
        let key = saved.id.to_string();
        let asked = !self.connection_ui.background_connect && {
            let (connect_key, cancel_key) = (key.clone(), key.clone());
            let (retry_saved, retry_uri) = (saved.clone(), uri_override.clone());
            self.request_unlock(
                Some(Rc::new(move |this, cx| {
                    if !this.attempt_is_current(&connect_key, attempt) {
                        return;
                    }
                    let latest = this
                        .saved_connections
                        .iter()
                        .find(|candidate| candidate.matches_id(&connect_key))
                        .cloned()
                        .unwrap_or_else(|| retry_saved.clone());
                    this.continue_connect(latest, retry_uri.clone(), attempt, cx);
                })),
                Some(Rc::new(move |this, cx| this.cancel_password_attempt(&cancel_key, attempt, cx))),
                cx,
            )
        };
        if !asked {
            // A connect nobody asked for (a recovery) never opens a modal.
            self.fail_driver_connect(
                &key,
                attempt,
                engine_connect::tunnel::ssh::ConnectFailure::Message(t!("vault.locked_connect").into_owned()),
                cx,
            );
        }
        true
    }

    /// Settings > Security, where the master password is turned on and off.
    #[cfg(all(test, feature = "ui-scenarios"))]
    pub(super) fn open_security_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_settings(window, cx);
        self.settings_go_to_page(super::settings_view::Page::Security, cx);
    }

    /// The palette's "Lock now": the key leaves memory; open connections stay open.
    pub(super) fn lock_vault_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.vault_status() == VaultStatus::Off {
            return;
        }
        self.connection_ui.credentials.vault_lock();
        self.vault_state_changed(cx);
        window.push_notification(t!("vault.locked_notice").into_owned(), cx);
    }

    /// The palette's "Unlock tablex".
    pub(super) fn unlock_vault_now(&mut self, cx: &mut Context<Self>) {
        if self.vault_status() == VaultStatus::Locked {
            self.request_unlock(None, None, cx);
        }
    }

    /// The vault changed (locked, unlocked, turned on or off): the page, the palette and the idle
    /// timer follow.
    pub(super) fn vault_state_changed(&mut self, cx: &mut Context<Self>) {
        self.schedule_auto_lock(cx);
        cx.notify();
    }

    fn vault_changed(&mut self, action: PasswordAction, leftovers: &[String], window: &mut Window, cx: &mut Context<Self>) {
        let store = crate::platform::CREDENTIAL_STORE_LABEL;
        let message = match action {
            PasswordAction::Unlock => None,
            PasswordAction::Enable if leftovers.is_empty() => Some(t!("vault.enabled_notice").into_owned()),
            PasswordAction::Enable => Some(
                t!("vault.enabled_leftovers", count = leftovers.len(), store = store, items = leftovers.join("; ")).into_owned(),
            ),
            PasswordAction::Change => Some(t!("vault.changed_notice").into_owned()),
            PasswordAction::Disable => Some(t!("vault.disabled_notice", store = store).into_owned()),
        };
        if let Some(message) = message {
            if !leftovers.is_empty() {
                self.report_warning(Area::App, None, &message);
            }
            window.push_notification(message, cx);
        }
        // The connections' rows may show "password saved" differently, and the AI key can be read again.
        self.refresh_saved_connections(cx);
        self.assistant_recheck_key(cx);
        self.vault_state_changed(cx);
    }

    /// Starts (or restarts) the idle timer: with an idle lock set and the vault unlocked, the key
    /// is dropped once no saved secret was used for that long. The store says how long is left;
    /// there is no polling: one sleep per use of the key at most.
    pub(super) fn schedule_auto_lock(&mut self, cx: &mut Context<Self>) {
        self.connection_ui.vault.timer += 1;
        let generation = self.connection_ui.vault.timer;
        let Some(idle) = self.settings.security.auto_lock() else {
            return;
        };
        if self.vault_status() != VaultStatus::Unlocked {
            return;
        }
        let store = Arc::clone(&self.connection_ui.credentials);
        cx.spawn(async move |this, cx| loop {
            let Ok(now) = this.read_with(cx, |this, _| (this.connection_ui.vault.clock)()) else {
                return;
            };
            // `None`: locked (or turned off) meanwhile, nothing left to do.
            let Some(left) = store.vault_idle_remaining(now, idle) else {
                return;
            };
            if left.is_zero() {
                let _ = this.update(cx, |this, cx| {
                    if this.connection_ui.vault.timer == generation && store.vault_lock_if_idle(now, idle) {
                        this.vault_locked_by_timer(cx);
                    }
                });
                return;
            }
            cx.background_executor().timer(left).await;
            if !this.read_with(cx, |this, _| this.connection_ui.vault.timer == generation).unwrap_or(false) {
                return;
            }
        })
        .detach();
    }

    fn vault_locked_by_timer(&mut self, cx: &mut Context<Self>) {
        self.with_ui_window(cx, |window, cx| {
            window.push_notification(t!("vault.locked_idle_notice").into_owned(), cx);
        });
        self.vault_state_changed(cx);
    }

    /// "Forgot it": the one way out without the password. Says plainly that the saved passwords go.
    pub(super) fn confirm_forgot_master_password(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(test)]
        self.tunnel_ui.opened_dialogs.push("vault-forgot");
        let root = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let root = root.clone();
            dialog
                .title(t!("vault.forgot_title"))
                .child(t!("vault.forgot_body"))
                .button_props(gpui_component::dialog::DialogButtonProps::default().ok_text(t!("vault.forgot_ok")))
                .confirm()
                .on_ok(move |_, window, cx| {
                    // The reset of the store deletes the vault too (see `EncryptedStore::reset`).
                    let _ = root.update(cx, |this, cx| this.reset_saved_passwords(window, cx));
                    true
                })
        });
    }

    // --- Settings > Security -------------------------------------------------------------------

    /// The "Use a master password" part of Settings > Security.
    pub(super) fn render_master_password_section(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let status = self.vault_status();
        let on = status != VaultStatus::Off;
        let select = on.then(|| self.auto_lock_select(window, cx));
        let button = |id: &'static str, label: SharedString, enabled: bool, run: fn(&mut AppRoot, &mut Window, &mut Context<AppRoot>)| {
            Button::new(id)
                .debug_selector(move || id.into())
                .label(label)
                .compact()
                .disabled(!enabled)
                .on_click(cx.listener(move |this, _, window, cx| run(this, window, cx)))
        };
        let state_text = match status {
            VaultStatus::Off => t!("vault.state_off"),
            VaultStatus::Locked => t!("vault.state_locked"),
            VaultStatus::Unlocked => t!("vault.state_unlocked"),
        };
        div()
            .debug_selector(|| "settings-master-password".into())
            .flex()
            .flex_col()
            .gap(px(8.0))
            .px(px(12.0))
            .py(px(10.0))
            .child(div().text_size(px(13.0)).text_color(theme::text()).child(t!("vault.heading")))
            .child(
                div()
                    .debug_selector(|| "vault-state".into())
                    .text_size(px(12.0))
                    .text_color(theme::text_muted())
                    .child(state_text),
            )
            .child(
                div().debug_selector(|| "vault-toggle".into()).child(
                    Checkbox::new("vault-toggle-box")
                        .label(ts!("vault.use"))
                        .checked(on)
                        .on_click(cx.listener(move |this, _: &bool, window, cx| {
                            let action = if this.vault_status() == VaultStatus::Off {
                                PasswordAction::Enable
                            } else {
                                PasswordAction::Disable
                            };
                            this.open_password_dialog(action, None, None, window, cx);
                        })),
                ),
            )
            .when(on, |this| {
                this.child(
                    div()
                        .flex()
                        .gap(px(8.0))
                        .child(button(
                            "vault-lock-now",
                            t!("vault.lock_now").into_owned().into(),
                            status == VaultStatus::Unlocked,
                            |this, window, cx| this.lock_vault_now(window, cx),
                        ))
                        .child(button(
                            "vault-unlock",
                            t!("vault.unlock").into_owned().into(),
                            status == VaultStatus::Locked,
                            |this, _, cx| this.unlock_vault_now(cx),
                        ))
                        .child(button(
                            "vault-change",
                            t!("vault.change").into_owned().into(),
                            true,
                            |this, window, cx| this.open_password_dialog(PasswordAction::Change, None, None, window, cx),
                        ))
                        .child(button(
                            "vault-forgot-settings",
                            t!("vault.forgot").into_owned().into(),
                            true,
                            |this, window, cx| this.confirm_forgot_master_password(window, cx),
                        )),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(div().text_size(px(12.0)).text_color(theme::text_muted()).child(t!("vault.auto_lock")))
                        .children(select.map(|select| {
                            div().debug_selector(|| "vault-auto-lock".into()).w(px(200.0)).child(Select::new(&select).small())
                        })),
                )
                .child(
                    div().text_size(px(12.0)).text_color(theme::text_faint()).child(t!("vault.agents_note")),
                )
                .child(div().text_size(px(12.0)).text_color(theme::text_faint()).child(t!("vault.older_note")))
            })
            .when(!on, |this| {
                this.child(div().text_size(px(12.0)).text_color(theme::text_faint()).child(t!("vault.intro_off")))
            })
            .into_any_element()
    }

    /// The idle-lock select: made once, kept in step with the setting.
    fn auto_lock_select(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<SelectState<Vec<SharedString>>> {
        let minutes = self.settings.security.auto_lock_minutes;
        let row = crate::settings::SecuritySettings::AUTO_LOCK_CHOICES
            .iter()
            .position(|choice| *choice == minutes)
            .unwrap_or(0);
        if let Some(select) = self.connection_ui.vault.select.clone() {
            // The setting may have changed elsewhere (the file, a reset): follow it.
            select.update(cx, |state, cx| state.set_selected_index(Some(IndexPath::default().row(row)), window, cx));
            return select;
        }
        let labels: Vec<SharedString> = crate::settings::SecuritySettings::AUTO_LOCK_CHOICES
            .iter()
            .map(|minutes| match minutes {
                0 => t!("vault.auto_lock_never").into_owned().into(),
                minutes => t!("vault.auto_lock_after", count = minutes).into_owned().into(),
            })
            .collect();
        let select = cx.new(|cx| SelectState::new(labels, Some(IndexPath::default().row(row)), window, cx));
        let subscription = cx.subscribe_in(&select, window, |this, select, event: &SelectEvent<Vec<SharedString>>, window, cx| {
            let SelectEvent::Confirm(Some(_)) = event else { return };
            let Some(row) = select.read(cx).selected_index(cx).map(|index| index.row) else { return };
            let Some(minutes) = crate::settings::SecuritySettings::AUTO_LOCK_CHOICES.get(row).copied() else { return };
            let mut next = (*this.settings).as_ref().clone();
            next.security.auto_lock_minutes = minutes;
            this.apply_settings(next, Some(window), cx);
            this.schedule_auto_lock(cx);
        });
        self.connection_ui.vault.select = Some(select.clone());
        self.connection_ui.vault._select_subscription = Some(subscription);
        select
    }
}
