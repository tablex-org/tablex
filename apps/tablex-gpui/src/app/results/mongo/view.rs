use super::super::super::*;
use super::controls::MongoTreeCopy;

/// What the document list starts at: an ObjectId and its padding.
const DOCUMENT_LIST_WIDTH: gpui::Pixels = px(220.0);
/// The narrowest the document beside the list gets.
const DOCUMENT_MIN_WIDTH: gpui::Pixels = px(180.0);

/// Shell / Canonical as a "..." menu, for a header too narrow for the segmented control.
fn ejson_mode_menu(tab_id: u64, mode: crate::cell_value::EjsonMode, root: gpui::WeakEntity<AppRoot>) -> impl IntoElement {
    use crate::cell_value::EjsonMode;
    Button::new(("mongo-json-mode-more", tab_id))
        .icon(Icon::new(IconName::Ellipsis).size(px(12.0)))
        .compact()
        .ghost()
        .with_size(Size::XSmall)
        .debug_selector(|| "mongo-json-mode-more".into())
        .dropdown_menu(move |menu, _, _| {
            [
                (EjsonMode::Shell, "mongo-json-mode-shell", tstatic!("mongo_view.shell")),
                (EjsonMode::Canonical, "mongo-json-mode-canonical", tstatic!("mongo_view.canonical")),
            ]
            .into_iter()
            .fold(menu, |menu, (option, selector, label)| {
                let root = root.clone();
                menu.item(
                    PopupMenuItem::element(move |_, _| div().debug_selector(move || selector.into()).child(label))
                        .checked(mode == option)
                        .on_click(move |_, _, app| {
                            let _ = root.update(app, |this, cx| {
                                this.view_mut(tab_id).mongo.document_json_mode = option;
                                cx.notify();
                            });
                        }),
                )
            })
        })
}

impl AppRoot {
    fn render_mongo_json_panel(
        &self,
        tab_id: u64,
        snapshot: Option<&crate::mongo_result::MongoDocumentSnapshot>,
    ) -> AnyElement {
        let (Some(_), Some(viewer)) = (snapshot, self.view(tab_id).json_views.mongo_doc.as_ref())
        else {
            return div()
                .flex_1()
                .items_center()
                .justify_center()
                .text_color(theme::text_muted())
                .child(t!("mongo_view.select_doc"))
                .into_any_element();
        };
        div()
            .debug_selector(|| "mongo-json-editor".into())
            .size_full()
            .flex_1()
            .min_h_0()
            .font_family("Menlo")
            .text_size(px(12.0))
            .child(Editor::new(&viewer.state).readonly(true).appearance(false).bordered(false).h_full())
            .into_any_element()
    }

    /// The Document view's body while its document is being edited: the code
    /// editor on the document text, and under it why the last Save was refused.
    /// Escape cancels and Save Script's chord (Cmd/Ctrl+S) saves while the
    /// editor has focus.
    fn render_mongo_document_editor(
        &self,
        tab_id: u64,
        edit: &super::document_edit::MongoDocumentEdit,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .debug_selector(|| "mongo-document-editor".into())
            .size_full()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .on_action(cx.listener(move |this, _: &SaveActiveSql, window, cx| {
                this.save_mongo_document_edit(tab_id, window, cx);
            }))
            .capture_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, window, cx| {
                if !event.is_held && event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    this.cancel_mongo_document_edit(tab_id, window, cx);
                }
            }))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .font_family("Menlo")
                    .text_size(px(12.0))
                    .child(Editor::new(&edit.editor).appearance(false).bordered(false).h_full()),
            )
            .when_some(edit.error.clone(), |this, error| {
                this.child(
                    div()
                        .debug_selector(|| "mongo-document-edit-error".into())
                        .flex_shrink_0()
                        .px(px(12.0))
                        .py(px(6.0))
                        .border_t_1()
                        .border_color(theme::border())
                        .text_size(px(12.0))
                        .text_color(theme::danger())
                        .child(error),
                )
            })
            .child(
                div()
                    .debug_selector(|| "mongo-document-edit-hint".into())
                    .flex_shrink_0()
                    .px(px(12.0))
                    .py(px(4.0))
                    .border_t_1()
                    .border_color(theme::border())
                    .text_size(px(11.0))
                    .text_color(theme::text_muted())
                    .child(t!("mongo_view.fields_note")),
            )
            .into_any_element()
    }

    fn render_mongo_tree_panel(
        &self,
        tab_id: u64,
        snapshot: Option<&crate::mongo_result::MongoDocumentSnapshot>,
        expanded_paths: &std::collections::HashSet<String>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(snapshot) = snapshot else {
            return div()
                .flex_1()
                .items_center()
                .justify_center()
                .text_color(theme::text_muted())
                .child(t!("mongo_view.select_doc"))
                .into_any_element();
        };
        let rows = crate::mongo_result::flatten_tree(&snapshot.document, expanded_paths);
        let selected_path = self
            .workspace
            .runtime(tab_id)
            .and_then(|runtime| runtime.mongo.inspector.selected_path.clone());
        // Set by a right-press on a row, taken by the menu when it opens: a
        // right-click below the last row opens no menu.
        let context_hit = std::rc::Rc::new(std::cell::Cell::new(false));
        let row_hit = context_hit.clone();
        let list = uniform_list(
            "mongo-tree-lines",
            rows.len(),
            cx.processor(move |this, range: Range<usize>, _window, cx| {
                range
                    .map(|index| {
                        let row = rows[index].clone();
                        let path = row.path;
                        let expandable = row.container;
                        let is_expanded = expandable
                            && this
                                .workspace
                                .runtime(tab_id)
                                .map(|runtime| runtime.mongo.inspector.expanded_paths.contains(&path))
                                .unwrap_or(false);
                        // Row state (the value's text selection) is keyed by the
                        // path, so it stays with its row when rows above change.
                        let mut element = div()
                            .id(gpui::ElementId::Name(path.clone().into()))
                            .h(px(24.0))
                            // A row spans the list's width, so a click anywhere on it, and its
                            // highlight, reach the edge; a long value ends in an ellipsis there.
                            .w_full()
                            .overflow_hidden()
                            .flex_none()
                            .cursor_text()
                            .whitespace_nowrap()
                            .debug_selector(|| format!("mongo-tree-row-{index}"))
                            .flex()
                            .items_center()
                            .pl(px((row.depth as f32) * 18.0 + 10.0))
                            .gap(px(6.0))
                            .text_size(px(12.0));
                        // The selected row looks like the JSON view's current line, so a
                        // text selection (the editor's selection colour) stands out on it.
                        if selected_path.as_ref() == Some(&path) {
                            let theme = gpui_component::ActiveTheme::theme(&**cx);
                            element = element.bg(theme
                                .highlight_theme
                                .style
                                .editor_active_line
                                .unwrap_or(theme.list_active));
                        }
                        element = element.child(if expandable {
                            div()
                                .w(px(12.0))
                                .flex_shrink_0()
                                .text_color(theme::text_muted())
                                .child(if is_expanded { "v" } else { ">" })
                        } else {
                            div().w(px(12.0)).flex_shrink_0()
                        });
                        let hit = row_hit.clone();
                        let press_path = path.clone();
                        let left_path = path.clone();
                        element
                            // The row is selected on the press, not the release, so the
                            // highlight follows the pointer at once; the press also focuses
                            // the panel for Cmd+C (a drag may start a text selection in the
                            // value). Toggling a container waits for the click below.
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, window, cx| {
                                    this.select_mongo_tree_row(tab_id, left_path.clone(), false, window, cx);
                                }),
                            )
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(move |this, _, window, cx| {
                                    hit.set(true);
                                    this.select_mongo_tree_row(tab_id, press_path.clone(), false, window, cx);
                                }),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                // A drag or double-click selected text in the value:
                                // that is not a click on the row.
                                if !expandable || gpui_base::TextSelection::has_selection(window, cx) {
                                    return;
                                }
                                this.select_mongo_tree_row(tab_id, path.clone(), true, window, cx);
                            }))
                            .child({
                                // `key: value` is one run of text (so it copies as it
                                // reads), the key coloured by a range of it.
                                let (text, key_len) = if row.key.is_empty() {
                                    (row.value, 0)
                                } else {
                                    (format!("{}: {}", row.key, row.value), row.key.len() + 1)
                                };
                                div()
                                    .debug_selector(|| format!("mongo-tree-value-{index}"))
                                    .min_w_0()
                                    .truncate()
                                    .text_color(mongo_tree_value_color(&row.type_name, row.container))
                                    .child(super::tree_text::TreeRowText::new(
                                        "mongo-tree-text",
                                        text,
                                        0..key_len,
                                        theme::accent().into(),
                                        index as u64,
                                    ))
                            })
                            .into_any_element()
                    })
                    .collect()
            }),
        )
        .flex_1()
        .h_full()
        .min_h_0()
        .track_scroll(&self.view(tab_id).mongo_detail_scroll);
        let root = cx.entity().downgrade();
        let tree_focus = self.view(tab_id).grid_focus.clone();
        div()
            .id(("mongo-tree", tab_id))
            .size_full()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(list)
            .context_menu(move |menu, window, cx| {
                if !context_hit.replace(false) {
                    // The menu focuses itself even when empty: hand focus back.
                    if let Some(focus) = tree_focus.clone() {
                        window.defer(cx, move |window, cx| focus.focus(window, cx));
                    }
                    return menu;
                }
                let item = |label: &'static str, icon: &'static str, what: MongoTreeCopy| {
                    let root = root.clone();
                    PopupMenuItem::new(label)
                        .icon(super::super::grid::cell_menu_icon(icon))
                        .on_click(move |_, _, app| {
                            let _ = root.update(app, |this, cx| this.copy_mongo_tree(tab_id, what, cx));
                        })
                };
                menu.item(item("Copy Value", "icons/copy.svg", MongoTreeCopy::Value))
                    .item(item("Copy Field Name", "icons/copy.svg", MongoTreeCopy::FieldName))
                    .item(item("Copy Path", "icons/copy.svg", MongoTreeCopy::Path))
                    .item(item("Copy as JSON", "icons/braces.svg", MongoTreeCopy::Json))
            })
            .into_any_element()
    }

    pub(in crate::app) fn render_mongo_documents(
        &self,
        tab_id: u64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(runtime) = self.workspace.runtime(tab_id) else {
            return div().into_any_element();
        };
        let selected = runtime
            .mongo
            .inspector
            .selected
            .map(|key| key.row_index as usize);
        let document_view = runtime.mongo.document_view;
        let view = self.view(tab_id);
        let document_json_mode = view.mongo.document_json_mode;
        let editability = self.mongo_document_editability(tab_id);
        let editing = view.mongo.document_edit.is_some();
        let loading = runtime.mongo.inspector.loading;
        let error = runtime.mongo.inspector.error.clone();
        let snapshot = runtime.mongo.inspector.snapshot.clone();
        let has_mutations = !runtime.mongo.mutations.is_empty();
        let mutations_for_tree = (has_mutations
            && document_view == crate::mongo_result::MongoDocumentView::Tree)
            .then(|| runtime.mongo.mutations.clone());
        let expanded_paths = runtime.mongo.inspector.expanded_paths.clone();
        // The JSON view reads its text from the cached viewer (keyed on the
        // history revision), so the snapshot only needs its document
        // recomputed for the tree; never re-pretty-print per frame.
        let snapshot = if let Some(mutations) = mutations_for_tree {
            snapshot.map(|snapshot| {
                let document = selected
                    .map(|row| {
                        crate::mongo_result::apply_staged_updates(
                            &snapshot.document,
                            row,
                            &mutations,
                        )
                    })
                    .unwrap_or_else(|| snapshot.document.clone());
                std::sync::Arc::new(crate::mongo_result::MongoDocumentSnapshot {
                    document,
                    ..(*snapshot).clone()
                })
            })
        } else {
            snapshot
        };
        let grid = &runtime.grid;
        let id_column = (0..grid.column_count()).find(|column| grid.column_name(*column) == Some("_id"));
        // Rows scan once per page (a page holds at most 200); the raw text's length stands in for the width.
        let page_key = (runtime.driver_page_id, grid.row_count());
        let widest_id = match view.mongo_widest_id.get() {
            Some((page, rows, row)) if (page, rows) == page_key => row,
            _ => {
                let id_len = |row: usize| {
                    id_column
                        .and_then(|column| grid.cell_text(crate::grid::CellPosition { row, column }))
                        .map_or(0, |text| text.len())
                };
                let row = (0..grid.row_count()).max_by_key(|row| id_len(*row)).unwrap_or(0);
                view.mongo_widest_id.set(Some((page_key.0, page_key.1, row)));
                row
            }
        };
        let document_list = uniform_list(
            "mongo-document-list",
            grid.row_count(),
            cx.processor(move |this, range: Range<usize>, _window, cx| {
                this.watch_end_of_rows(tab_id, range.end, cx);
                range
                    .map(|row| {
                        let label = id_column
                            .and_then(|column| {
                                this.grid(tab_id)
                                    .cell_text(crate::grid::CellPosition { row, column })
                            })
                            .unwrap_or_else(|| format!("Document {}", row + 1).into());
                        let label = mongo_document_preview(label.as_ref());
                        let is_selected = selected == Some(row);
                        let is_deleted = this
                            .workspace
                            .runtime(tab_id)
                            .map(|runtime| runtime.mongo.mutations.is_deleted(row))
                            .unwrap_or(false);
                        let mut item = div()
                            .id(("mongo-document-row", row))
                            .debug_selector(|| format!("mongo-document-row-{row}"))
                            .h(px(super::controls::MONGO_DOCUMENT_ROW_HEIGHT))
                            // The list scrolls sideways (Unconstrained) so a row would be as wide
                            // as its text: at least the list's width keeps the stripes even.
                            .min_w_full()
                            .px(px(12.0))
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(12.0))
                            .text_color(if is_deleted {
                                theme::danger()
                            } else {
                                theme::text()
                            })
                            .child(label);
                        if is_selected {
                            item = item.bg(theme::accent_surface());
                        } else {
                            if row % 2 == 1 {
                                item = item.bg(theme::surface());
                            }
                            // The same hover as a grid row's cells (not on a row marked deleted).
                            if !is_deleted {
                                item = item.hover(|style| style.bg(theme::hover()));
                            }
                        }
                        if is_deleted {
                            item = item.child(t!("mongo_view.deleted"));
                        }
                        item.on_click(cx.listener(move |this, _, window, cx| {
                            if !this.refuse_while_editing_mongo_document(tab_id, cx) {
                                this.select_mongo_document(tab_id, row, cx);
                                // Up / Down / paging now walk the list.
                                this.view_mut(tab_id).mongo_list_focus(cx).focus(window, cx);
                            }
                        }))
                        .into_any_element()
                    })
                    .collect()
            }),
        )
        .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
        // The list's scroll width is that of the item it measures: the widest `_id`.
        .with_width_from_item(Some(widest_id))
        .flex_1()
        .h_full()
        .min_h_0()
        .debug_selector(|| "mongo-document-list".into())
        .track_scroll(&view.mongo_document_scroll);
        let left = div()
            .debug_selector(|| "mongo-document-list-pane".into())
            .when_some(view.mongo_list_focus.clone(), |this, focus| this.track_focus(&focus))
            .on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, _, cx| {
                if this.move_mongo_document(tab_id, event.keystroke.key.as_str(), event.keystroke.modifiers, cx) {
                    cx.stop_propagation();
                }
            }))
            .size_full()
            .min_w(px(0.0))
            .overflow_hidden()
            .flex()
            .flex_col()
            .bg(theme::chrome())
            .border_r_1()
            .border_color(theme::border())
            .child(
                div()
                    .h(px(theme::HEADER_HEIGHT))
                    .px(px(10.0))
                    .flex()
                    .items_center()
                    .text_size(px(11.0))
                    .text_color(theme::text_muted())
                    .child(t!("mongo_view.documents", count = grid.row_count(), s = crate::i18n::inflect(grid.row_count(), "", "s")).into_owned()),
            )
            .child(document_list);
        let can_edit = editability == super::document_edit::DocumentEditability::Editable;
        let read_only_reason = match editability {
            super::document_edit::DocumentEditability::Editable => None,
            super::document_edit::DocumentEditability::ReadOnly(reason) => {
                Some(reason.map(gpui::SharedString::from))
            }
        };
        let identity = snapshot
            .as_ref()
            .map(|snapshot| match snapshot.identity.as_ref() {
                Some(id) => crate::mongo_result::ejson_scalar(id)
                    .map(|(display, _)| display)
                    .unwrap_or_else(|| serde_json::to_string(id).unwrap_or_default()),
                None => t!("mongo_view.no_id").into_owned(),
            })
            .unwrap_or_default();
        let tree_keys = document_view == crate::mongo_result::MongoDocumentView::Tree && !editing;
        let body = if let Some(edit) = view.mongo.document_edit.as_ref() {
            self.render_mongo_document_editor(tab_id, edit, cx)
        } else if let Some(error) = error {
            div()
                .flex_1()
                .p(px(16.0))
                .text_color(theme::danger())
                .child(error)
                .into_any_element()
        } else if loading {
            div()
                .flex_1()
                .p(px(16.0))
                .text_color(theme::text_muted())
                .child(t!("mongo_view.loading"))
                .into_any_element()
        } else if document_view == crate::mongo_result::MongoDocumentView::Json {
            self.render_mongo_json_panel(tab_id, snapshot.as_deref())
        } else {
            self.render_mongo_tree_panel(tab_id, snapshot.as_deref(), &expanded_paths, cx)
        };
        // The header's own width decides what its controls look like: in a narrow pane Edit, Cancel and Save
        // keep their icons only, and Shell / Canonical moves into a "..." menu.
        let header_width = view.mongo.document_header_width.clone();
        let wide_width = if can_edit || editing { 300.0 } else { 232.0 };
        let narrow = move |width: f32| width > 0.0 && width < wide_width;
        let compact = narrow(header_width.get());
        let header_probe = gpui::canvas(
            move |bounds, window, _| {
                let width = f32::from(bounds.size.width);
                if narrow(header_width.replace(width)) != narrow(width) {
                    // A refresh asked for while drawing does nothing: the next frame takes it.
                    window.on_next_frame(|window, _| window.refresh());
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        let right = div()
            .debug_selector(|| "mongo-document-panel".into())
            // A landing place for focus when the editor closes.
            .when_some(view.grid_focus.clone(), |this, focus| this.track_focus(&focus))
            // The Tree view's keys: Cmd+C is the grid's copy chord, Up / Down move the row.
            .when(tree_keys, |this| {
                this.key_context("grid")
                    .on_action(cx.listener(move |this, _: &CopyGridSelection, window, cx| {
                        this.copy_mongo_tree_shortcut(tab_id, window, cx);
                    }))
                    .on_action(cx.listener(move |this, _: &gpui_component::input::Copy, window, cx| {
                        this.copy_mongo_tree_shortcut(tab_id, window, cx);
                    }))
                    .on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, _, cx| {
                        let down = match event.keystroke.key.as_str() {
                            "up" => false,
                            "down" => true,
                            _ => return,
                        };
                        this.move_mongo_tree_selection(tab_id, down, cx);
                        cx.stop_propagation();
                    }))
            })
            .flex_1()
            .min_w(px(0.0))
            .min_h_0()
            .h_full()
            .flex()
            .flex_col()
            .bg(theme::background())
            .child(
                // The identity and "Read only" give way first (they truncate
                // and clip); the view controls on the right never shrink, so a
                // narrow pane cannot push them out of sight.
                div()
                    .debug_selector(|| "mongo-document-header".into())
                    .relative()
                    .child(header_probe)
                    .h(px(theme::HEADER_HEIGHT + 8.0))
                    .px(px(12.0))
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .border_b_1()
                    .border_color(theme::border())
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .min_w(px(0.0))
                            .overflow_hidden()
                            .items_center()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .min_w(px(0.0))
                                    .px(px(8.0))
                                    .py(px(3.0))
                                    .bg(theme::surface())
                                    .rounded(px(4.0))
                                    .text_size(px(11.0))
                                    .whitespace_nowrap()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .child(identity),
                            )
                            .when_some(read_only_reason, |this, reason| {
                                this.child(
                                    div()
                                        .id(("mongo-document-read-only", tab_id))
                                        .debug_selector(|| "mongo-document-read-only".into())
                                        .flex_shrink_0()
                                        .text_size(px(10.0))
                                        .text_color(theme::text_muted())
                                        .whitespace_nowrap()
                                        .when_some(reason, |this, reason| {
                                            this.tooltip(move |window, cx| {
                                                gpui_component::tooltip::Tooltip::new(reason.clone())
                                                    .build(window, cx)
                                            })
                                        })
                                        .child(t!("mongo_view.read_only")),
                                )
                            }),
                    )
                    .when(editing, |this| {
                        this.child(
                            div()
                                .flex_shrink_0()
                                .debug_selector(|| "mongo-document-edit-actions".into())
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    Button::new(("mongo-document-cancel", tab_id))
                                        .when(compact, |button| button.icon(Icon::new(IconName::Close).size(px(12.0))).tooltip(t!("mongo_view.cancel")))
                                        .when(!compact, |button| button.label(t!("mongo_view.cancel")))
                                        .compact()
                                        .ghost()
                                        .with_size(Size::XSmall)
                                        .debug_selector(|| "mongo-document-cancel".into())
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.cancel_mongo_document_edit(tab_id, window, cx);
                                        })),
                                )
                                .child(
                                    Button::new(("mongo-document-save", tab_id))
                                        .when(compact, |button| button.icon(Icon::empty().path("icons/check.svg").size(px(12.0))).tooltip(t!("mongo_view.save")))
                                        .when(!compact, |button| button.label(t!("mongo_view.save")))
                                        .compact()
                                        .primary()
                                        .with_size(Size::XSmall)
                                        .debug_selector(|| "mongo-document-save".into())
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.save_mongo_document_edit(tab_id, window, cx);
                                        })),
                                ),
                        )
                    })
                    .when(can_edit && !editing, |this| {
                        this.child(
                            Button::new(("mongo-document-edit", tab_id))
                                .icon(Icon::empty().path("icons/pencil.svg").size(px(12.0)))
                                .when(!compact, |button| button.label(t!("mongo_view.edit")))
                                .compact()
                                .ghost()
                                .with_size(Size::XSmall)
                                .tooltip(t!("mongo_view.edit_tip"))
                                .flex_shrink_0()
                                .debug_selector(|| "mongo-document-edit".into())
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.start_mongo_document_edit(tab_id, window, cx);
                                })),
                        )
                    })
                    .when(
                        // Narrow and editing: the mode is fixed then, so its name makes room.
                        document_view == crate::mongo_result::MongoDocumentView::Json && !(compact && editing),
                        |this| {
                            this.child(
                                div().flex_shrink_0().debug_selector(|| "mongo-json-mode".into()).child(
                                    if editing {
                                        // The text is in this mode; changing it would rewrite it.
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(theme::text_muted())
                                            .child(match document_json_mode {
                                                crate::cell_value::EjsonMode::Shell => t!("mongo_view.shell"),
                                                crate::cell_value::EjsonMode::Canonical => t!("mongo_view.canonical"),
                                            })
                                            .into_any_element()
                                    } else if compact {
                                        ejson_mode_menu(tab_id, document_json_mode, cx.entity().downgrade()).into_any_element()
                                    } else {
                                        super::super::json_view::ejson_mode_toggle(
                                            ("mongo-json-mode-toggle", tab_id),
                                            document_json_mode,
                                            cx.entity().downgrade(),
                                            move |this, mode| this.view_mut(tab_id).mongo.document_json_mode = mode,
                                        )
                                        .into_any_element()
                                    },
                                ),
                            )
                        },
                    )
                    .child(
                        div().flex_shrink_0().debug_selector(|| "mongo-document-view".into()).child(
                        Button::new(("mongo-document-view", tab_id))
                            .icon(
                                Icon::new(match document_view {
                                    crate::mongo_result::MongoDocumentView::Json => {
                                        IconName::FolderOpen
                                    }
                                    crate::mongo_result::MongoDocumentView::Tree => IconName::File,
                                })
                                .size(px(14.0)),
                            )
                            .compact()
                            .ghost()
                            .disabled(editing)
                            .tooltip(match document_view {
                                crate::mongo_result::MongoDocumentView::Json => t!("mongo_view.tree_view"),
                                crate::mongo_result::MongoDocumentView::Tree => t!("mongo_view.json_view"),
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_mongo_document_view(tab_id, cx);
                            })),
                        ),
                    ),
            )
            .child(body);
        // The list's first width is what an ObjectId takes, and no more than two fifths of the view; after that it
        // is the user's. It keeps that width when the view changes, as long as the document keeps its minimum.
        // The split is made once the view has been measured (its own width, whatever drew it first).
        let measured = view.mongo.document_view_width.clone();
        let pane = Some(px(measured.get())).filter(|width| *width > px(0.0));
        let split = pane.map(|_| {
            view.mongo
                .document_split
                .get_or_init(|| cx.new(|_| gpui_component::resizable::ResizableState::default()))
                .clone()
        });
        let first = pane.map_or(DOCUMENT_LIST_WIDTH, |pane| DOCUMENT_LIST_WIDTH.min(pane * 0.4));
        let width = split.as_ref().and_then(|split| split.read(cx).sizes().first().copied()).unwrap_or(first);
        let keeps = pane.is_some_and(|pane| width + DOCUMENT_MIN_WIDTH <= pane);
        let probe = gpui::canvas(
            move |bounds, window, _| {
                let width = f32::from(bounds.size.width);
                if measured.replace(width) != width {
                    window.on_next_frame(|window, _| window.refresh());
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        let group = gpui_component::resizable::h_resizable(("mongo-inspector", tab_id))
            .child(
                gpui_component::resizable::resizable_panel()
                    .size(first)
                    // With the document's own minimum: both fit a results pane at its narrowest.
                    .size_range(px(96.0)..px(420.0))
                    .when(keeps, |panel| panel.fixed())
                    .child(left),
            )
            .child(
                gpui_component::resizable::resizable_panel()
                    .size_range(DOCUMENT_MIN_WIDTH..gpui::Pixels::MAX)
                    .child(right),
            );
        let group = match &split {
            Some(split) => group.with_state(split),
            None => group,
        };
        div()
            .relative()
            .flex()
            .flex_1()
            .size_full()
            .min_w_0()
            .min_h_0()
            .child(probe)
            .child(group)
            .into_any_element()
    }
}
