//! The Update Center: the title bar's Updates button and the dialog behind it, with the tablex tab
//! (the state of the check and the install) and the Changelog tab (the app's releases, fetched when
//! the tab is first shown). The check, the install and the notice's actions are the ones in
//! [`super`]; this file only shows them.

use super::*;
use crate::app::assistant::markup;
use gpui::{AnyElement, SharedString};
use gpui_component::collapsible::Collapsible;
use gpui_component::dialog::{Dialog, DialogFooter};
use gpui_component::tab::{Tab, TabBar};
use gpui_component::tag::Tag;
use gpui_component::{h_flex, v_flex};
use std::collections::HashSet;

/// A click on the title bar button checks again when the last check is older than this.
const CHECK_AGAIN_AFTER: Duration = Duration::from_secs(5 * 60);

/// How many releases the Changelog tab shows at first, and how many more each Load More adds.
const RELEASES_STEP: usize = 5;

/// The tallest the body of a tab grows before it scrolls (less in a low window).
const BODY_MAX_HEIGHT: f32 = 440.0;

/// What the last check found, as the tablex tab shows it.
pub(in crate::app) enum Status {
    /// No check has finished in this run.
    Idle,
    UpToDate,
    Available(Offer),
    /// A newer release that the user chose to skip (a check from the Update Center shows it again).
    Skipped(Release),
    Failed(String),
}

pub(in crate::app) enum Changelog {
    /// Not asked for yet: the tab asks when it is first shown.
    Idle,
    Loading,
    /// Newest version first.
    Loaded(Vec<Release>),
    Failed(String),
}

pub(in crate::app) struct UpdateCenter {
    /// The dialog is on screen: results are shown in it instead of in a notice.
    pub(in crate::app) open: bool,
    /// 0: tablex, 1: Changelog.
    pub(in crate::app) tab: usize,
    pub(in crate::app) status: Status,
    /// When the last check started.
    checked_at: Option<Instant>,
    pub(in crate::app) changelog: Changelog,
    changelog_task: Option<gpui::Task<()>>,
    /// The versions whose notes are open.
    expanded: HashSet<String>,
    /// How many releases are listed; Load More raises it.
    listed: usize,
    extensions: gpui_component::text::MarkdownExtensions,
}

impl UpdateCenter {
    pub(super) fn new() -> Self {
        Self {
            open: false,
            tab: 0,
            status: Status::Idle,
            checked_at: None,
            changelog: Changelog::Idle,
            changelog_task: None,
            expanded: HashSet::new(),
            listed: RELEASES_STEP,
            extensions: markup::extensions(),
        }
    }

    /// A check has started: the Update Center does not ask again for a few minutes.
    pub(super) fn checking_started(&mut self) {
        self.checked_at = Some(Instant::now());
    }
}

impl AppRoot {
    /// Whether a newer version is known: found by a check, or installed and waiting for a restart.
    pub(in crate::app) fn update_known(&self) -> bool {
        matches!(self.update_ui.center.status, Status::Available(_)) || self.update_ui.pending_restart.is_some()
    }

    /// The line the tablex tab leads with.
    pub(in crate::app) fn update_status_line(&self) -> String {
        let ui = &self.update_ui;
        if ui.install.is_some() {
            let installing = ui.install.as_ref().is_some_and(|run| run.progress.stage() == install::Stage::Installing);
            return match &ui.center.status {
                Status::Available(offer) if installing => t!("updates.installing_version", version = offer.release.version).into_owned(),
                Status::Available(offer) => t!("updates.downloading_version", version = offer.release.version).into_owned(),
                _ => t!("updates.installing").into_owned(),
            };
        }
        if ui.task.is_some() {
            return t!("updates.checking").into_owned();
        }
        if let Some(version) = &ui.pending_restart {
            // Windows: the installer is still to run, once this app has quit.
            if cfg!(windows) {
                return t!("updates.ready_to_install", version = version).into_owned();
            }
            return t!("updates.installed_restart", version = version).into_owned();
        }
        match &ui.center.status {
            Status::Idle => t!("updates.no_check").into_owned(),
            Status::UpToDate => t!("updates.up_to_date", version = ui.current).into_owned(),
            Status::Available(Offer { release, .. }) | Status::Skipped(release) => {
                t!("updates.is_available", version = release.version).into_owned()
            }
            Status::Failed(_) => t!("updates.check_failed").into_owned(),
        }
    }

    /// The title bar's Updates button: a ghost icon button, with a dot while a newer version is known.
    pub(in crate::app) fn render_updates_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .relative()
            .child(
                Button::new("title-updates")
                    .debug_selector(|| "title-updates-button".into())
                    .icon(Icon::empty().path("icons/cloud-download.svg").size(px(14.0)))
                    .compact()
                    .ghost()
                    .tooltip(t!("updates.title"))
                    .on_click(cx.listener(|this, _, window, cx| this.open_update_center(window, false, cx))),
            )
            .when(self.update_known(), |this| this.child(title_bar_dot("title-updates-dot")))
    }

    /// Opens the Update Center on the tablex tab, and checks when no check ran lately (`force`: always).
    pub(in crate::app) fn open_update_center(&mut self, window: &mut Window, force: bool, cx: &mut Context<Self>) {
        if self.update_ui.center.open {
            if force {
                self.start_update_check(Mode::Manual, cx);
            }
            return;
        }
        let center = &mut self.update_ui.center;
        center.open = true;
        center.tab = 0;
        // The dialog shows what the notice would; an install's progress notice stays (closing it cancels).
        if self.update_ui.install.is_none() {
            window.remove_notification::<UpdateNotice>(cx);
        }
        let stale = force || center.checked_at.is_none_or(|at| at.elapsed() > CHECK_AGAIN_AFTER);
        if stale && self.update_ui.task.is_none() && self.update_ui.install.is_none() {
            self.start_update_check(Mode::Manual, cx);
        }
        let root = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, window, cx| {
            let max_height = px(BODY_MAX_HEIGHT).min(window.viewport_size().height * 0.6);
            render_dialog(dialog, &root, max_height, cx)
        });
        cx.notify();
    }

    fn select_update_tab(&mut self, tab: usize, cx: &mut Context<Self>) {
        self.update_ui.center.tab = tab;
        if tab == 1 && matches!(self.update_ui.center.changelog, Changelog::Idle) {
            self.load_changelog(cx);
        }
        cx.notify();
    }

    /// Fetches the list of releases off the UI thread; a newer request replaces the one in flight.
    fn load_changelog(&mut self, cx: &mut Context<Self>) {
        let fetcher = Arc::clone(&self.update_ui.fetcher);
        self.update_ui.center.changelog = Changelog::Loading;
        let work = cx.background_executor().spawn(smol::unblock(move || {
            fetcher.fetch_list().and_then(|body| check::parse_list(&body))
        }));
        self.update_ui.center.changelog_task = Some(cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                let center = &mut this.update_ui.center;
                center.changelog_task = None;
                center.changelog = match result {
                    Ok(releases) => Changelog::Loaded(releases),
                    Err(error) => Changelog::Failed(error),
                };
                cx.notify();
            });
        }));
    }

    /// Opens or closes the notes of `version` in the Changelog tab.
    fn toggle_release_notes(&mut self, version: &str, cx: &mut Context<Self>) {
        let expanded = &mut self.update_ui.center.expanded;
        if !expanded.remove(version) {
            expanded.insert(version.to_owned());
        }
        cx.notify();
    }

    /// The page Open Release goes to.
    fn shown_release_url(&self) -> String {
        match &self.update_ui.center.status {
            Status::Available(offer) => offer.release.url.clone(),
            Status::Skipped(release) => release.url.clone(),
            // Up to date: the page of the running version.
            _ => match check::Version::parse(&self.update_ui.current) {
                Some(version) => format!("https://github.com/tablex-org/tablex/releases/tag/v{version}"),
                None => check::RELEASES_PAGE.to_owned(),
            },
        }
    }

    fn open_release_page(&mut self, url: &str, cx: &mut Context<Self>) {
        if check::is_github_page(url) {
            (self.update_ui.opener)(url, cx);
        }
    }

    /// Check Now: the check, and on the Changelog tab the list again.
    fn check_now(&mut self, cx: &mut Context<Self>) {
        self.start_update_check(Mode::Manual, cx);
        if self.update_ui.center.tab == 1 {
            self.load_changelog(cx);
        }
        cx.notify();
    }
}

fn render_dialog(dialog: Dialog, root: &gpui::WeakEntity<AppRoot>, max_height: gpui::Pixels, cx: &gpui::App) -> Dialog {
    let Some(entity) = root.upgrade() else {
        return dialog;
    };
    let this = entity.read(cx);
    let center = &this.update_ui.center;
    let body = if center.tab == 0 { release_tab(this, root, max_height, cx) } else { changelog_tab(this, root, max_height, cx) };
    let tabs = {
        let root = root.clone();
        TabBar::new("update-tabs")
            .underline()
            .selected_index(center.tab)
            .on_click(move |index, _, cx| {
                let index = *index;
                let _ = root.update(cx, |this, cx| this.select_update_tab(index, cx));
            })
            .child(Tab::new().label("tablex").debug_selector(|| "update-tab-release".into()))
            .child(Tab::new().label(t!("updates.changelog")).debug_selector(|| "update-tab-changelog".into()))
    };
    // The Changelog tab has its buttons above the list.
    let footer = (center.tab == 0).then(|| {
        DialogFooter::new()
            .child(action("update-open-release", t!("updates.open_release"), root, |this, cx| {
                let url = this.shown_release_url();
                this.open_release_page(&url, cx);
            }))
            .child(action("update-check-now", t!("updates.check_now"), root, |this, cx| this.check_now(cx)).primary())
    });
    let closed = root.clone();
    dialog
        .w(px(640.0))
        .title(t!("updates.title"))
        .overlay_closable(true)
        .child(v_flex().gap_3().child(tabs).child(body))
        .when_some(footer, |dialog, footer| dialog.footer(footer))
        .on_close(move |_, _, cx| {
            let _ = closed.update(cx, |this, cx| {
                this.update_ui.center.open = false;
                // An install goes on: its progress moves to a notice, whose close button cancels.
                if let (Some(run), Status::Available(offer)) = (&this.update_ui.install, &this.update_ui.center.status) {
                    let (version, progress, cancel) = (offer.release.version.clone(), run.progress.clone(), run.cancel.clone());
                    this.show_install_progress(&version, progress, cancel, cx);
                }
            });
        })
}

/// The scrolling frame of a tab's body.
fn body(id: &'static str, max_height: gpui::Pixels) -> gpui::Stateful<gpui::Div> {
    v_flex().id(id).gap_2().max_h(max_height).overflow_y_scroll()
}

fn muted(text: impl Into<SharedString>, cx: &gpui::App) -> gpui::Div {
    div().text_sm().text_color(cx.theme().muted_foreground).child(text.into())
}

/// "Like tablex? Sponsor it": one muted line, the second part a link. Only with an update on offer.
pub(super) fn sponsor_hint(cx: &gpui::App) -> gpui::Div {
    use gpui_component::button::ButtonVariants as _;
    h_flex()
        .debug_selector(|| "update-sponsor".into())
        .items_center()
        .gap_1()
        .child(muted(t!("updates.sponsor_hint"), cx))
        .child(
            Button::new("update-sponsor-link")
                .debug_selector(|| "update-sponsor-link".into())
                .label(t!("updates.sponsor_link"))
                .link()
                .compact()
                .on_click(|_, _, cx| cx.open_url(crate::app::welcome::SPONSOR_URL)),
        )
}

fn heading(text: impl Into<SharedString>) -> gpui::Div {
    div().text_base().font_weight(gpui::FontWeight::SEMIBOLD).child(text.into())
}

fn spinner(label: String, selector: &'static str, cx: &gpui::App) -> AnyElement {
    h_flex()
        .debug_selector(move || selector.into())
        .gap_2()
        .items_center()
        .child(gpui_component::spinner::Spinner::new().with_size(Size::Small))
        .child(muted(label, cx))
        .into_any_element()
}

fn action(id: &'static str, label: impl Into<SharedString>, root: &gpui::WeakEntity<AppRoot>, run: fn(&mut AppRoot, &mut Context<AppRoot>)) -> Button {
    let root = root.clone();
    Button::new(id)
        .debug_selector(move || id.into())
        .label(label)
        .on_click(move |_, _, cx| {
            let _ = root.update(cx, run);
        })
}

/// Release notes as Markdown that loads and renders nothing by itself; a link opens only when it is
/// a github.com page.
fn notes(
    id: String,
    release: &Release,
    root: &gpui::WeakEntity<AppRoot>,
    extensions: &gpui_component::text::MarkdownExtensions,
    cx: &gpui::App,
) -> AnyElement {
    if release.notes.trim().is_empty() {
        return muted(t!("updates.no_notes"), cx).into_any_element();
    }
    let root = root.clone();
    markup::view(id, SharedString::from(release.notes.clone()), extensions)
        .on_link_click(move |url, event, _, cx| {
            if !event.is_right_click() && check::is_github_page(url) {
                let _ = root.update(cx, |this, cx| (this.update_ui.opener)(url, cx));
            }
        })
        .into_any_element()
}

fn release_tab(this: &AppRoot, root: &gpui::WeakEntity<AppRoot>, max_height: gpui::Pixels, cx: &gpui::App) -> AnyElement {
    let ui = &this.update_ui;
    let frame = body("update-body", max_height);
    let line = this.update_status_line();
    if let Some(run) = &ui.install {
        use std::sync::atomic::Ordering;
        let label = match run.progress.stage() {
            install::Stage::Downloading => {
                t!("updates.downloading", percent = (run.progress.fraction() * 100.0) as u32).into_owned()
            }
            install::Stage::Verifying => t!("updates.verifying").into_owned(),
            install::Stage::Installing => t!("updates.installing_stage").into_owned(),
        };
        let cancel = run.cancel.clone();
        let downloading = run.progress.stage() == install::Stage::Downloading;
        return frame
            .child(heading(line).debug_selector(|| "update-status".into()))
            .child(muted(label, cx))
            .child(div().debug_selector(|| "update-progress".into()).w_full().child(
                gpui_component::progress::Progress::new("update-progress-bar").value(run.progress.fraction() * 100.0),
            ))
            .when(downloading, |this| {
                this.child(
                    h_flex().child(
                        Button::new("update-cancel")
                            .debug_selector(|| "update-cancel".into())
                            .label(t!("common.cancel"))
                            .on_click(move |_, _, _| cancel.store(true, Ordering::Release)),
                    ),
                )
            })
            .into_any_element();
    }
    if ui.task.is_some() {
        return frame.child(spinner(line, "update-checking", cx)).into_any_element();
    }
    if ui.pending_restart.is_some() {
        return frame
            .child(heading(line).debug_selector(|| "update-status".into()))
            .child(h_flex().child(action("update-restart", t!("updates.restart"), root, |this, cx| this.restart_and_update(cx)).primary()))
            .into_any_element();
    }
    match &ui.center.status {
        Status::Idle => frame.child(muted(line, cx)).into_any_element(),
        Status::UpToDate => frame
            .child(heading(line).debug_selector(|| "update-status".into()))
            .into_any_element(),
        Status::Skipped(_) => frame
            .child(heading(line).debug_selector(|| "update-status".into()))
            .child(muted(t!("updates.skipped"), cx))
            .into_any_element(),
        Status::Failed(reason) => frame
            .child(heading(line).debug_selector(|| "update-status".into()))
            .child(muted(reason.clone(), cx).debug_selector(|| "update-error".into()))
            .child(h_flex().child(action("update-retry", t!("updates.retry"), root, |this, cx| this.start_update_check(Mode::Manual, cx))))
            .into_any_element(),
        Status::Available(offer) => {
            let ready = ui.ready.as_ref().is_some_and(|ready| ready.offer.release.version == offer.release.version);
            let primary = if ready {
                action("update-restart", t!("updates.restart"), root, |this, cx| this.restart_and_update(cx))
            } else if offer.install.is_some() {
                action("update-install", t!("updates.download_background"), root, |this, cx| {
                    if let Status::Available(offer) = &this.update_ui.center.status {
                        let offer = offer.clone();
                        this.start_download(&offer, cx);
                    }
                })
            } else {
                action("update-download", t!("updates.download"), root, |this, cx| {
                    if let Status::Available(offer) = &this.update_ui.center.status {
                        (this.update_ui.opener)(&offer.release.url, cx);
                    }
                })
            };
            frame
                .child(heading(line).debug_selector(|| "update-status".into()))
                .when_some(offer.note.clone(), |this, note| this.child(muted(note, cx)))
                .child(
                    h_flex().gap_2().child(primary.primary()).child(action(
                        "update-skip",
                        t!("updates.skip"),
                        root,
                        |this, cx| {
                            if let Status::Available(offer) = std::mem::replace(&mut this.update_ui.center.status, Status::Idle) {
                                this.skip_update(&offer.release, cx);
                                this.update_ui.center.status = Status::Skipped(offer.release);
                            }
                            cx.notify();
                        },
                    )),
                )
                .child(
                    div()
                        .debug_selector(|| "update-notes".into())
                        .child(notes(format!("update-notes-{}", offer.release.version), &offer.release, root, &ui.center.extensions, cx)),
                )
                .when(ready, |this| {
                    this.child(
                        muted(t!("updates.downloaded_restart", version = offer.release.version).into_owned(), cx)
                            .debug_selector(|| "update-ready".into()),
                    )
                })
                .child(sponsor_hint(cx))
                .into_any_element()
        }
    }
}

fn changelog_tab(this: &AppRoot, root: &gpui::WeakEntity<AppRoot>, max_height: gpui::Pixels, cx: &gpui::App) -> AnyElement {
    let center = &this.update_ui.center;
    let frame = body("changelog-body", max_height);
    let list = match &center.changelog {
        Changelog::Idle | Changelog::Loading => {
            frame.child(spinner(t!("updates.loading_releases").into_owned(), "changelog-loading", cx))
        }
        Changelog::Failed(reason) => frame
            .child(heading(t!("updates.releases_failed")))
            .child(muted(reason.clone(), cx).debug_selector(|| "changelog-error".into()))
            .child(h_flex().child(action("changelog-retry", t!("updates.retry"), root, |this, cx| this.load_changelog(cx)))),
        Changelog::Loaded(releases) if releases.is_empty() => frame.child(muted(t!("updates.no_releases"), cx)),
        Changelog::Loaded(releases) => frame
            .children(releases.iter().take(center.listed).map(|release| release_card(release, this, root, cx)))
            .when(releases.len() > center.listed, |frame| {
                frame.child(
                    action("changelog-more", t!("updates.load_more"), root, |this, cx| {
                        this.update_ui.center.listed += RELEASES_STEP;
                        cx.notify();
                    })
                    .w_full()
                    .flex_shrink_0(),
                )
            }),
    };
    v_flex().gap_3().child(changelog_head(root, cx)).child(list).into_any_element()
}

/// What the Changelog tab is, with its buttons on the right.
fn changelog_head(root: &gpui::WeakEntity<AppRoot>, cx: &gpui::App) -> gpui::Div {
    h_flex()
        .gap_2()
        .justify_between()
        .child(muted(t!("updates.changelog_hint"), cx).flex_1().min_w_0())
        .child(
            action("update-check-now", t!("updates.check_now"), root, |this, cx| this.check_now(cx))
                .icon(Icon::empty().path("icons/cloud-download.svg"))
                .small(),
        )
        .child(
            action("changelog-github", t!("updates.view_on_github"), root, |this, cx| {
                this.open_release_page(check::RELEASE_LIST_PAGE, cx);
            })
            .icon(Icon::empty().path("icons/external-link.svg"))
            .small(),
        )
}

/// One release: its version, whether it is new or the running one, its day, and its notes once opened.
fn release_card(release: &Release, this: &AppRoot, root: &gpui::WeakEntity<AppRoot>, cx: &gpui::App) -> AnyElement {
    let center = &this.update_ui.center;
    let version = release.version.to_string();
    let open = center.expanded.contains(&version);
    let current = version == this.update_ui.current;
    let new = check::Version::parse(&this.update_ui.current).is_some_and(|current| release.version > current);
    let theme = cx.theme();
    let head = {
        let (root, toggled) = (root.clone(), version.clone());
        h_flex()
            .id(SharedString::from(format!("changelog-row-{version}")))
            .debug_selector({
                let version = version.clone();
                move || format!("changelog-row-{version}")
            })
            .px_3()
            .py_2()
            .gap_2()
            .cursor_pointer()
            .hover(|style| style.bg(theme.list_hover))
            .child(
                Tag::secondary().rounded_full().child(
                    h_flex()
                        .gap_1()
                        .child(Icon::empty().path("icons/tag.svg").size(px(12.0)))
                        .child(div().font_family(theme.mono_font_family.clone()).child(version.clone())),
                ),
            )
            .when(new, |row| row.child(Tag::primary().small().rounded_full().child(t!("updates.new_badge"))))
            .when(current, |row| row.child(Tag::secondary().outline().small().rounded_full().child(t!("updates.installed_badge"))))
            .when_some(release.date.as_deref(), |row, day| {
                row.child(muted(t!("updates.published_on", date = shown_day(day)).into_owned(), cx))
            })
            .child(div().flex_1())
            .child(
                Icon::new(if open { IconName::ChevronDown } else { IconName::ChevronRight })
                    .size(px(14.0))
                    .text_color(theme.muted_foreground),
            )
            .on_click(move |_, _, cx| {
                let _ = root.update(cx, |this, cx| this.toggle_release_notes(&toggled, cx));
            })
    };
    let card = Collapsible::new()
        .flex_shrink_0()
        .border_1()
        .border_color(theme.border)
        .rounded(theme.radius)
        .overflow_hidden()
        .open(open)
        .child(head);
    if !open {
        return card.into_any_element();
    }
    let (root_, url) = (root.clone(), release.url.clone());
    card.content(
        v_flex()
            .px_3()
            .py_2()
            .gap_2()
            .border_t_1()
            .border_color(theme.border)
            .child(div().w_full().child(notes(format!("changelog-notes-{version}"), release, root, &center.extensions, cx)))
            .child(
                h_flex().child(
                    Button::new(SharedString::from(format!("changelog-open-{version}")))
                        .debug_selector(move || format!("changelog-open-{version}"))
                        .label(t!("updates.open_release"))
                        .icon(Icon::empty().path("icons/external-link.svg"))
                        .small()
                        .on_click(move |_, _, cx| {
                            let _ = root_.update(cx, |this, cx| this.open_release_page(&url, cx));
                        }),
                ),
            ),
    )
    .into_any_element()
}

/// `YYYY-MM-DD` the way the language writes a day.
fn shown_day(day: &str) -> String {
    match chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d") {
        Ok(date) => date.format(&t!("updates.day_format")).to_string(),
        Err(_) => day.to_owned(),
    }
}

/// `--ui-scenario updates` / `updates-changelog`: the Update Center over canned releases (nothing
/// reaches the network).
#[cfg(any(test, feature = "ui-scenarios"))]
mod scenario {
    use super::*;

    struct Releases;

    const NOTES: &str = "## What's new\n\n- The **Update Center**: check, read what changed and install from one place.\n- Release notes for every version in the *Changelog* tab.\n\n## Fixes\n\n- Keep the filter builder open after `Clear Filter`.\n- Select and copy text in the tree view.\n";

    fn release(version: &str, notes: &str, day: &str) -> serde_json::Value {
        serde_json::json!({
            "tag_name": format!("v{version}"),
            "html_url": format!("https://github.com/tablex-org/tablex/releases/tag/v{version}"),
            "body": notes,
            "published_at": format!("{day}T09:00:00Z"),
        })
    }

    impl ReleaseFetcher for Releases {
        fn fetch(&self) -> Result<String, String> {
            Ok(release("0.1.7", NOTES, "2026-11-13").to_string())
        }

        fn fetch_list(&self) -> Result<String, String> {
            let mut list = vec![release("0.1.7", NOTES, "2026-11-13")];
            for patch in (0..=6).rev() {
                let notes = format!("## Changes\n\n- Improvements and fixes of 0.1.{patch}.\n- Visit the [releases page](https://github.com/tablex-org/tablex/releases).\n");
                list.push(release(&format!("0.1.{patch}"), &notes, &format!("2026-11-{:02}", 7 + patch)));
            }
            Ok(serde_json::Value::Array(list).to_string())
        }
    }

    impl AppRoot {
        /// The Update Center (or the toast) over a release this build could install.
        fn seed_update_state(&mut self, state: &str, cx: &mut Context<Self>) {
            let release = check::parse_latest(&Releases.fetch().unwrap_or_default()).ok().flatten().expect("a canned release");
            let artifact = install::Artifact {
                url: "https://github.com/tablex-org/tablex/releases/download/v0.1.7/tablex.zip".into(),
                size: 48_000_000,
                sha256: "ab".repeat(32),
            };
            let offer = Offer { release, install: Some((artifact, install::Bundle { path: "/Applications/tablex.app".into() })), note: None };
            let ui = &mut self.update_ui;
            ui.center.status = Status::Available(offer.clone());
            ui.center.checking_started();
            match state {
                "downloading" => {
                    ui.install = Some(InstallRun {
                        progress: Arc::new(install::Progress::seeded(install::Stage::Downloading, 0.42)),
                        cancel: Arc::default(),
                    });
                }
                "ready" | "toast" => ui.ready = Some(Ready { offer: offer.clone(), file: std::path::PathBuf::new() }),
                _ => {}
            }
            if state == "toast" {
                self.show_restart_notice(&offer.release.version, cx);
                return;
            }
            let root = cx.entity().downgrade();
            self.with_ui_window(cx, move |window, cx| {
                let _ = root.update(cx, |this, cx| this.open_update_center(window, false, cx));
            });
        }

        pub(in crate::app) fn seed_updates_scenario(&mut self, changelog: bool, cx: &mut Context<Self>) {
            self.update_ui.fetcher = Arc::new(Releases);
            self.update_ui.current = "0.1.6".to_owned();
            // Capture-only `TABLEX_SEED_UPDATE=available|downloading|ready|toast`: the state of a verified
            // update this app could install, without a download.
            let seeded = std::env::var("TABLEX_SEED_UPDATE").ok();
            // The window exists after the first frame.
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(800)).await;
                let _ = this.update(cx, |this, cx| {
                    if let Some(state) = seeded.as_deref() {
                        this.seed_update_state(state, cx);
                        return;
                    }
                    let root = cx.entity().downgrade();
                    this.with_ui_window(cx, move |window, cx| {
                        let _ = root.update(cx, |this, cx| {
                            this.open_update_center(window, true, cx);
                            if changelog {
                                this.select_update_tab(1, cx);
                            }
                        });
                    });
                });
            })
            .detach();
        }
    }
}

/// The dot on a title bar button whose window has something new (Updates, Driver Manager): placed in
/// the button's top right corner, so the button's parent is `relative`.
pub(in crate::app) fn title_bar_dot(selector: &'static str) -> gpui::Div {
    div()
        .debug_selector(move || selector.into())
        .absolute()
        .top(px(3.0))
        .right(px(3.0))
        .size(px(7.0))
        .rounded_full()
        .bg(theme::accent())
}
