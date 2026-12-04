//! How the test data wizard looks: the header, the steps, one panel per step, the preview grid and the footer. Everything standard is
//! a `gpui-component` control; the preview is the app's result grid, embedded.

use gpui::{Context, Window};
use gpui_component::progress::Progress;
use gpui_component::select::Select;

use super::super::data_import::run::Outcome;
use super::super::data_import::view::{grouped, human_bytes};
use super::super::*;
use super::view::{takes_params, MockView, Phase, RunningLoad, Step, PREVIEW_ROWS};

const ROW_HEIGHT: f32 = 34.0;

fn field(label: String, width: f32, control: impl IntoElement) -> Div {
    div().flex().flex_col().gap(px(3.0)).w(px(width)).child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(label)).child(control)
}

impl MockView {
    fn target_label(&self) -> String {
        if self.origin.schema.is_empty() {
            self.origin.object.clone()
        } else {
            format!("{}.{}", self.origin.schema, self.origin.object)
        }
    }

    fn render_header(&self) -> impl IntoElement {
        let detail = match &self.phase {
            Phase::Loading => t!("mock_data.reading_the_table").into_owned(),
            Phase::Failed(message) => message.clone(),
            Phase::Ready => t!("mock_data.columns_count", count = self.columns.len()).into_owned(),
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
            .child(Icon::empty().path("icons/table-properties.svg").size(px(16.0)).text_color(theme::accent()))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(div().debug_selector(|| "mock-title".into()).truncate().text_size(px(13.0)).child(t!("mock_data.header", table = self.target_label()).into_owned()))
                    .child(div().debug_selector(|| "mock-detail".into()).truncate().text_size(px(11.0)).text_color(if matches!(self.phase, Phase::Failed(_)) { theme::danger() } else { theme::text_muted() }).child(detail)),
            )
    }

    /// The red banner of a Production connection.
    fn render_banner(&self) -> impl IntoElement {
        div()
            .debug_selector(|| "mock-banner".into())
            .flex_shrink_0()
            .px(px(12.0))
            .py(px(6.0))
            .bg(theme::danger())
            .text_size(px(12.0))
            .text_color(gpui::white())
            .child(t!("mock_data.production_banner").into_owned())
    }

    fn render_steps(&self) -> impl IntoElement {
        let step = |number: &'static str, label: String, this: Step| {
            let current = self.step == this;
            let selector = format!("mock-step-{number}");
            div()
                .debug_selector(move || selector.clone())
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
            .child(step("1", t!("mock_data.step_columns").into_owned(), Step::Columns))
            .child(step("2", t!("mock_data.step_settings").into_owned(), Step::Settings))
            .child(step("3", t!("mock_data.step_run").into_owned(), Step::Run))
    }

    // ---- 1. Columns ------------------------------------------------------------------------------------------

    fn render_columns(&self) -> impl IntoElement {
        let tab_id = self.tab_id;
        let head = |label: String, width: Option<f32>| {
            let cell = div().text_size(px(11.0)).text_color(theme::text_muted()).child(label);
            match width {
                Some(width) => cell.w(px(width)).flex_shrink_0(),
                None => cell.flex_1().min_w_0(),
            }
        };
        let rows = self.columns.iter().enumerate().map(|(index, column)| {
            let note = if column.info.unique { Some(t!("mock_data.unique").into_owned()) } else { None };
            div()
                .id(("mock-column", index))
                .h(px(ROW_HEIGHT))
                .flex_shrink_0()
                .px(px(12.0))
                .flex()
                .items_center()
                .gap(px(8.0))
                .border_b_1()
                .border_color(theme::divider())
                .child(
                    div()
                        .debug_selector(move || format!("mock-name-{index}"))
                        .w(px(170.0))
                        .flex_shrink_0()
                        .truncate()
                        .text_size(px(12.0))
                        .child(column.info.name.clone()),
                )
                .child(div().debug_selector(move || format!("mock-type-{index}")).w(px(130.0)).flex_shrink_0().truncate().text_size(px(11.0)).text_color(theme::text_muted()).child(match note {
                    Some(note) => format!("{} · {note}", self.type_label(&column.info)),
                    None => self.type_label(&column.info),
                }))
                .child(div().debug_selector(move || format!("mock-gen-{index}")).w(px(190.0)).flex_shrink_0().child(Select::new(&column.select).small().w_full()))
                .child(div().debug_selector(move || format!("mock-params-{index}")).flex_1().min_w_0().child(Input::new(&column.params).small().disabled(!takes_params(column.kind))))
                .child(div().debug_selector(move || format!("mock-nulls-{index}")).w(px(70.0)).flex_shrink_0().child(Input::new(&column.nulls).small().disabled(!column.info.nullable || column.kind.omitted())))
        });
        div()
            .debug_selector(|| "mock-columns-panel".into())
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(26.0))
                    .flex_shrink_0()
                    .px(px(12.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(head(t!("mock_data.column").into_owned(), Some(170.0)))
                    .child(head(t!("mock_data.type").into_owned(), Some(130.0)))
                    .child(head(t!("mock_data.generator").into_owned(), Some(190.0)))
                    .child(head(t!("mock_data.parameters").into_owned(), None))
                    .child(head(t!("mock_data.null_percent").into_owned(), Some(70.0))),
            )
            .child(div().id(("mock-columns", tab_id)).flex_1().min_h_0().overflow_y_scroll().track_scroll(&self.columns_scroll).children(rows))
    }

    // ---- 2. Settings -----------------------------------------------------------------------------------------

    fn render_settings(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab_id = self.tab_id;
        div()
            .debug_selector(|| "mock-settings-panel".into())
            .flex_shrink_0()
            .p(px(12.0))
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_end()
                    .gap(px(12.0))
                    .child(field(t!("mock_data.rows").into_owned(), 130.0, div().debug_selector(|| "mock-count".into()).child(Input::new(&self.count).small())))
                    .child(field(t!("data_import.rows_per_batch").into_owned(), 130.0, div().debug_selector(|| "mock-batch".into()).child(Input::new(&self.batch_size).small())))
                    .child(field(t!("mock_data.seed").into_owned(), 180.0, div().debug_selector(|| "mock-seed".into()).child(Input::new(&self.seed).small())))
                    .child(div().debug_selector(|| "mock-dice".into()).child(Button::new(("mock-dice", tab_id)).label(t!("mock_data.new_seed")).compact().ghost().on_click(cx.listener(|this, _, window, cx| this.roll_seed(window, cx)))))
                    .child(field(t!("data_import.transactions").into_owned(), 210.0, div().debug_selector(|| "mock-transaction".into()).child(Select::new(&self.transaction_select).small().w_full().disabled(!self.transactions())))),
            )
            .child(div().debug_selector(|| "mock-transaction-note".into()).text_size(px(11.5)).text_color(theme::text_muted()).child(self.transactions_note()))
            .child(div().text_size(px(11.5)).text_color(theme::text_muted()).child(t!("mock_data.seed_note").into_owned()))
    }

    // ---- 3. Run ----------------------------------------------------------------------------------------------

    fn render_run(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let body = if let Some(run) = &self.run {
            self.render_progress(run).into_any_element()
        } else if let Some(report) = &self.report {
            self.render_summary(report).into_any_element()
        } else {
            self.render_ready(cx).into_any_element()
        };
        div().debug_selector(|| "mock-run-panel".into()).flex_1().min_h_0().flex().flex_col().child(body)
    }

    fn render_ready(&self, _cx: &mut Context<Self>) -> impl IntoElement {
        let (rows, batches) = match self.settings(_cx) {
            Ok((rows, settings, _)) => (rows, rows.div_ceil(settings.batch_size as u64)),
            Err(_) => (0, 0),
        };
        let generated = self.columns.iter().filter(|column| !column.kind.omitted()).count();
        div()
            .p(px(12.0))
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(div().debug_selector(|| "mock-run-summary".into()).text_size(px(12.5)).child(t!("mock_data.will_insert", rows = grouped(rows), table = self.target_label(), columns = generated, batches = grouped(batches)).into_owned()))
            .children(self.notes.iter().map(|note| div().text_size(px(11.5)).text_color(theme::warning()).child(note.clone())))
            .children(self.production.then(|| {
                field(t!("mock_data.type_the_table_name_label", table = self.origin.object).into_owned(), 320.0, div().debug_selector(|| "mock-typed-name".into()).child(Input::new(&self.typed_name).small()))
            }))
            .child(div().text_size(px(11.5)).text_color(theme::text_muted()).child(t!("mock_data.review_first").into_owned()))
    }

    fn render_progress(&self, run: &RunningLoad) -> impl IntoElement {
        let snapshot = run.last;
        let seconds = run.started.elapsed().as_secs_f64();
        let rate = if seconds > 0.0 { snapshot.inserted as f64 / seconds } else { 0.0 };
        let fraction = if run.total > 0 { (snapshot.rows_read as f32 / run.total as f32).clamp(0.0, 1.0) } else { 0.0 };
        let batches_done = (snapshot.inserted / run.batch).min(run.batches);
        div()
            .p(px(12.0))
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(div().text_size(px(13.0)).child(if run.cancelling { t!("data_import.cancelling") } else { t!("mock_data.generating") }))
            .child(div().debug_selector(|| "mock-progress-bar".into()).w_full().child(Progress::new(("mock-bar", self.tab_id)).value(fraction * 100.0)))
            .child(
                div()
                    .debug_selector(|| "mock-progress".into())
                    .text_size(px(12.0))
                    .text_color(theme::text_muted())
                    .child(t!("mock_data.progress", made = grouped(snapshot.rows_read), total = grouped(run.total), rate = grouped(rate as u64), batches = grouped(batches_done), of = grouped(run.batches), seconds = format!("{seconds:.0}")).into_owned()),
            )
    }

    fn render_summary(&self, report: &super::super::data_import::run::Report) -> impl IntoElement {
        let (headline, color) = match &report.outcome {
            Outcome::Completed => (t!("mock_data.inserted", rows = grouped(report.inserted), table = self.target_label()).into_owned(), theme::success()),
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
        div()
            .debug_selector(|| "mock-summary".into())
            .p(px(12.0))
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(div().debug_selector(|| "mock-headline".into()).text_size(px(13.0)).text_color(color).child(headline))
            .children((!kept.is_empty()).then(|| div().debug_selector(|| "mock-kept".into()).text_size(px(12.0)).child(kept)))
            .child(div().debug_selector(|| "mock-stats".into()).text_size(px(12.0)).text_color(theme::text_muted()).child(t!("mock_data.stats", inserted = grouped(report.inserted), seconds = format!("{:.1}", report.elapsed.as_secs_f64()), rate = grouped(report.rows_per_second() as u64), bytes = human_bytes(report.bytes)).into_owned()))
            .children((report.uncertain > 0).then(|| {
                div().debug_selector(|| "mock-uncertain".into()).text_size(px(12.0)).text_color(theme::warning()).child(t!("data_import.rows_may_or_may_not_have_been_saved", p1 = grouped(report.uncertain), s = crate::i18n::inflect(report.uncertain, "", "s")).into_owned())
            }))
    }

    // ---- the buttons -----------------------------------------------------------------------------------------

    fn render_footer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab_id = self.tab_id;
        let button = |id: &'static str, label: String| Button::new((id, tab_id)).debug_selector(move || id.into()).label(label).compact();
        let mut buttons: Vec<AnyElement> = Vec::new();
        if let Some(run) = &self.run {
            buttons.push(button("mock-cancel", t!("mock_data.cancel").into_owned()).danger().disabled(run.cancelling).on_click(cx.listener(|this, _, _, cx| this.cancel(cx))).into_any_element());
        } else if self.report.is_some() {
            buttons.push(button("mock-again", t!("mock_data.generate_more").into_owned()).ghost().on_click(cx.listener(|this, _, window, cx| this.again(window, cx))).into_any_element());
            buttons.push(button("mock-close", t!("data_import.close").into_owned()).primary().on_click(cx.listener(|this, _, window, cx| this.close_tab(window, cx))).into_any_element());
        } else {
            if self.step != Step::Columns {
                buttons.push(button("mock-back", t!("data_import.back").into_owned()).ghost().on_click(cx.listener(|this, _, _, cx| this.back(cx))).into_any_element());
            }
            match self.step {
                Step::Columns | Step::Settings => buttons.push(button("mock-next", t!("data_import.next").into_owned()).primary().disabled(!self.ready_to_go_on()).on_click(cx.listener(|this, _, window, cx| this.next(window, cx))).into_any_element()),
                Step::Run => buttons.push(button("mock-review", if self.mongo.is_some() { t!("mock_data.review_documents") } else { t!("mock_data.review_sql") }.into_owned()).primary().on_click(cx.listener(|this, _, window, cx| this.review(window, cx))).into_any_element()),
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
            .child(div().debug_selector(|| "mock-message".into()).flex_1().min_w_0().truncate().text_size(px(11.5)).text_color(theme::danger()).children(self.message.clone()))
            .children(buttons)
    }
}

impl Render for MockView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tab_id = self.tab_id;
        let showing_rows = matches!(self.phase, Phase::Ready) && self.step != Step::Run && self.run.is_none();
        let preview = showing_rows.then(|| self.root.update(cx, |root, root_cx| root.embed_tab_results(tab_id, root_cx)).ok()).flatten();
        let panel = match (&self.phase, self.step) {
            (Phase::Loading, _) => div().p(px(12.0)).text_color(theme::text_muted()).child(t!("mock_data.reading_the_table").into_owned()).into_any_element(),
            (Phase::Failed(message), _) => div().debug_selector(|| "mock-failed".into()).p(px(12.0)).text_color(theme::danger()).child(message.clone()).into_any_element(),
            (Phase::Ready, Step::Columns) => self.render_columns().into_any_element(),
            (Phase::Ready, Step::Settings) => self.render_settings(cx).into_any_element(),
            (Phase::Ready, Step::Run) => self.render_run(cx).into_any_element(),
        };
        let preview_height = if self.step == Step::Columns { Some(px(190.0)) } else { None };
        div()
            .id(("mock-view", tab_id))
            .debug_selector(|| "mock-view".into())
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme::background())
            .text_size(px(12.0))
            .text_color(theme::text())
            .child(self.render_header())
            .children(self.production.then(|| self.render_banner()))
            .child(self.render_steps())
            .child(panel)
            .children(preview.map(|preview| {
                let frame = div()
                    .debug_selector(|| "mock-preview".into())
                    .min_h(px(120.0))
                    .flex()
                    .flex_col()
                    .border_t_1()
                    .border_color(theme::border())
                    .child(ui::section_header(t!("mock_data.preview", rows = PREVIEW_ROWS)))
                    .child(div().flex_1().min_h_0().flex().child(preview));
                match preview_height {
                    Some(height) => frame.h(height).flex_shrink_0(),
                    None => frame.flex_1(),
                }
            }))
            .child(self.render_footer(cx))
    }
}
