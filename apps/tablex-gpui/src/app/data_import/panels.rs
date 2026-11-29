//! How the import wizard looks: the header and the steps, one panel per step and the footer with the
//! buttons. Everything standard is a `gpui-component` control (`Select`, `Input`, `Checkbox`, `Button`, the
//! caret menu, `Progress`); the preview is the app's result grid, embedded.

use gpui::{Context, Window};
use gpui_component::progress::Progress;
use gpui_component::select::Select;

use super::super::*;
use super::run::{LoadSettings, Outcome, ERROR_LOG_CAP};
use super::view::{grouped, human_bytes, FormatChoice, ImportView, SampleState, Step, TargetsState};

const ROW_HEIGHT: f32 = 34.0;
const ERROR_ROW_HEIGHT: f32 = 22.0;

/// A labelled field of the option panels.
fn field(label: &'static str, width: f32, control: impl IntoElement) -> Div {
    div().flex().flex_col().gap(px(3.0)).w(px(width)).child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(label)).child(control)
}

impl ImportView {
    fn target_label(&self) -> String {
        let place = if self.origin.schema.is_empty() { self.origin.database.clone() } else { self.origin.schema.clone() };
        if self.new_table && !self.created {
            t!("data_import.a_new_table_in", place = place).into_owned()
        } else if self.origin.schema.is_empty() {
            self.origin.object.clone()
        } else {
            format!("{}.{}", self.origin.schema, self.origin.object)
        }
    }

    fn file_label(&self) -> String {
        self.path.as_ref().and_then(|path| path.file_name()).map_or_else(|| t!("data_import.no_file_chosen").into_owned(), |name| name.to_string_lossy().into_owned())
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab_id = self.tab_id;
        let detail = match &self.sample {
            SampleState::Ready(sample) => t!("data_import.columns", p1 = self.file_label(), p2 = human_bytes(sample.file_size), p3 = sample.columns.len(), p4 = if sample.more { t!("data_import.preview_of_the_first", p1 = super::tab::PREVIEW_ROWS).into_owned() } else { t!("data_import.rows", p1 = sample.rows.len(), s = crate::i18n::inflect(sample.rows.len(), "", "s")).into_owned() }).into_owned(),
            _ => self.file_label(),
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
            .child(Icon::empty().path("icons/folder-input.svg").size(px(16.0)).text_color(theme::accent()))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(div().debug_selector(|| "import-title".into()).truncate().text_size(px(13.0)).child(t!("data_import.import_data_into", p1 = self.target_label()).into_owned()))
                    .child(div().debug_selector(|| "import-file".into()).truncate().text_size(px(11.0)).text_color(theme::text_muted()).child(detail)),
            )
            .child(
                Button::new(("import-browse", tab_id))
                    .debug_selector(|| "import-browse".into())
                    .label(t!("data_import.choose_file"))
                    .compact()
                    .ghost()
                    .disabled(self.run.is_some())
                    .on_click(cx.listener(|this, _, window, cx| this.browse(window, cx))),
            )
    }

    fn render_steps(&self) -> impl IntoElement {
        let step = |number: &'static str, label: &'static str, this: Step| {
            let current = self.step == this;
            div()
                .debug_selector(move || format!("import-step-{}", label.to_lowercase()))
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
            .child(step("1", tstatic!("data_import.source"), Step::Source))
            .child(step("2", tstatic!("data_import.mapping"), Step::Mapping))
            .child(step("3", tstatic!("data_import.load"), Step::Load))
    }

    // ---- 1. Source -----------------------------------------------------------------------------------------

    fn render_source(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab_id = self.tab_id;
        let json = self.format == FormatChoice::Json;
        let custom = self.format == FormatChoice::Custom;
        let toggle = |id: &'static str, label: &'static str, checked: bool, apply: fn(&mut ImportView, bool)| {
            div().debug_selector(move || id.into()).pt(px(16.0)).child(Checkbox::new((id, tab_id)).label(label).checked(checked).on_click(cx.listener(move |this, checked: &bool, window, cx| {
                apply(this, *checked);
                this.options_changed(window, cx);
            })))
        };
        let status = match &self.sample {
            SampleState::NoFile => Some((t!("data_import.choose_the_file_to_import").into_owned(), theme::text_muted())),
            SampleState::Reading => Some((t!("data_import.reading_the_file").into_owned(), theme::text_muted())),
            SampleState::Failed(message) => Some((message.clone(), theme::danger())),
            SampleState::Ready(sample) if !sample.bad.is_empty() => Some((
                t!("data_import.of_the_first_rows_cannot_be_read_for", p1 = sample.bad.len(), p2 = sample.bad[0].number, p3 = sample.bad[0].problem).into_owned(),
                theme::warning(),
            )),
            SampleState::Ready(_) => None,
        };
        div()
            .debug_selector(|| "import-source-panel".into())
            .flex_shrink_0()
            .px(px(12.0))
            .py(px(10.0))
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(10.0))
                    .child(field(tstatic!("data_import.format"), 230.0, div().debug_selector(|| "import-format".into()).child(Select::new(&self.format_select).small().w_full())))
                    .child(field(tstatic!("data_import.encoding"), 230.0, div().debug_selector(|| "import-encoding".into()).child(Select::new(&self.encoding_select).small().w_full())))
                    .when(custom, |this| this.child(field(tstatic!("data_import.delimiter"), 70.0, div().debug_selector(|| "import-delimiter".into()).child(Input::new(&self.delimiter).small()))))
                    .when(!json, |this| {
                        this.child(field(tstatic!("data_import.quote"), 60.0, div().debug_selector(|| "import-quote".into()).child(Input::new(&self.quote).small())))
                            .child(field(tstatic!("data_import.escape"), 100.0, div().debug_selector(|| "import-escape".into()).child(Input::new(&self.escape).small())))
                            .child(field(tstatic!("data_import.skip_lines"), 70.0, div().debug_selector(|| "import-skip".into()).child(Input::new(&self.skip_lines).small())))
                            .child(toggle("import-header", tstatic!("data_import.first_row_is_the_header"), self.header, |this, checked| this.header = checked))
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(10.0))
                    .child(field(tstatic!("data_import.null_text"), 120.0, div().debug_selector(|| "import-null-text".into()).child(Input::new(&self.null_text).small())))
                    .child(toggle("import-empty-null", tstatic!("data_import.empty_is_null"), self.empty_null, |this, checked| this.empty_null = checked))
                    .child(toggle("import-trim", tstatic!("data_import.trim_spaces"), self.trim, |this, checked| this.trim = checked))
                    .child(field(tstatic!("data_import.numbers"), 150.0, div().debug_selector(|| "import-decimal".into()).child(Select::new(&self.decimal_select).small().w_full())))
                    .child(field(tstatic!("data_import.date_format"), 130.0, div().debug_selector(|| "import-date-format".into()).child(Input::new(&self.date_format).small())))
                    .child(field(tstatic!("data_import.timestamp_format"), 170.0, div().debug_selector(|| "import-timestamp-format".into()).child(Input::new(&self.timestamp_format).small()))),
            )
            .children(status.map(|(text, color)| div().debug_selector(|| "import-source-status".into()).text_size(px(11.5)).text_color(color).child(text)))
    }

    // ---- 2. Mapping ----------------------------------------------------------------------------------------

    fn render_mapping(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let intro = if self.new_table {
            t!("data_import.a_new_table_is_created_from_the")
        } else {
            t!("data_import.each_column_of_the_file_goes_to_a")
        };
        let general: Vec<String> = self.notes.iter().filter(|note| note.source.is_none()).map(|note| note.message.clone()).collect();
        let body = match (&self.targets, self.ready_sample()) {
            (TargetsState::Loading, _) => div().p(px(12.0)).text_color(theme::text_muted()).child(t!("data_import.reading_the_columns_of_the_table")).into_any_element(),
            (TargetsState::Failed(message), _) => div().debug_selector(|| "import-targets-error".into()).p(px(12.0)).text_color(theme::danger()).child(message.clone()).into_any_element(),
            (_, None) => div().p(px(12.0)).text_color(theme::text_muted()).child(t!("data_import.choose_a_file_first")).into_any_element(),
            (_, Some(sample)) => {
                let rows = if self.new_table { self.new_columns.len() } else { sample.columns.len() };
                uniform_list(
                    "import-mapping-rows",
                    rows,
                    cx.processor(|this, range: Range<usize>, window, cx| range.map(|index| this.mapping_row(index, window, cx)).collect::<Vec<_>>()),
                )
                .flex_1()
                .min_h_0()
                .track_scroll(&self.mapping_scroll)
                .into_any_element()
            }
        };
        div()
            .debug_selector(|| "import-mapping-panel".into())
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(div().px(px(12.0)).pt(px(8.0)).pb(px(4.0)).text_size(px(11.5)).text_color(theme::text_muted()).child(intro))
            .when(self.new_table, |this| {
                this.child(
                    div().px(px(12.0)).pb(px(6.0)).flex().items_center().gap(px(8.0)).child(div().w(px(80.0)).text_size(px(11.5)).child(t!("data_import.table_name"))).child(
                        div().debug_selector(|| "import-new-name".into()).w(px(280.0)).child(Input::new(&self.new_name).small().disabled(self.created)),
                    ).when(self.created, |this| this.child(div().text_size(px(11.5)).text_color(theme::success()).child("created"))),
                )
            })
            .child(div().flex_1().min_h_0().flex().flex_col().child(body))
            .children((!general.is_empty()).then(|| {
                div().flex_shrink_0().px(px(12.0)).py(px(4.0)).flex().flex_col().gap(px(2.0)).children(general.into_iter().enumerate().map(|(index, message)| {
                    div().debug_selector(move || format!("import-note-general-{index}")).text_size(px(11.5)).text_color(theme::warning()).child(message)
                }))
            }))
    }

    /// One row of the mapping, for the column `index` of the file.
    fn mapping_row(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let tab_id = self.tab_id;
        let sample = self.ready_sample();
        let source = sample.as_ref().and_then(|sample| sample.columns.get(index).cloned()).unwrap_or_default();
        let note = self.notes.iter().find(|note| note.source == Some(index)).map(|note| note.message.clone());
        let name = div().w(px(150.0)).flex_shrink_0().truncate().text_size(px(12.0)).child(source);
        let note_cell = div().debug_selector(move || format!("import-map-note-{index}")).flex_1().min_w_0().truncate().text_size(px(11.0)).text_color(theme::warning()).children(note);
        let row = div().id(("import-map-row", index)).h(px(ROW_HEIGHT)).px(px(12.0)).flex().items_center().gap(px(8.0));
        if self.new_table {
            let (Some(column), Some((name_input, type_input))) = (self.new_columns.get(index).map(|column| column.include), self.ensure_new_inputs(index, window, cx)) else {
                return row.into_any_element();
            };
            let (include, locked) = (column, self.created);
            let types: Vec<&'static str> = self.dialect.common_types().to_vec();
            let type_menu_input = type_input.clone();
            return row
                .child(div().debug_selector(move || format!("import-include-{index}")).child(
                    Checkbox::new(gpui::ElementId::Name(format!("import-include-{tab_id}-{index}").into())).checked(include).disabled(locked).on_click(cx.listener(move |this, checked: &bool, _, cx| this.set_include(index, *checked, cx))),
                ))
                .child(name)
                .child(div().debug_selector(move || format!("import-new-column-{index}")).w(px(170.0)).child(Input::new(&name_input).small().disabled(locked || !include)))
                .child(
                    div().flex().items_center().gap(px(2.0)).child(div().debug_selector(move || format!("import-new-type-{index}")).w(px(150.0)).child(Input::new(&type_input).small().disabled(locked || !include))).child(
                        Button::new(gpui::ElementId::Name(format!("import-new-types-{tab_id}-{index}").into()))
                            .icon(IconName::ChevronDown)
                            .ghost()
                            .compact()
                            .disabled(locked || !include)
                            .tooltip(t!("data_import.common_types"))
                            .dropdown_menu(move |menu, _, _| {
                                types.iter().fold(menu, |menu, &data_type| {
                                    let type_input = type_menu_input.clone();
                                    menu.item(PopupMenuItem::new(data_type).on_click(move |_, window, cx| type_input.update(cx, |state, cx| state.set_value(data_type, window, cx))))
                                })
                            }),
                    ),
                )
                .child(note_cell)
                .into_any_element();
        }
        let Some(select) = self.ensure_map_select(index, window, cx) else { return row.into_any_element() };
        let target_type = self
            .assignments
            .get(index)
            .copied()
            .flatten()
            .and_then(|target| self.targets().get(target).map(|target| target.data_type.clone()))
            .unwrap_or_default();
        row.child(name)
            .child(Icon::new(IconName::ArrowRight).size(px(12.0)).text_color(theme::text_faint()))
            .child(div().debug_selector(move || format!("import-map-{index}")).w(px(240.0)).child(Select::new(&select).small().w_full().menu_max_h(px(260.0))))
            .child(div().debug_selector(move || format!("import-map-type-{index}")).w(px(130.0)).flex_shrink_0().truncate().text_size(px(11.0)).text_color(theme::type_text()).child(target_type))
            .child(note_cell)
            .into_any_element()
    }

    // ---- 3. Load -------------------------------------------------------------------------------------------

    fn render_load(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let body = if let Some(run) = &self.run {
            self.render_progress(run).into_any_element()
        } else if let Some(report) = &self.report {
            self.render_summary(report, cx).into_any_element()
        } else {
            self.render_settings().into_any_element()
        };
        div().debug_selector(|| "import-load-panel".into()).flex_1().min_h_0().flex().flex_col().child(body)
    }

    fn render_settings(&self) -> impl IntoElement {
        let mapped = self.mapped_count();
        let columns = match self.ready_sample() {
            Some(sample) => sample.columns.len(),
            None => 0,
        };
        let problems = self.notes.len();
        let transactions = self.transactions();
        div()
            .p(px(12.0))
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(
                div().debug_selector(|| "import-load-summary".into()).text_size(px(12.5)).child(t!("data_import.will_be_loaded_into_of_columns", p1 = self.file_label(), p2 = self.target_label(), p3 = if self.new_table && !self.created { t!("data_import.the_table_is_created_first").into_owned() } else { String::new() }, mapped = mapped, columns = columns).into_owned()),
            )
            .children((problems > 0).then(|| {
                div().debug_selector(|| "import-load-problems".into()).text_size(px(11.5)).text_color(theme::warning()).child(t!("data_import.possible_problem_found_in_the_preview", p1 = crate::i18n::inflect(problems, "", "s"), problems = problems).into_owned())
            }))
            .when(self.new_table && !self.created, |this| {
                this.child(
                    div().flex().items_center().gap(px(10.0)).child(
                        div().text_size(px(12.0)).text_color(theme::text_muted()).child(t!("data_import.the_table_does_not_exist_yet_its_sql")),
                    ),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(12.0))
                    .child(field(tstatic!("data_import.rows_per_batch"), 130.0, div().debug_selector(|| "import-batch".into()).child(Input::new(&self.batch_size).small())))
                    .child(field(tstatic!("data_import.transactions"), 210.0, div().debug_selector(|| "import-transaction".into()).child(Select::new(&self.transaction_select).small().w_full().disabled(!transactions))))
                    .child(field(tstatic!("data_import.when_a_row_is_refused"), 230.0, div().debug_selector(|| "import-on-error".into()).child(Select::new(&self.on_error_select).small().w_full()))),
            )
            .child(div().debug_selector(|| "import-transaction-note".into()).text_size(px(11.5)).text_color(theme::text_muted()).child(
                self.no_transactions_note().unwrap_or_else(|| {
                    t!("data_import.commit_every_batch_keeps_the_batches").into_owned()
                }),
            ))
            .child(div().text_size(px(11.5)).text_color(theme::text_muted()).child(t!("data_import.rows_are_inserted_in_batches_of_up_to", p1 = grouped(LoadSettings::MAX_BATCH as u64)).into_owned()))
    }

    fn render_progress(&self, run: &super::view::RunningLoad) -> impl IntoElement {
        let snapshot = run.last;
        let seconds = run.started.elapsed().as_secs_f64();
        let rate = if seconds > 0.0 { snapshot.inserted as f64 / seconds } else { 0.0 };
        let fraction = if run.total_bytes > 0 { (snapshot.bytes as f32 / run.total_bytes as f32).clamp(0.0, 1.0) } else { 0.0 };
        div()
            .p(px(12.0))
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(div().text_size(px(13.0)).child(if run.cancelling { t!("data_import.cancelling") } else { t!("data_import.importing") }))
            .child(div().debug_selector(|| "import-progress-bar".into()).w_full().child(Progress::new(("import-bar", self.tab_id)).value(fraction * 100.0)))
            .child(
                div().debug_selector(|| "import-progress".into()).flex().flex_col().gap(px(3.0)).text_size(px(12.0)).text_color(theme::text_muted())
                    .child(t!("data_import.rows_read_inserted_skipped", p1 = grouped(snapshot.rows_read), s = crate::i18n::inflect(snapshot.rows_read, "", "s"), p2 = grouped(snapshot.inserted), p3 = grouped(snapshot.skipped)).into_owned())
                    .child(t!("data_import.bytes_of_read_rate", p1 = human_bytes(snapshot.bytes), p2 = human_bytes(run.total_bytes), p3 = grouped(rate as u64), p4 = format!("{seconds:.0}")).into_owned()),
            )
    }

    fn render_summary(&self, report: &super::run::Report, cx: &mut Context<Self>) -> impl IntoElement {
        let (headline, color) = match &report.outcome {
            Outcome::Completed if report.errors_total == 0 => (t!("data_import.imported_rows_into", p1 = grouped(report.inserted), s = crate::i18n::inflect(report.inserted, "", "s"), p2 = self.target_label()).into_owned(), theme::success()),
            Outcome::Completed => (t!("data_import.imported_rows_into_skipped", p1 = grouped(report.inserted), s = crate::i18n::inflect(report.inserted, "", "s"), p2 = self.target_label(), p3 = grouped(report.errors_total)).into_owned(), theme::warning()),
            Outcome::Stopped(reason) => (t!("data_import.stopped", reason = reason).into_owned(), theme::danger()),
            Outcome::Cancelled => (t!("data_import.cancelled").into_owned(), theme::warning()),
            Outcome::Failed(message) => (t!("data_import.failed", message = message).into_owned(), theme::danger()),
        };
        let kept = match (&report.outcome, report.rolled_back) {
            (_, rolled) if rolled > 0 => t!("data_import.the_transaction_was_rolled_back_none", p1 = grouped(rolled), s = crate::i18n::inflect(rolled, "", "s"), were = crate::i18n::inflect(rolled, "was", "were")).into_owned(),
            (Outcome::Completed, _) => String::new(),
            _ if report.uncertain > 0 && report.inserted == 0 => String::new(),
            _ if report.inserted > 0 => t!("data_import.rows_were_already_committed_and_stay", p1 = grouped(report.inserted), s = crate::i18n::inflect(report.inserted, "", "s"), were = crate::i18n::inflect(report.inserted, "was", "were"), stay = crate::i18n::inflect(report.inserted, "stays", "stay")).into_owned(),
            _ => t!("data_import.no_rows_were_added").into_owned(),
        };
        let errors = report.errors.clone();
        let more = report.errors_total.saturating_sub(errors.len() as u64);
        div()
            .debug_selector(|| "import-summary".into())
            .flex_1()
            .min_h_0()
            .p(px(12.0))
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(div().debug_selector(|| "import-headline".into()).text_size(px(13.0)).text_color(color).child(headline))
            .children((!kept.is_empty()).then(|| div().debug_selector(|| "import-kept".into()).text_size(px(12.0)).child(kept)))
            .child(div().debug_selector(|| "import-stats".into()).text_size(px(12.0)).text_color(theme::text_muted()).child(stats_line(report)))
            .children((report.uncertain > 0).then(|| {
                div().debug_selector(|| "import-uncertain".into()).text_size(px(12.0)).text_color(theme::warning()).child(t!("data_import.rows_may_or_may_not_have_been_saved", p1 = grouped(report.uncertain), s = crate::i18n::inflect(report.uncertain, "", "s")).into_owned())
            }))
            .children((!errors.is_empty()).then(|| {
                let count = errors.len();
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(div().text_size(px(11.5)).text_color(theme::text_muted()).child(t!("data_import.rows_left_out", p1 = if more > 0 { t!("data_import.the_first_of", p1 = grouped(report.errors_total), ERROR_LOG_CAP = ERROR_LOG_CAP).into_owned() } else { String::new() }).into_owned()))
                    .child(
                        div().debug_selector(|| "import-errors".into()).flex_1().min_h_0().border_1().border_color(theme::border()).rounded(px(4.0)).child(
                            uniform_list(
                                "import-error-rows",
                                count,
                                cx.processor(move |this, range: Range<usize>, _window, _cx| {
                                    range
                                        .filter_map(|index| {
                                            let error = this.report.as_ref()?.errors.get(index)?;
                                            Some(
                                                div()
                                                    .id(("import-error", index))
                                                    .debug_selector(move || format!("import-error-{index}"))
                                                    .h(px(ERROR_ROW_HEIGHT))
                                                    .px(px(8.0))
                                                    .flex()
                                                    .items_center()
                                                    .truncate()
                                                    .text_size(px(11.5))
                                                    .child(error.to_string())
                                                    .into_any_element(),
                                            )
                                        })
                                        .collect::<Vec<_>>()
                                }),
                            )
                            .size_full()
                            .track_scroll(&self.errors_scroll),
                        ),
                    )
            }))
    }

    // ---- the buttons ---------------------------------------------------------------------------------------

    fn render_footer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab_id = self.tab_id;
        let button = |id: &'static str, label: &'static str| Button::new((id, tab_id)).debug_selector(move || id.into()).label(label).compact();
        let mut buttons: Vec<AnyElement> = Vec::new();
        if self.run.is_some() {
            let cancelling = self.run.as_ref().is_some_and(|run| run.cancelling);
            buttons.push(button("import-cancel", tstatic!("data_import.cancel_import")).danger().disabled(cancelling).on_click(cx.listener(|this, _, _, cx| this.cancel(cx))).into_any_element());
        } else if self.report.is_some() {
            buttons.push(button("import-again", tstatic!("data_import.import_another_file")).ghost().on_click(cx.listener(|this, _, window, cx| this.again(window, cx))).into_any_element());
            buttons.push(button("import-close", tstatic!("data_import.close")).primary().on_click(cx.listener(|this, _, window, cx| this.close_tab(window, cx))).into_any_element());
        } else {
            if self.step != Step::Source {
                buttons.push(button("import-back", tstatic!("data_import.back")).ghost().on_click(cx.listener(|this, _, _, cx| this.back(cx))).into_any_element());
            }
            match self.step {
                Step::Source => buttons.push(button("import-next", tstatic!("data_import.next")).primary().disabled(!self.can_leave_source()).on_click(cx.listener(|this, _, window, cx| this.next(window, cx))).into_any_element()),
                Step::Mapping => buttons.push(button("import-next", tstatic!("data_import.next")).primary().disabled(!self.can_leave_mapping()).on_click(cx.listener(|this, _, window, cx| this.next(window, cx))).into_any_element()),
                Step::Load if self.new_table && !self.created => {
                    buttons.push(button("import-create", tstatic!("data_import.create_table")).primary().on_click(cx.listener(|this, _, window, cx| this.create_table(window, cx))).into_any_element())
                }
                Step::Load => buttons.push(button("import-start", tstatic!("data_import.import")).primary().on_click(cx.listener(|this, _, window, cx| this.begin_load(window, cx))).into_any_element()),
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
            .child(div().debug_selector(|| "import-message".into()).flex_1().min_w_0().truncate().text_size(px(11.5)).text_color(theme::danger()).children(self.message.clone()))
            .children(buttons)
    }
}

/// The numbers of a finished load: what is in the table, and (apart) what a rollback took out again.
fn stats_line(report: &super::run::Report) -> String {
    format!(
        "{} rows read \u{00B7} {} inserted \u{00B7} {}{} skipped \u{00B7} {} read in {:.1} s \u{00B7} {} rows/s",
        grouped(report.rows_read),
        grouped(report.inserted),
        if report.rolled_back > 0 { t!("data_import.rolled_back", p1 = grouped(report.rolled_back)).into_owned() } else { String::new() },
        grouped(report.errors_total),
        human_bytes(report.bytes),
        report.elapsed.as_secs_f64(),
        grouped(report.rows_per_second() as u64)
    )
}

impl Render for ImportView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.describe_pending) {
            self.load_targets(window, cx);
        }
        let tab_id = self.tab_id;
        let preview = (self.step != Step::Load && self.run.is_none() && matches!(self.sample, SampleState::Ready(_)))
            .then(|| self.root.update(cx, |root, root_cx| root.embed_tab_results(tab_id, root_cx)).ok())
            .flatten();
        let panel = match self.step {
            Step::Source => self.render_source(cx).into_any_element(),
            Step::Mapping => self.render_mapping(cx).into_any_element(),
            Step::Load => self.render_load(cx).into_any_element(),
        };
        let preview_height = if self.step == Step::Mapping { Some(px(190.0)) } else { None };
        div()
            .id(("import-view", tab_id))
            .debug_selector(|| "import-view".into())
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
            .children(preview.map(|preview| {
                let frame = div()
                    .debug_selector(|| "import-preview".into())
                    .min_h(px(120.0))
                    .flex()
                    .flex_col()
                    .border_t_1()
                    .border_color(theme::border())
                    .child(ui::section_header(t!("data_import.preview")))
                    .child(div().flex_1().min_h_0().flex().child(preview));
                match preview_height {
                    Some(height) => frame.h(height).flex_shrink_0(),
                    None => frame.flex_1(),
                }
            }))
            .child(self.render_footer(cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::data_import::run::Report;

    fn report(inserted: u64, rolled_back: u64) -> Report {
        Report {
            outcome: Outcome::Completed,
            inserted,
            rolled_back,
            skipped: 0,
            rows_read: 1500,
            errors: Vec::new(),
            errors_total: 0,
            uncertain: 0,
            bytes: 2048,
            elapsed: std::time::Duration::from_secs(1),
        }
    }

    #[test]
    fn the_stats_say_inserted_for_what_stays_and_rolled_back_for_what_does_not() {
        let kept = stats_line(&report(1500, 0));
        assert!(kept.contains("1,500 inserted") && !kept.contains("rolled back"), "{kept}");
        let undone = stats_line(&report(0, 1200));
        assert!(undone.contains("0 inserted") && undone.contains("1,200 rolled back"), "{undone}");
        assert!(!undone.contains("1,200 inserted"), "{undone}");
    }
}
