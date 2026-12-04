//! The canvas of the Query Builder: boxes of tables and the lines of their joins, drawn with the ER diagram's layout, routes, line
//! painter and rows. Hit-testing happens once, on the area (`DiagramLayout::hit_test`, `row_at`, `hit_route`): there is no listener
//! per box or per column. A press on a header moves the box (or removes it, on the cross), on a column's checkbox ticks the column,
//! on the rest of a column row starts a join to a column of another box; a press on a line picks the join.

use std::collections::HashSet;

use gpui::{MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PinchEvent, ScrollEvent};

use super::super::results::diagram::layout::{hit_route, AttributeMode, DiagramPoint, DiagramRect};
use super::super::results::diagram::model::{DiagramEntity, EntityId};
use super::super::results::diagram::notation::RelationNotation;
use super::super::results::diagram::view::{relation_lines, DiagramView, RelationLines, RowMark, METRICS};
use super::super::*;
use super::model::JoinKind;
use super::view::{Drag, QueryBuilderView, CLOSE, GUTTER};

/// Screen distance within which a click picks a join line.
const LINE_PICK: f32 = 6.0;
/// Wheel sensitivity: factor per scrolled pixel.
const WHEEL_ZOOM_PER_PX: f32 = 0.0025;
const FIT_PADDING: f32 = 32.0;

fn kind_label(kind: JoinKind) -> &'static str {
    match kind {
        JoinKind::Inner => "INNER",
        JoinKind::Left => "LEFT",
        JoinKind::Right => "RIGHT",
        JoinKind::Full => "FULL",
    }
}

impl QueryBuilderView {
    /// A window position as a point of the area.
    fn local(&self, position: gpui::Point<gpui::Pixels>) -> DiagramPoint {
        let origin = self.area.get().origin;
        DiagramPoint { x: f32::from(position.x - origin.x), y: f32::from(position.y - origin.y) }
    }

    fn at(&self, position: gpui::Point<gpui::Pixels>) -> DiagramPoint {
        self.viewport.to_diagram(self.local(position))
    }

    /// The column row under a window position: `(box, column)`.
    fn row_under(&self, position: gpui::Point<gpui::Pixels>) -> Option<(usize, usize)> {
        let at = self.at(position);
        let id = self.layout.hit_test(at)?;
        let column = self.layout.row_at(&self.graph, id, at, AttributeMode::All, &METRICS)?;
        Some((id.0, column))
    }

    pub(super) fn fit(&mut self) {
        let area = self.area.get().size;
        let (width, height) = (f32::from(area.width), f32::from(area.height));
        if width <= 1.0 || self.layout.rects.is_empty() {
            return;
        }
        let bounds = self.layout.bounds();
        let fitted = super::super::results::diagram::layout::Viewport::fit(bounds, width, height, FIT_PADDING, self.viewport.min_zoom);
        // Never magnified: a lone small box stays at 100%.
        self.viewport = if fitted.zoom > 1.0 {
            super::super::results::diagram::layout::Viewport {
                zoom: 1.0,
                min_zoom: self.viewport.min_zoom,
                origin: DiagramPoint { x: bounds.x + bounds.width / 2.0 - width / 2.0, y: bounds.y + bounds.height / 2.0 - height / 2.0 },
            }
        } else {
            fitted
        };
        // Taller than the area at the lowest zoom: start at the top left instead of the middle of nowhere.
        if (bounds.width * self.viewport.zoom > width - FIT_PADDING) || (bounds.height * self.viewport.zoom > height - FIT_PADDING) {
            self.viewport.origin = DiagramPoint { x: bounds.x - FIT_PADDING / self.viewport.zoom, y: bounds.y - FIT_PADDING / self.viewport.zoom };
        }
        self.needs_fit = false;
        self.fitted_size = self.area.get().size;
    }

    // ---- the mouse ---------------------------------------------------------------------------------------------

    fn on_mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle, cx);
        let at = self.at(event.position);
        match self.layout.hit_test(at) {
            Some(id) => self.press_box(id, at, event, cx),
            None => {
                let tolerance = LINE_PICK / self.viewport.zoom;
                self.selected_box = None;
                match hit_route(&self.routes, at, tolerance) {
                    Some(join) => self.selected_join = Some(join),
                    None => {
                        self.selected_join = None;
                        self.drag = Some(Drag::Pan { last: event.position });
                    }
                }
            }
        }
        cx.notify();
    }

    fn press_box(&mut self, id: EntityId, at: DiagramPoint, event: &MouseDownEvent, cx: &mut Context<Self>) {
        self.selected_join = None;
        self.selected_box = Some(id.0);
        let rect = self.layout.rects[id.0];
        if at.y < rect.y + METRICS.header_height {
            if at.x >= rect.right() - CLOSE {
                return self.remove_box(id.0, cx);
            }
            self.drag = Some(Drag::Box { index: id.0, last: event.position });
            return;
        }
        let Some(column) = self.layout.row_at(&self.graph, id, at, AttributeMode::All, &METRICS) else { return };
        if at.x - rect.x < GUTTER {
            let name = self.graph.entities[id.0].columns[column].name.clone();
            self.toggle_column(id.0, &name, cx);
        } else {
            self.drag = Some(Drag::Link { table: id.0, column, pointer: event.position });
        }
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        let Some(drag) = self.drag else {
            let hover = self.row_under(event.position);
            if hover != self.hover_row {
                self.hover_row = hover;
                cx.notify();
            }
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            return self.end_drag(event.position, cx);
        }
        match drag {
            Drag::Pan { last } => {
                let delta = event.position - last;
                self.viewport.pan(f32::from(delta.x), f32::from(delta.y));
                self.auto_fit = false;
                self.drag = Some(Drag::Pan { last: event.position });
            }
            Drag::Box { index, last } => {
                let delta = event.position - last;
                let zoom = self.viewport.zoom;
                self.layout.move_entity(EntityId(index), f32::from(delta.x) / zoom, f32::from(delta.y) / zoom);
                self.pinned[index] = true;
                self.routes = Arc::new(self.layout.route(&self.graph, AttributeMode::All, &METRICS));
                self.auto_fit = false;
                self.drag = Some(Drag::Box { index, last: event.position });
            }
            Drag::Link { table, column, .. } => {
                self.hover_row = self.row_under(event.position);
                self.drag = Some(Drag::Link { table, column, pointer: event.position });
            }
        }
        cx.notify();
    }

    fn on_mouse_up(&mut self, event: &MouseUpEvent, cx: &mut Context<Self>) {
        self.end_drag(event.position, cx);
    }

    /// A link drag that ends on a column of another box makes the join.
    fn end_drag(&mut self, position: gpui::Point<gpui::Pixels>, cx: &mut Context<Self>) {
        let Some(drag) = self.drag.take() else { return };
        if let Drag::Link { table, column, .. } = drag {
            if let Some((target, target_column)) = self.row_under(position).filter(|(target, _)| *target != table) {
                self.link(table, column, target, target_column, cx);
            }
        }
        cx.notify();
    }

    fn on_scroll(&mut self, event: &ScrollEvent, cx: &mut Context<Self>) {
        let delta = event.delta.pixel_delta(px(16.0));
        if event.modifiers.platform || event.modifiers.control {
            let factor = (1.0 - f32::from(delta.y) * WHEEL_ZOOM_PER_PX).clamp(0.5, 2.0);
            let anchor = self.local(event.position);
            self.auto_fit = false;
            self.viewport.zoom_at(factor, anchor);
        } else {
            self.viewport.pan(f32::from(delta.x), f32::from(delta.y));
            self.auto_fit = false;
        }
        cx.notify();
    }

    fn on_pinch(&mut self, event: &PinchEvent, cx: &mut Context<Self>) {
        let anchor = self.local(event.position);
        self.auto_fit = false;
        self.viewport.zoom_at((1.0 + event.delta).clamp(0.5, 2.0), anchor);
        cx.notify();
    }

    fn on_key(&mut self, event: &gpui::KeyDownEvent, cx: &mut Context<Self>) {
        if !matches!(event.keystroke.key.as_str(), "delete" | "backspace") {
            return;
        }
        if let Some(join) = self.selected_join {
            self.remove_join(join, cx);
        } else if let Some(index) = self.selected_box {
            self.remove_box(index, cx);
        }
    }

    // ---- drawing -----------------------------------------------------------------------------------------------

    /// The checkbox of a column row, in the gutter the row leaves free.
    fn checkbox(ticked: bool, z: f32) -> Div {
        div()
            .absolute()
            .left(px(5.0 * z))
            .top(px((METRICS.row_height - 12.0) / 2.0 * z))
            .size(px(12.0 * z))
            .rounded(px(2.5 * z))
            .border_1()
            .border_color(if ticked { theme::accent() } else { theme::border_strong() })
            .when(ticked, |this| this.bg(theme::accent()))
            .flex()
            .items_center()
            .justify_center()
            .when(ticked, |this| this.child(Icon::empty().path("icons/check.svg").size(px(9.0 * z)).text_color(theme::background())))
    }

    fn box_element(&self, index: usize, entity: &DiagramEntity, rect: DiagramRect, ticked: &HashSet<(usize, &str)>) -> AnyElement {
        let z = self.viewport.zoom;
        let selected = self.selected_box == Some(index);
        let link_target = match self.drag {
            Some(Drag::Link { .. }) => self.hover_row.filter(|(id, _)| *id == index).map(|(_, row)| row),
            _ => None,
        };
        let handle_row = match self.drag {
            None => self.hover_row.filter(|(id, _)| *id == index).map(|(_, row)| row),
            _ => None,
        };
        let (left, top) = ((rect.x - self.viewport.origin.x) * z, (rect.y - self.viewport.origin.y) * z);
        let header = div()
            .h(px(METRICS.header_height * z))
            .w_full()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(6.0 * z))
            .pl(px(8.0 * z))
            .bg(if selected { theme::accent_surface() } else { theme::grid_header() })
            .border_b_1()
            .border_color(theme::border())
            .child(Icon::empty().path("icons/table-2.svg").size(px(13.0 * z)).text_color(theme::text_muted()).flex_shrink_0())
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(12.5 * z))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme::text())
                    .child(entity.label.clone()),
            )
            .child(
                div()
                    .debug_selector(move || format!("qb-box-close-{index}"))
                    .w(px(CLOSE * z))
                    .h_full()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(Icon::empty().path("icons/close.svg").size(px(10.0 * z)).text_color(theme::text_faint())),
            );
        let pk_rows = entity.columns.iter().take_while(|column| column.primary_key).count();
        let mut body = div().w_full().flex().flex_col();
        for (column_index, column) in entity.columns.iter().enumerate() {
            if column_index == pk_rows && pk_rows > 0 {
                body = body.child(div().h(px(METRICS.separator_height * z)).w_full().flex().items_center().child(div().h(px(1.0)).w_full().bg(theme::border())));
            }
            let mark = if link_target == Some(column_index) {
                RowMark::Target
            } else if handle_row == Some(column_index) {
                RowMark::Handle
            } else {
                RowMark::None
            };
            let on = ticked.contains(&(index, column.name.as_str()));
            body = body.child(
                div()
                    .relative()
                    .w_full()
                    .h(px(METRICS.row_height * z))
                    .child(DiagramView::column_row(index, column_index, column, rect.width - GUTTER, z, false, mark).pl(px(GUTTER * z)))
                    .child(Self::checkbox(on, z).debug_selector(move || format!("qb-check-{index}-{column_index}"))),
            );
        }
        div()
            .absolute()
            .left(px(left))
            .top(px(top))
            .w(px(rect.width * z))
            .h(px(rect.height * z))
            .overflow_hidden()
            .rounded(px(4.0 * z))
            .bg(theme::surface())
            .debug_selector(move || format!("qb-box-{index}"))
            .child(header)
            .child(body)
            // The outline is an overlay so rows keep the exact offsets the routing assumes.
            .child(div().absolute().size_full().rounded(px(4.0 * z)).border_1().border_color(if selected { theme::accent() } else { theme::border() }))
            .into_any_element()
    }

    /// The kind of each join, on the middle of its line.
    fn join_labels(&self) -> Vec<AnyElement> {
        self.routes
            .iter()
            .filter_map(|route| {
                let join = self.builder.joins.get(route.relation)?;
                let (a, b) = (*route.points.get(1)?, *route.points.get(2)?);
                let at = self.viewport.to_screen(DiagramPoint { x: a.x, y: (a.y + b.y) / 2.0 });
                let index = route.relation;
                let active = self.selected_join == Some(index);
                Some(
                    div()
                        .debug_selector(move || format!("qb-join-{index}"))
                        .absolute()
                        .left(px(at.x - 22.0))
                        .top(px(at.y - 8.0))
                        .w(px(44.0))
                        .h(px(16.0))
                        .rounded(px(8.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(9.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .bg(if active { theme::accent() } else { theme::chrome() })
                        .border_1()
                        .border_color(if active { theme::accent() } else { theme::border_strong() })
                        .text_color(if active { theme::background() } else { theme::text_muted() })
                        .child(kind_label(join.kind))
                        .into_any_element(),
                )
            })
            .collect()
    }

    /// What the selected join offers: its kind (the ones the engine has) and removing it.
    fn join_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let index = self.selected_join?;
        let join = self.builder.joins.get(index)?;
        let (kind, engine) = (join.kind, self.engine);
        let weak = cx.entity().downgrade();
        let (a_alias, b_alias) = (self.builder.boxes[join.a].alias.clone(), self.builder.boxes[join.b].alias.clone());
        // At the top of the canvas, out of the way of the boxes the line runs between.
        Some(
            div()
                .absolute()
                .top(px(8.0))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(
            div()
                .debug_selector(|| "qb-join-bar".into())
                .flex()
                .items_center()
                .gap(px(4.0))
                .px(px(6.0))
                .py(px(3.0))
                .rounded(px(6.0))
                .bg(theme::chrome())
                .border_1()
                .border_color(theme::border_strong())
                // Buttons here are not a click on the canvas.
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(div().max_w(px(90.0)).truncate().text_size(px(11.0)).text_color(theme::text_muted()).child(a_alias))
                .child(
                    Button::new("qb-join-kind")
                        .label(kind.keyword())
                        .with_size(Size::Small)
                        .compact()
                        .outline()
                        .dropdown_caret(true)
                        .debug_selector(|| "qb-join-kind".into())
                        .dropdown_menu(move |menu, _, _| {
                            engine.join_kinds().iter().fold(menu, |menu, &choice| {
                                let weak = weak.clone();
                                menu.item(
                                    PopupMenuItem::element(move |_, _| {
                                        div().id(kind_selector(choice)).debug_selector(move || kind_selector(choice).to_string()).child(choice.keyword())
                                    })
                                    .checked(choice == kind)
                                    .on_click(move |_, _, app| {
                                        let _ = weak.update(app, |this, cx| this.set_join_kind(index, choice, cx));
                                    }),
                                )
                            })
                        }),
                )
                .child(div().max_w(px(90.0)).truncate().text_size(px(11.0)).text_color(theme::text_muted()).child(b_alias))
                .child(
                    Button::new("qb-join-delete")
                        .icon(Icon::empty().path("icons/trash.svg").size(px(13.0)))
                        .with_size(Size::Small)
                        .compact()
                        .ghost()
                        .tooltip(t!("query_builder.delete_join"))
                        .debug_selector(|| "qb-join-delete".into())
                        .on_click(cx.listener(move |this, _, _, cx| this.remove_join(index, cx))),
                )
                )
                .into_any_element(),
        )
    }

    /// The canvas area with its boxes and lines.
    pub(super) fn canvas_area(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let area = self.area.get();
        // A resized area (the results opened under it) fits again while the user has not taken over.
        if self.auto_fit && area.size != self.fitted_size {
            self.needs_fit = true;
        }
        if self.needs_fit && area.size.width > px(1.0) {
            self.fit();
        }
        let (width, height) = match (f32::from(area.size.width), f32::from(area.size.height)) {
            (w, h) if w > 1.0 && h > 1.0 => (w, h),
            _ => (1600.0, 1000.0),
        };
        let ticked: HashSet<(usize, &str)> = self.builder.rows.iter().map(|row| (row.table, row.column.as_str())).collect();
        let entities: Vec<AnyElement> = self
            .layout
            .visible(&self.viewport, width, height)
            .filter_map(|id| Some(self.box_element(id.0, self.graph.entities.get(id.0)?, *self.layout.rects.get(id.0)?, &ticked)))
            .collect();
        let link = match self.drag {
            Some(Drag::Link { table, column, pointer }) => self.layout.row_anchor(&self.graph, EntityId(table), column, AttributeMode::All, &METRICS).map(|start| (start, pointer)),
            _ => None,
        };
        let lines = relation_lines(RelationLines {
            area: self.area.clone(),
            entity: cx.entity_id(),
            routes: self.routes.clone(),
            graph: Some(self.graph.clone()),
            viewport: self.viewport,
            highlight: self.selected_box.map(EntityId),
            notation: RelationNotation::Plain,
            selected_relation: self.selected_join,
            link,
        });
        let labels = self.join_labels();
        let bar = self.join_bar(cx);
        let empty = self.builder.boxes.is_empty();
        let hint = if self.loading > 0 {
            Some((t!("query_builder.reading").into_owned(), false))
        } else if let Some(error) = &self.error {
            Some((error.clone(), true))
        } else if empty {
            Some((t!("query_builder.empty_canvas").into_owned(), false))
        } else {
            None
        };
        let cursor_pan = matches!(self.drag, Some(Drag::Pan { .. }));
        let moving = matches!(self.drag, Some(Drag::Box { .. }));
        div()
            .id("qb-canvas")
            .debug_selector(|| "qb-canvas".into())
            .key_context("query-builder")
            .track_focus(&self.focus_handle)
            .relative()
            .flex_1()
            .min_h(px(150.0))
            .w_full()
            .overflow_hidden()
            .border_b_1()
            .border_color(theme::border())
            .when(cursor_pan, |this| this.cursor_grabbing())
            .when(moving, |this| this.cursor_move())
            .on_mouse_down(MouseButton::Left, cx.listener(|this, event, window, cx| this.on_mouse_down(event, window, cx)))
            .on_mouse_move(cx.listener(|this, event, _, cx| this.on_mouse_move(event, cx)))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, event, _, cx| this.on_mouse_up(event, cx)))
            .on_mouse_up_out(MouseButton::Left, cx.listener(|this, event, _, cx| this.on_mouse_up(event, cx)))
            .on_scroll(cx.listener(|this, event, _, cx| this.on_scroll(event, cx)))
            .on_pinch(cx.listener(|this, event, _, cx| this.on_pinch(event, cx)))
            .on_key_down(cx.listener(|this, event, _, cx| this.on_key(event, cx)))
            // Tables dragged from the navigator land where they are dropped.
            .drag_over::<super::super::navigator_ui::ObjectDrag>(|style, _, _, _| style.bg(theme::accent_surface()))
            .on_drop(cx.listener(|this, drag: &super::super::navigator_ui::ObjectDrag, window, cx| this.dropped(drag, window.mouse_position(), cx)))
            .child(lines)
            .children(entities)
            .children(labels)
            .children(bar)
            .children(hint.map(|(text, error)| {
                div()
                    .debug_selector(|| "qb-canvas-note".into())
                    .absolute()
                    .left(px(12.0))
                    .bottom(px(10.0))
                    .px(px(8.0))
                    .py(px(4.0))
                    .rounded(px(4.0))
                    .bg(theme::chrome())
                    .border_1()
                    .border_color(theme::border())
                    .text_size(px(11.5))
                    .text_color(if error { theme::danger() } else { theme::text_muted() })
                    .child(text)
            }))
    }

    /// Tables of the navigator were dropped on the canvas: the ones of this connection go where the pointer is.
    fn dropped(&mut self, drag: &super::super::navigator_ui::ObjectDrag, position: gpui::Point<gpui::Pixels>, cx: &mut Context<Self>) {
        let mut at = self.at(position);
        for id in drag.ids.iter() {
            let NavigatorNodeId::Object { connection, database, schema, object } = id else { continue };
            if *connection != self.namespace.connection {
                continue;
            }
            let table = super::super::results::diagram::model::TableRef { database: database.clone(), schema: Some(schema.clone()).filter(|schema| !schema.is_empty()), table: object.clone() };
            self.add_table(table, Some(at), cx);
            at = DiagramPoint { x: at.x + 40.0, y: at.y + 40.0 };
        }
    }
}

fn kind_selector(kind: JoinKind) -> &'static str {
    match kind {
        JoinKind::Inner => "qb-join-kind-inner",
        JoinKind::Left => "qb-join-kind-left",
        JoinKind::Right => "qb-join-kind-right",
        JoinKind::Full => "qb-join-kind-full",
    }
}
