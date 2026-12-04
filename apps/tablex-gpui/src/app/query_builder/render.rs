//! The Query Builder tab as it is drawn: the toolbar, the canvas, the design grid, the generated SQL and, once it has run, the results.

use super::super::command_palette::CompareFrom;
use super::super::*;
use super::view::QueryBuilderView;

const SQL_HEIGHT: f32 = 132.0;
const SQL_HEIGHT_RAN: f32 = 96.0;

impl QueryBuilderView {
    fn toolbar(&self, cx: &mut Context<Self>) -> Div {
        let tab_id = self.tab_id;
        let runnable = self.sql.is_ok();
        let button = |id: &'static str, label: String| Button::new((id, tab_id)).label(label).with_size(Size::Small).compact().ghost().debug_selector(move || id.into());
        div()
            .debug_selector(|| "qb-toolbar".into())
            .h(px(theme::HEADER_HEIGHT + 8.0))
            .flex_shrink_0()
            .px(px(12.0))
            .flex()
            .items_center()
            .gap(px(10.0))
            .border_b_1()
            .border_color(theme::border())
            .bg(theme::chrome())
            .child(
                button("qb-add-table", t!("query_builder.add_table").into_owned())
                    .icon(Icon::empty().path("icons/plus.svg").size(px(12.0)))
                    .on_click(cx.listener(|this, _, window, cx| this.pick_table(window, cx))),
            )
            .child(button("qb-fit", t!("query_builder.fit").into_owned()).on_click(cx.listener(|this, _, _, cx| {
                this.needs_fit = true;
                this.auto_fit = true;
                cx.notify();
            })))
            .child(div().w(px(1.0)).h(px(16.0)).bg(theme::border()))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(div().debug_selector(|| "qb-distinct".into()).child(Switch::new(("qb-distinct", tab_id)).checked(self.builder.distinct).on_click(cx.listener(|this, checked: &bool, _, cx| this.set_distinct(*checked, cx)))))
                    .child(div().text_size(px(12.0)).child("DISTINCT")),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(div().debug_selector(|| "qb-limit-switch".into()).child(Switch::new(("qb-limit-switch", tab_id)).checked(self.limit_on).on_click(cx.listener(|this, checked: &bool, _, cx| this.set_limit_on(*checked, cx)))))
                    .child(div().text_size(px(12.0)).child(if self.engine.top() { "TOP" } else { "LIMIT" }))
                    .child(div().debug_selector(|| "qb-limit".into()).w(px(80.0)).child(Input::new(&self.limit_input).small().disabled(!self.limit_on))),
            )
            .child(div().flex_1())
            .child(
                button("qb-open-editor", t!("query_builder.open_in_editor").into_owned())
                    .icon(Icon::empty().path("icons/square-terminal.svg").size(px(12.0)))
                    .outline()
                    .disabled(!runnable)
                    .on_click(cx.listener(|this, _, _, cx| this.open_in_editor(cx))),
            )
            .child(
                button("qb-run", t!("query_builder.run").into_owned())
                    .icon(Icon::empty().path("icons/play.svg").size(px(12.0)))
                    .primary()
                    .disabled(!runnable)
                    .on_click(cx.listener(|this, _, _, cx| this.run(cx))),
            )
    }

    /// Add Table…: the Go to Object dialog, which picks a table of this connection.
    fn pick_table(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let tab_id = self.tab_id;
        let _ = self.root.update(cx, |root, cx| root.open_goto(Some(CompareFrom::QueryBuilder(tab_id)), window, cx));
    }

    fn sql_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        // Once rows are shown the SQL gives room to them.
        let height = if self.ran { SQL_HEIGHT_RAN } else { SQL_HEIGHT };
        let body = match &self.sql {
            Ok(_) => div()
                .debug_selector(|| "qb-sql".into())
                .flex_1()
                .min_h_0()
                .font_family("Menlo")
                .text_size(px(12.0))
                .child(Editor::new(self.sql_editor()).readonly(true).appearance(false).bordered(false).h_full())
                .into_any_element(),
            Err(problem) => div().debug_selector(|| "qb-sql-note".into()).flex_1().p(px(12.0)).text_size(px(11.5)).text_color(theme::text_muted()).child(problem.text()).into_any_element(),
        };
        div()
            .h(px(height))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .border_b_1()
            .border_color(theme::border())
            .child(
                div()
                    .h(px(24.0))
                    .flex_shrink_0()
                    .px(px(12.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .bg(theme::grid_header())
                    .child(div().text_size(px(11.0)).text_color(theme::text_muted()).child("SQL"))
                    .child(
                        Button::new(("qb-copy", self.tab_id))
                            .icon(Icon::empty().path("icons/copy.svg").size(px(11.0)))
                            .label(t!("app_text.copy"))
                            .with_size(Size::Small)
                            .compact()
                            .ghost()
                            .disabled(self.sql.is_err())
                            .debug_selector(|| "qb-copy".into())
                            .on_click(cx.listener(|this, _, _, cx| this.copy_sql(cx))),
                    ),
            )
            .child(body)
    }
}

impl Render for QueryBuilderView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_rows(window, cx);
        self.sync_sql_editor(window, cx);
        let tab_id = self.tab_id;
        let results = self.ran.then(|| self.root.update(cx, |root, root_cx| root.embed_tab_results(tab_id, root_cx)).ok()).flatten();
        div()
            .id(("qb-view", tab_id))
            .debug_selector(|| "qb-view".into())
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme::background())
            .text_size(px(12.0))
            .text_color(theme::text())
            .child(self.toolbar(cx))
            .child(self.canvas_area(cx))
            .child(self.grid(cx))
            .child(self.sql_panel(cx))
            .children(results.map(|results| {
                div()
                    .debug_selector(|| "qb-results".into())
                    .flex_1()
                    .min_h(px(140.0))
                    .flex()
                    .flex_col()
                    .child(div().flex_1().min_h_0().flex().child(results))
            }))
    }
}
