//! The design grid: one row per ticked column, with its alias, aggregate, sort, filter and whether it is output. Editors are made per
//! row when it appears (see `QueryBuilderView::sync_rows`); the rows of a query are few, and what a row edits is the builder's, so a
//! change is one assignment and the SQL is written again.

use gpui_component::select::Select;

use super::super::*;
use super::view::QueryBuilderView;

const ROW_HEIGHT: f32 = 30.0;
const LABEL_WIDTH: f32 = 190.0;
const ALIAS_WIDTH: f32 = 130.0;
const AGGREGATE_WIDTH: f32 = 176.0;
const SORT_WIDTH: f32 = 100.0;
const ORDER_WIDTH: f32 = 54.0;
const OUTPUT_WIDTH: f32 = 58.0;
const REMOVE_WIDTH: f32 = 30.0;

impl QueryBuilderView {
    pub(super) fn grid(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let head = |label: String, width: Option<f32>| {
            let cell = div().text_size(px(11.0)).text_color(theme::text_muted()).truncate().child(label);
            match width {
                Some(width) => cell.w(px(width)).flex_shrink_0(),
                None => cell.flex_1().min_w(px(120.0)),
            }
        };
        let rows: Vec<AnyElement> = self
            .builder
            .rows
            .iter()
            .enumerate()
            .filter_map(|(at, row)| {
                let editor = self.editors.iter().find(|editor| editor.id == row.id)?;
                let (id, output) = (row.id, row.output);
                let table = self.builder.boxes.get(row.table).map_or("", |b| b.alias.as_str());
                let sorted = row.sort != super::model::SortDir::None;
                Some(
                    div()
                        .id(("qb-grid-row", at))
                        .debug_selector(move || format!("qb-row-{at}"))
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
                                .debug_selector(move || format!("qb-label-{at}"))
                                .w(px(LABEL_WIDTH))
                                .flex_shrink_0()
                                .truncate()
                                .text_size(px(12.0))
                                .child(format!("{table}.{}", row.column)),
                        )
                        .child(div().debug_selector(move || format!("qb-alias-{at}")).w(px(ALIAS_WIDTH)).flex_shrink_0().child(Input::new(&editor.alias).small()))
                        .child(div().debug_selector(move || format!("qb-agg-{at}")).w(px(AGGREGATE_WIDTH)).flex_shrink_0().child(Select::new(&editor.aggregate).small().w_full()))
                        .child(div().debug_selector(move || format!("qb-sort-{at}")).w(px(SORT_WIDTH)).flex_shrink_0().child(Select::new(&editor.sort).small().w_full()))
                        .child(div().debug_selector(move || format!("qb-order-{at}")).w(px(ORDER_WIDTH)).flex_shrink_0().child(Input::new(&editor.order).small().disabled(!sorted)))
                        .child(div().debug_selector(move || format!("qb-filter-{at}")).flex_1().min_w(px(120.0)).child(Input::new(&editor.filter).small()))
                        .child(
                            div()
                                .debug_selector(move || format!("qb-output-{at}"))
                                .w(px(OUTPUT_WIDTH))
                                .flex_shrink_0()
                                .flex()
                                .justify_center()
                                .child(Checkbox::new(("qb-output", at)).checked(output).on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                    let checked = *checked;
                                    this.edit_row(id, |row| row.output = checked, cx);
                                }))),
                        )
                        .child(
                            div().w(px(REMOVE_WIDTH)).flex_shrink_0().child(
                                Button::new(("qb-row-remove", at))
                                    .icon(Icon::empty().path("icons/close.svg").size(px(11.0)))
                                    .with_size(Size::Small)
                                    .compact()
                                    .ghost()
                                    .tooltip(t!("query_builder.remove_row"))
                                    .debug_selector(move || format!("qb-remove-{at}"))
                                    .on_click(cx.listener(move |this, _, _, cx| this.remove_row(id, cx))),
                            ),
                        )
                        .into_any_element(),
                )
            })
            .collect();
        let empty = rows.is_empty();
        let rows_shown = rows.len().max(1);
        div()
            .debug_selector(|| "qb-grid".into())
            .h(px((26.0 + ROW_HEIGHT * rows_shown as f32 + 8.0).clamp(80.0, 230.0)))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .border_b_1()
            .border_color(theme::border())
            .child(
                div()
                    .h(px(26.0))
                    .flex_shrink_0()
                    .px(px(12.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .bg(theme::grid_header())
                    .border_b_1()
                    .border_color(theme::border())
                    .child(head(t!("query_builder.column").into_owned(), Some(LABEL_WIDTH)))
                    .child(head(t!("query_builder.alias").into_owned(), Some(ALIAS_WIDTH)))
                    .child(head(t!("query_builder.aggregate").into_owned(), Some(AGGREGATE_WIDTH)))
                    .child(head(t!("query_builder.sort").into_owned(), Some(SORT_WIDTH)))
                    .child(head(t!("query_builder.sort_order").into_owned(), Some(ORDER_WIDTH)))
                    .child(head(t!("query_builder.filter").into_owned(), None))
                    .child(head(t!("query_builder.output").into_owned(), Some(OUTPUT_WIDTH)))
                    .child(div().w(px(REMOVE_WIDTH)).flex_shrink_0()),
            )
            .child(
                div()
                    .id("qb-grid-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .children(rows)
                    .when(empty, |this| {
                        this.child(div().debug_selector(|| "qb-grid-empty".into()).p(px(12.0)).text_size(px(11.5)).text_color(theme::text_muted()).child(t!("query_builder.grid_empty").into_owned()))
                    }),
            )
    }
}
