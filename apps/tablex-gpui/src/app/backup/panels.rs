//! How the backup and restore wizard looks: the header and the steps, one panel per step and the footer with the
//! buttons. Everything standard is a `gpui-component` control (`Select`, `Input`, `Checkbox`, `Button`, `Progress`); the
//! lists (the tables, the contents of an archive, the log of the tool) are virtualized.

use gpui::{Context, SharedString, Window};
use gpui_component::progress::Progress;
use gpui_component::select::Select;

use super::super::data_import::view::{grouped, human_bytes};
use super::super::*;
use super::model::{ArchiveState, Flag, Loading, Mode, Scope, Step, ToolState};
use super::view::{BackupView, Running};
use crate::backup::command::PgFormat;
use crate::backup::job::{Operation, Outcome, Report};
use crate::backup::process::{LogLine, Stream};
use crate::script_run::format_duration;

const ROW_HEIGHT: f32 = 24.0;
const LOG_ROW_HEIGHT: f32 = 18.0;

/// A labelled field of the option panels.
fn field(label: impl Into<gpui::SharedString>, width: f32, control: impl IntoElement) -> Div {
    div().flex().flex_col().gap(px(3.0)).w(px(width)).child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(label.into())).child(control)
}

fn note(selector: &'static str, text: impl Into<SharedString>, color: gpui::Rgba) -> Div {
    div().debug_selector(move || selector.into()).text_size(px(11.5)).text_color(color).child(text.into())
}

const SCRIPT_REASON: &str = "A SQL script is restored with Run SQL File, not with a command-line client. It reads the file as it runs, however large it is; it can continue from the statement where a failed run stopped; it can run in one transaction or commit every N statements; and it lists every statement that failed with the server's message instead of stopping at the first one or hiding them in a log.";

impl BackupView {
    fn archive_label(&self) -> String {
        self.archive.as_ref().and_then(|archive| archive.path.file_name()).map_or_else(|| t!("backup.no_backup_chosen").into_owned(), |name| name.to_string_lossy().into_owned())
    }

    fn place_label(&self) -> String {
        format!("{} \u{00B7} {}", self.connection_name(), self.target.label())
    }

    fn operation(&self) -> std::borrow::Cow<'static, str> {
        match self.mode {
            Mode::Backup => t!("backup.backup"),
            Mode::Restore => t!("backup.restore"),
        }
    }

    /// "Backup of …" or "Restore into …": a Firebird restore names the typed database, when there is one.
    pub(in crate::app) fn header_title(&self, cx: &gpui::App) -> String {
        match self.mode {
            Mode::Backup => t!("backup.backup_of", p1 = self.database()).into_owned(),
            Mode::Restore => {
                let into = self.firebird_restore_options(cx).into;
                t!("backup.restore_into", p1 = into.as_deref().unwrap_or(self.database())).into_owned()
            }
        }
    }

    fn render_header(&self, cx: &gpui::App) -> impl IntoElement {
        let icon = match self.mode {
            Mode::Backup => "icons/download.svg",
            Mode::Restore => "icons/upload.svg",
        };
        let title = self.header_title(cx);
        let detail = match self.mode {
            Mode::Backup => self.place_label(),
            Mode::Restore => format!("{} \u{00B7} {}", self.place_label(), self.archive_label()),
        };
        div()
            .h(px(48.0))
            .flex_shrink_0()
            .px(px(12.0))
            .flex()
            .items_center()
            .gap(px(10.0))
            .bg(theme::chrome())
            .border_b_1()
            .border_color(theme::border())
            .child(Icon::empty().path(icon).size(px(16.0)).text_color(theme::accent()))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(div().debug_selector(|| "backup-title".into()).truncate().text_size(px(13.0)).child(title))
                    .child(div().debug_selector(|| "backup-subtitle".into()).truncate().text_size(px(11.0)).text_color(theme::text_muted()).child(detail)),
            )
    }

    fn render_steps(&self) -> impl IntoElement {
        let step = |number: &'static str, label: std::borrow::Cow<'static, str>, this: Step| {
            let current = self.step == this;
            div()
                .debug_selector(move || format!("backup-step-{}", match this { Step::Source => "source", Step::Settings => "settings", Step::Run => "run" }))
                .flex()
                .items_center()
                .gap(px(6.0))
                .text_color(if current { theme::accent() } else { theme::text_faint() })
                .child(div().w(px(18.0)).h(px(18.0)).rounded(px(9.0)).border_1().border_color(if current { theme::accent() } else { theme::border() }).flex().items_center().justify_center().text_size(px(10.0)).child(number))
                .child(div().text_size(px(12.0)).child(label))
        };
        div()
            .h(px(32.0))
            .flex_shrink_0()
            .px(px(12.0))
            .flex()
            .items_center()
            .gap(px(18.0))
            .border_b_1()
            .border_color(theme::divider())
            .child(step("1", t!("backup.source"), Step::Source))
            .child(step("2", t!("backup.settings"), Step::Settings))
            .child(step("3", t!("backup.run"), Step::Run))
    }

    // ---- 1. Source -----------------------------------------------------------------------------------------

    fn render_source(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let place_label = match self.mode {
            Mode::Backup => t!("backup.database_or_schema_to_back_up"),
            Mode::Restore => t!("backup.restore_into_database"),
        };
        let panel = div()
            .debug_selector(|| "backup-source-panel".into())
            .flex_1()
            .min_h_0()
            .px(px(12.0))
            .py(px(10.0))
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(10.0))
                    .child(field(t!("backup.connection"), 280.0, div().debug_selector(|| "backup-connection".into()).child(Select::new(&self.connection_select).small().w_full().menu_max_h(px(260.0)))))
                    .child(field(place_label, 280.0, div().debug_selector(|| "backup-namespace".into()).child(Select::new(&self.namespace_select).small().w_full().menu_max_h(px(260.0)))))
                    .when(self.mode == Mode::Backup, |this| this.child(field(t!("backup.what_to_back_up"), 220.0, div().debug_selector(|| "backup-scope".into()).child(Select::new(&self.scope_select).small().w_full())))),
            );
        let panel = panel.when(self.database().is_empty(), |this| {
            this.child(note("backup-no-database", t!("backup.no_database_is_chosen_expand_the"), theme::warning()))
        });
        match self.mode {
            Mode::Backup => panel.child(self.render_scope_list(cx)),
            Mode::Restore => panel.child(self.render_archive(cx)),
        }
    }

    fn render_scope_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let scope = self.scope(cx);
        if scope == Scope::Whole {
            let text = if self.mongo() { t!("backup.every_collection_of_the_database_is_included") } else { t!("backup.every_table_view_and_routine_of_the") };
            return note("backup-scope-note", text, theme::text_muted()).into_any_element();
        }
        let hint = match scope {
            Scope::Schemas => t!("backup.only_the_schemas_the_navigator_has"),
            _ if self.mongo() => t!("backup.the_collections_of_the_database_chosen_above"),
            _ => t!("backup.the_tables_of_the_schema_chosen_above"),
        };
        let body = match &self.listing {
            Loading::Idle | Loading::Pending => div().p(px(4.0)).text_color(theme::text_muted()).child(t!("backup.reading_the_list")).into_any_element(),
            Loading::Failed(message) => div().debug_selector(|| "backup-list-error".into()).p(px(4.0)).text_color(theme::danger()).child(message.clone()).into_any_element(),
            Loading::Ready if self.list.items.is_empty() => div().debug_selector(|| "backup-list-empty".into()).p(px(4.0)).text_color(theme::text_muted()).child(t!("backup.nothing_to_choose_from_here")).into_any_element(),
            Loading::Ready => self.render_checklist(cx).into_any_element(),
        };
        div().flex_1().min_h_0().flex().flex_col().gap(px(6.0)).child(note("backup-list-hint", hint, theme::text_muted())).child(div().flex_1().min_h_0().flex().flex_col().child(body)).into_any_element()
    }

    /// The filter, the buttons and the virtualized rows of the checklist.
    fn render_checklist(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab_id = self.tab_id;
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(div().debug_selector(|| "backup-filter".into()).w(px(260.0)).child(Input::new(&self.filter).small()))
                    .child(Button::new(("backup-all", tab_id)).debug_selector(|| "backup-select-all".into()).label(t!("backup.select_all")).compact().ghost().on_click(cx.listener(|this, _, _, cx| this.select_shown(true, cx))))
                    .child(Button::new(("backup-none", tab_id)).debug_selector(|| "backup-select-none".into()).label(t!("backup.clear")).compact().ghost().on_click(cx.listener(|this, _, _, cx| this.select_shown(false, cx))))
                    .child(div().debug_selector(|| "backup-count".into()).text_size(px(11.5)).text_color(theme::text_muted()).child(t!("backup.of_selected", p1 = grouped(self.list.selected() as u64), p2 = grouped(self.list.items.len() as u64)).into_owned())),
            )
            .child(
                div().debug_selector(|| "backup-list".into()).flex_1().min_h_0().border_1().border_color(theme::border()).rounded(px(4.0)).child(
                    uniform_list(
                        "backup-list-rows",
                        self.list.shown.len(),
                        cx.processor(|this, range: Range<usize>, _window, cx| {
                            #[cfg(test)]
                            this.drawn.set([this.drawn.get()[0], (range.start, range.end)]);
                            range.filter_map(|position| this.list_row(position, cx)).collect::<Vec<_>>()
                        }),
                    )
                    .size_full()
                    .track_scroll(&self.list_scroll),
                ),
            )
    }

    fn list_row(&self, position: usize, cx: &mut Context<Self>) -> Option<AnyElement> {
        let index = *self.list.shown.get(position)?;
        let item = self.list.items.get(index)?;
        let tab_id = self.tab_id;
        Some(
            div()
                .id(("backup-list-row", position))
                .h(px(ROW_HEIGHT))
                .px(px(8.0))
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(div().debug_selector(move || format!("backup-item-{position}")).child(
                    Checkbox::new(gpui::ElementId::Name(format!("backup-pick-{tab_id}-{index}").into())).checked(item.selected).on_click(cx.listener(move |this, checked: &bool, _, cx| this.set_checked(index, *checked, cx))),
                ))
                .child(div().flex_1().min_w_0().truncate().text_size(px(12.0)).child(item.label.clone()))
                .into_any_element(),
        )
    }

    fn render_archive(&self, cx: &mut Context<Self>) -> AnyElement {
        let tab_id = self.tab_id;
        let status = match &self.archive {
            None if self.mongo() => Some((t!("backup.choose_the_backup_to_restore_mongo").into_owned(), theme::text_muted())),
            None if self.firebird() => Some((t!("backup.choose_the_backup_to_restore_firebird").into_owned(), theme::text_muted())),
            None => Some((t!("backup.choose_the_backup_to_restore_a_custom").into_owned(), theme::text_muted())),
            Some(archive) => match &archive.state {
                ArchiveState::Detecting => Some((t!("backup.looking_at_the_file").into_owned(), theme::text_muted())),
                ArchiveState::Failed(message) => Some((message.clone(), theme::danger())),
                ArchiveState::Ready(kind) => Some((format!("{} \u{00B7} {}", archive.path.display(), kind.label()), theme::text())),
            },
        };
        let mut panel = div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(Button::new(("backup-file", tab_id)).debug_selector(|| "backup-choose-file".into()).label(t!("backup.choose_backup_file")).compact().on_click(cx.listener(|this, _, window, cx| this.browse_archive(false, window, cx))))
                    .when(self.postgres() || self.mongo(), |this| {
                        let label = if self.mongo() { t!("backup.choose_mongo_folder") } else { t!("backup.choose_directory_backup") };
                        this.child(Button::new(("backup-folder", tab_id)).debug_selector(|| "backup-choose-folder".into()).label(label).compact().ghost().on_click(cx.listener(|this, _, window, cx| this.browse_archive(true, window, cx))))
                    }),
            )
            .children(status.map(|(text, color)| note("backup-archive", text, color)));
        let script = self.script().is_some();
        if script || (!self.postgres() && !self.mongo() && !self.firebird()) {
            panel = panel.child(
                div()
                    .debug_selector(|| "backup-script-note".into())
                    .p(px(10.0))
                    .rounded(px(4.0))
                    .border_1()
                    .border_color(theme::border())
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(div().text_size(px(12.0)).child(if self.postgres() { t!("backup.this_is_an_sql_script") } else { t!("backup.mysql_and_mariadb_backups_are_sql") }))
                    .child(div().text_size(px(11.5)).text_color(theme::text_muted()).child(SCRIPT_REASON))
                    .when(script, |this| {
                        this.child(div().flex().child(Button::new(("backup-script", tab_id)).debug_selector(|| "backup-open-script".into()).label(t!("backup.open_in_run_sql_file")).primary().compact().on_click(cx.listener(|this, _, window, cx| this.open_script(window, cx)))))
                    }),
            );
        }
        if self.archive_for_other_server() {
            let is = |wanted: fn(&crate::backup::toc::ArchiveKind) -> bool| matches!(&self.archive, Some(archive) if matches!(&archive.state, ArchiveState::Ready(kind) if wanted(kind)));
            let text = if is(|kind| kind.is_mongo()) {
                t!("backup.this_is_a_mongodump_backup_it_restores")
            } else if is(|kind| kind.is_firebird()) {
                t!("backup.this_is_a_gbak_backup_it_restores")
            } else {
                t!("backup.this_is_a_pg_dump_archive_it_restores")
            };
            panel = panel.child(note("backup-wrong-server", text, theme::danger()));
        }
        if self.not_a_mongo_backup() {
            panel = panel.child(note("backup-not-mongo", t!("backup.this_is_not_a_mongodump_backup"), theme::danger()));
        }
        if self.not_a_firebird_backup() {
            panel = panel.child(note("backup-not-firebird", t!("backup.this_is_not_a_gbak_backup"), theme::danger()));
        }
        if self.mongo() && self.restorable().is_some() {
            panel = panel.child(note("backup-archive-note", t!("backup.mongorestore_restores_this_backup_next"), theme::text_muted()));
        }
        if self.firebird() && self.restorable().is_some() {
            panel = panel.child(note("backup-archive-note", t!("backup.gbak_restores_this_backup_next"), theme::text_muted()));
        }
        if self.postgres() && self.restorable().is_some() {
            panel = panel.child(note("backup-archive-note", t!("backup.pg_restore_restores_this_archive_next"), theme::text_muted()));
        }
        panel.into_any_element()
    }

    // ---- 2. Settings ---------------------------------------------------------------------------------------

    fn render_flag(&self, flag: Flag, cx: &mut Context<Self>) -> impl IntoElement {
        let tab_id = self.tab_id;
        let selector = flag.selector();
        let enabled = self.flag_enabled(flag, cx);
        let on = self.flag(flag) && enabled;
        div()
            .debug_selector(move || selector.into())
            .child(Checkbox::new((selector, tab_id)).label(self.flag_label(flag).into_owned()).checked(on).disabled(!enabled).on_click(cx.listener(move |this, checked: &bool, _, cx| this.toggle(flag, *checked, cx))))
    }

    fn render_settings(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab_id = self.tab_id;
        let backup = self.mode == Mode::Backup;
        let flags: Vec<AnyElement> = self.visible_flags().iter().map(|flag| self.render_flag(*flag, cx).into_any_element()).collect();
        let format = self.format(cx);
        let mut panel = div().debug_selector(|| "backup-settings-panel".into()).flex_1().min_h_0().p(px(12.0)).flex().flex_col().gap(px(12.0));
        if backup && self.postgres() {
            panel = panel.child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(12.0))
                    .child(field(t!("backup.format"), 300.0, div().debug_selector(|| "backup-format".into()).child(Select::new(&self.format_select).small().w_full())))
                    .child(field(t!("backup.content"), 220.0, div().debug_selector(|| "backup-content".into()).child(Select::new(&self.content_select).small().w_full())))
                    .when(self.shows_compression(cx), |this| this.child(field(t!("backup.compression_0_to_9"), 150.0, div().debug_selector(|| "backup-compression".into()).child(Input::new(&self.compression).small()))))
                    .when(self.shows_jobs(cx), |this| this.child(field(t!("backup.parallel_jobs"), 120.0, div().debug_selector(|| "backup-jobs".into()).child(Input::new(&self.jobs).small())))),
            );
        } else if backup && self.mongo() {
            panel = panel.child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(12.0))
                    .child(field(t!("backup.format"), 300.0, div().debug_selector(|| "backup-format".into()).child(Select::new(&self.format_select).small().w_full())))
                    .child(field(t!("backup.read_from_read_preference"), 240.0, div().debug_selector(|| "backup-read-preference".into()).child(Select::new(&self.read_preference_select).small().w_full())))
                    .child(field(t!("backup.parallel_collections"), 300.0, div().debug_selector(|| "backup-jobs".into()).child(Input::new(&self.jobs).small()))),
            );
        } else if !backup && self.shows_jobs(cx) {
            panel = panel.child(div().flex().child(field(t!("backup.parallel_jobs"), 120.0, div().debug_selector(|| "backup-jobs".into()).child(Input::new(&self.jobs).small()))));
        }
        panel = panel.child(div().debug_selector(|| "backup-flags".into()).flex().flex_col().gap(px(6.0)).children(flags));
        if self.offers_filter(cx) {
            panel = panel.child(field(t!("backup.mongo_filter_query_file"), 520.0, div().debug_selector(|| "backup-query".into()).child(Input::new(&self.query).small()))).child(note("backup-query-note", t!("backup.mongo_filter_note"), theme::text_muted()));
        }
        if !backup && self.mongo() {
            panel = panel
                .child(field(t!("backup.mongo_ns_include"), 520.0, div().debug_selector(|| "backup-ns-include".into()).child(Input::new(&self.ns_include).small())))
                .child(field(t!("backup.mongo_ns_from"), 520.0, div().debug_selector(|| "backup-ns-from".into()).child(Input::new(&self.ns_from).small())))
                .child(note("backup-ns-from-note", t!("backup.mongo_ns_from_note"), theme::text_muted()));
        }
        if !backup && self.firebird() {
            panel = panel
                .child(field(t!("backup.firebird_restore_to"), 520.0, div().debug_selector(|| "backup-restore-to".into()).child(Input::new(&self.restore_to).small())))
                .child(note("backup-restore-to-note", t!("backup.firebird_restore_to_note"), theme::text_muted()));
        }
        if backup && self.postgres() && format != PgFormat::Plain {
            panel = panel.child(note("backup-archive-flags-note", t!("backup.dropping_objects_first_and_create"), theme::text_muted()));
        }
        if backup {
            let output = self.output.as_ref().map(|path| path.display().to_string());
            let folder = (self.postgres() && format == PgFormat::Directory) || (self.mongo() && !self.mongo_archive(cx));
            let output_label = if folder { t!("backup.output_folder") } else { t!("backup.output_file") };
            panel = panel
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(output_label))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(Button::new(("backup-output", tab_id)).debug_selector(|| "backup-choose-output".into()).label(t!("backup.choose")).compact().on_click(cx.listener(|this, _, window, cx| this.choose_output(window, cx))))
                                .child(
                                    div()
                                        .debug_selector(|| "backup-output".into())
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(12.0))
                                        .text_color(if output.is_some() { theme::text() } else { theme::text_muted() })
                                        .child(output.unwrap_or_else(|| self.default_file_name(cx))),
                                ),
                        ),
                )
                .child(note("backup-output-note", t!("backup.the_backup_is_written_next_to_the"), theme::text_muted()));
        } else if self.postgres() {
            panel = panel.child(self.render_toc(cx));
        }
        panel
    }

    fn render_toc(&self, cx: &mut Context<Self>) -> AnyElement {
        match &self.toc_loading {
            Loading::Idle | Loading::Pending => note("backup-toc", t!("backup.reading_what_is_in_the_backup"), theme::text_muted()).into_any_element(),
            Loading::Failed(message) => note("backup-toc-error", message.clone(), theme::danger()).into_any_element(),
            Loading::Ready => div()
                .debug_selector(|| "backup-toc".into())
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(note("backup-toc-hint", t!("backup.what_to_restore_every_object_is"), theme::text_muted()))
                .child(self.render_checklist(cx))
                .into_any_element(),
        }
    }

    // ---- 3. Run --------------------------------------------------------------------------------------------

    fn render_run(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let body = if let Some(run) = &self.run {
            self.render_progress(run, cx).into_any_element()
        } else if let Some(report) = &self.report {
            self.render_summary(report, cx).into_any_element()
        } else {
            self.render_ready(cx).into_any_element()
        };
        div().debug_selector(|| "backup-run-panel".into()).flex_1().min_h_0().flex().flex_col().child(body)
    }

    fn render_ready(&self, cx: &gpui::App) -> impl IntoElement {
        let (tool, color) = match &self.tool {
            ToolState::Unknown | ToolState::Checking => (t!("backup.looking_for_the_tool").into_owned(), theme::text_muted()),
            ToolState::Found(found) => (t!("backup.runs", p1 = found.describe()).into_owned(), theme::text_muted()),
            ToolState::Failed(message) => (message.clone(), theme::danger()),
        };
        let line = match self.mode {
            Mode::Backup => t!("backup.a_backup_of_on_will_be_written_to", p1 = self.database(), p2 = self.connection_name(), p3 = self.output.as_ref().map_or_else(String::new, |path| path.display().to_string())).into_owned(),
            Mode::Restore => t!("backup.will_be_restored_into_on", p1 = self.archive_label(), p2 = self.database(), p3 = self.connection_name()).into_owned(),
        };
        div()
            .p(px(12.0))
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(div().debug_selector(|| "backup-ready".into()).text_size(px(12.5)).child(line))
            .child(note("backup-tool", tool, color))
            .child(note("backup-secret-note", if self.firebird() { t!("backup.firebird_the_password_is_given_to_gbak") } else { t!("backup.the_password_is_given_to_the_tool") }, theme::text_muted()))
            .when(self.firebird() && self.requires_wire_crypt(cx), |this| this.child(note("backup-wire-crypt-note", t!("backup.firebird_gbak_does_not_apply_wire_crypt"), theme::warning())))
            .when(self.mode == Mode::Restore, |this| {
                this.child(note(
                    "backup-restore-note",
                    if self.firebird() { t!("backup.firebird_restore_creates_the_database") } else { t!("backup.objects_the_backup_holds_are_created") },
                    theme::text_muted(),
                ))
            })
    }

    fn render_progress(&self, run: &Running, cx: &mut Context<Self>) -> impl IntoElement {
        let snapshot = &run.last;
        let seconds = run.started.elapsed().as_secs_f64();
        let headline = match (run.cancelling, self.mode) {
            (true, _) => t!("backup.cancelling"),
            (false, Mode::Backup) => t!("backup.backing_up"),
            (false, Mode::Restore) => t!("backup.restoring"),
        };
        let elapsed = format_duration(std::time::Duration::from_secs_f64(seconds));
        let counters = match self.mode {
            Mode::Backup => t!("backup.written_s", p1 = human_bytes(snapshot.bytes), p2 = human_bytes(if seconds > 0.0 { (snapshot.bytes as f64 / seconds) as u64 } else { 0 }), elapsed = elapsed).into_owned(),
            Mode::Restore => t!("backup.lines_from_the_tool", p1 = grouped(snapshot.lines_seen), elapsed = elapsed).into_owned(),
        };
        div()
            .flex_1()
            .min_h_0()
            .p(px(12.0))
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(div().text_size(px(13.0)).child(headline))
            .child(div().debug_selector(|| "backup-progress-bar".into()).w_full().child(Progress::new(("backup-bar", self.tab_id)).loading(true)))
            .child(
                div()
                    .debug_selector(|| "backup-progress".into())
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .text_size(px(12.0))
                    .text_color(theme::text_muted())
                    .child(counters)
                    .children(snapshot.collection.clone().map(|name| {
                        let text = match snapshot.percent {
                            Some(percent) => t!("backup.on_collection_percent", name = name, percent = percent).into_owned(),
                            None => name,
                        };
                        div().debug_selector(|| "backup-collection".into()).child(text)
                    }))
                    .when(snapshot.collections_seen > 0, |this| {
                        this.child(div().debug_selector(|| "backup-collections".into()).child(t!("backup.collections_started_and_done", done = snapshot.collections_done, seen = snapshot.collections_seen).into_owned()))
                    })
                    .children(snapshot.last.clone().map(|last| div().truncate().child(last))),
            )
            .child(self.render_log(cx))
    }

    fn render_summary(&self, report: &Report, cx: &mut Context<Self>) -> impl IntoElement {
        let (headline, color) = match (&report.outcome, report.operation) {
            (Outcome::Completed, Operation::Backup) => (t!("backup.backup_complete", p1 = human_bytes(report.bytes)).into_owned(), theme::success()),
            (Outcome::Completed, Operation::Restore) => (t!("backup.restore_finished").into_owned(), theme::success()),
            (Outcome::Cancelled, _) => (t!("backup.cancelled").into_owned(), theme::warning()),
            (Outcome::Failed(message), _) => (t!("backup.failed", message = message).into_owned(), theme::danger()),
        };
        let kept = match (&report.outcome, report.operation) {
            (Outcome::Completed, Operation::Backup) => report.output.as_ref().map(|path| t!("backup.written_to", p1 = path.display()).into_owned()),
            (Outcome::Completed, Operation::Restore) => Some(t!("backup.warnings_the_tool_printed_are_in_the").into_owned()),
            (_, Operation::Backup) => Some(t!("backup.the_unfinished_file_was_removed_an").into_owned()),
            (_, Operation::Restore) => Some(t!("backup.what_the_tool_had_restored_stays").into_owned()),
        };
        div()
            .debug_selector(|| "backup-summary".into())
            .flex_1()
            .min_h_0()
            .p(px(12.0))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(div().debug_selector(|| "backup-headline".into()).text_size(px(13.0)).text_color(color).child(headline))
            .children(kept.map(|text| div().debug_selector(|| "backup-kept".into()).text_size(px(12.0)).child(text)))
            .when(matches!(report.outcome, Outcome::Failed(_)) && !report.errors.is_empty(), |this| {
                this.child(div().debug_selector(|| "backup-errors".into()).flex().flex_col().text_size(px(11.5)).text_color(theme::danger()).children(report.errors.iter().map(|line| div().truncate().child(line.clone()))))
            })
            .children(report.leftover.clone().map(|text| div().debug_selector(|| "backup-leftover".into()).text_size(px(12.0)).text_color(theme::warning()).child(text)))
            .child(div().debug_selector(|| "backup-stats".into()).text_size(px(12.0)).text_color(theme::text_muted()).child(Self::stats_line(report)))
            .children(report.command.clone().map(|command| div().debug_selector(|| "backup-command".into()).truncate().text_size(px(11.5)).text_color(theme::text_muted()).child(command)))
            .child(self.render_log(cx))
    }

    fn stats_line(report: &Report) -> String {
        let mut parts = Vec::new();
        parts.extend(report.tool.clone());
        parts.extend(report.via.as_ref().map(|via| t!("backup.through", via = via).into_owned()));
        parts.extend(report.documents.map(|(restored, failed)| t!("backup.documents_restored_and_failed", restored = grouped(restored), failed = grouped(failed)).into_owned()));
        parts.push(format_duration(report.elapsed));
        parts.join(" \u{00B7} ")
    }

    /// The tool's output: the last lines it printed, virtualized.
    fn render_log(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = self.log.as_ref().map_or(0, |log| log.log_len());
        let dropped = self.log.as_ref().map_or(0, |log| log.snapshot().dropped);
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(div().debug_selector(|| "backup-log-title".into()).text_size(px(11.5)).text_color(theme::text_muted()).child(if dropped > 0 {
                t!("backup.output_of_the_tool_the_last_lines", p1 = grouped(rows as u64), p2 = grouped(dropped)).into_owned()
            } else {
                t!("backup.output_of_the_tool").into_owned()
            }))
            .child(
                div().debug_selector(|| "backup-log".into()).flex_1().min_h_0().border_1().border_color(theme::border()).rounded(px(4.0)).child(
                    uniform_list(
                        "backup-log-rows",
                        rows,
                        cx.processor(move |this, range: Range<usize>, _window, _cx| {
                            #[cfg(test)]
                            this.drawn.set([(range.start, range.end), this.drawn.get()[1]]);
                            let Some(log) = &this.log else { return Vec::new() };
                            let start = range.start;
                            log.range(range).into_iter().enumerate().map(|(offset, line)| log_row(start + offset, &line)).collect::<Vec<_>>()
                        }),
                    )
                    .size_full()
                    .track_scroll(&self.log_scroll),
                ),
            )
    }

    // ---- the buttons ---------------------------------------------------------------------------------------

    fn render_footer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab_id = self.tab_id;
        let button = |id: &'static str, label: String| Button::new((id, tab_id)).debug_selector(move || id.into()).label(label).compact();
        let mut buttons: Vec<AnyElement> = Vec::new();
        if let Some(run) = &self.run {
            buttons.push(button("backup-cancel", t!("backup.cancel").into_owned()).danger().disabled(run.cancelling).on_click(cx.listener(|this, _, _, cx| this.cancel(cx))).into_any_element());
        } else if self.report.is_some() {
            let again = if self.mode == Mode::Backup { t!("backup.back_up_again") } else { t!("backup.restore_another") };
            buttons.push(button("backup-save-task", t!("tasks.save_as_task").into_owned()).ghost().on_click(cx.listener(|this, _, window, cx| this.save_as_task(window, cx))).into_any_element());
            buttons.push(button("backup-again", again.into_owned()).ghost().on_click(cx.listener(|this, _, window, cx| this.again(window, cx))).into_any_element());
            buttons.push(button("backup-close", t!("backup.close").into_owned()).on_click(cx.listener(|this, _, window, cx| this.close_tab(window, cx))).into_any_element());
        } else {
            if self.step != Step::Source {
                buttons.push(button("backup-back", t!("backup.back").into_owned()).ghost().on_click(cx.listener(|this, _, _, cx| this.back(cx))).into_any_element());
            }
            match self.step {
                Step::Source => buttons.push(button("backup-next", t!("backup.next").into_owned()).primary().disabled(!self.can_leave_source()).on_click(cx.listener(|this, _, window, cx| this.next(window, cx))).into_any_element()),
                Step::Settings => buttons.push(button("backup-next", t!("backup.next").into_owned()).primary().on_click(cx.listener(|this, _, window, cx| this.next(window, cx))).into_any_element()),
                Step::Run => {
                    let ready = matches!(self.tool, ToolState::Found(_)) && self.work(cx).is_ok();
                    buttons.push(button("backup-save-task", t!("tasks.save_as_task").into_owned()).ghost().disabled(!ready).on_click(cx.listener(|this, _, window, cx| this.save_as_task(window, cx))).into_any_element());
                    buttons.push(button("backup-start", self.operation().into_owned()).primary().disabled(!ready).on_click(cx.listener(|this, _, window, cx| this.begin_run(window, cx))).into_any_element());
                }
            }
        }
        div()
            .h(px(44.0))
            .flex_shrink_0()
            .px(px(12.0))
            .flex()
            .items_center()
            .gap(px(8.0))
            .border_t_1()
            .border_color(theme::border())
            .bg(theme::chrome())
            .child(div().debug_selector(|| "backup-message".into()).flex_1().min_w_0().truncate().text_size(px(11.5)).text_color(theme::danger()).children(self.message.clone()))
            .children(buttons)
    }
}

/// One line of the log.
fn log_row(index: usize, line: &LogLine) -> AnyElement {
    let color = if line.stream == Stream::Command { theme::accent() } else { theme::text() };
    div()
        .id(("backup-log-row", index))
        .debug_selector(move || format!("backup-log-{index}"))
        .h(px(LOG_ROW_HEIGHT))
        .px(px(8.0))
        .flex()
        .items_center()
        .truncate()
        .text_size(px(11.5))
        .text_color(color)
        .child(line.text.clone())
        .into_any_element()
}

impl Render for BackupView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.poll_listing(cx);
        let tab_id = self.tab_id;
        let panel = match self.step {
            Step::Source => self.render_source(cx).into_any_element(),
            Step::Settings => self.render_settings(cx).into_any_element(),
            Step::Run => self.render_run(cx).into_any_element(),
        };
        div()
            .id(("backup-view", tab_id))
            .debug_selector(|| "backup-view".into())
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme::background())
            .text_size(px(12.0))
            .text_color(theme::text())
            .child(self.render_header(cx))
            .child(self.render_steps())
            .child(panel)
            .child(self.render_footer(cx))
    }
}
