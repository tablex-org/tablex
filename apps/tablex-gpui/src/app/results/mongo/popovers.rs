use super::super::super::*;
use super::super::column_pick::{new_column_pick, set_column_pick, ColumnChoice, ColumnPick, ColumnPickEvent};
use gpui_component::combobox::Combobox;

/// The field picker of one filter rule, and the names it lists.
pub(in crate::app) struct FieldPick {
    pub(in crate::app) pick: ColumnPick,
    names: Vec<String>,
}

impl AppRoot {
    /// The field picker of rule `rule_id`: the known fields and the rule's own (a typed path is no known
    /// field). Built on first use; its list is renewed only when the names changed.
    fn mongo_filter_field_pick(
        &mut self,
        tab_id: u64,
        rule_id: u64,
        field: &str,
        columns: &[String],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> ColumnPick {
        let mut names = columns.to_vec();
        if !field.is_empty() && !names.iter().any(|name| name == field) {
            names.push(field.to_owned());
        }
        let choices = |names: &[String]| names.iter().map(|name| ColumnChoice::new(name, None, false)).collect::<Vec<_>>();
        if let Some(entry) = self.mongo_ui.filter_field_picks.get_mut(&(tab_id, rule_id)) {
            if entry.names != names {
                set_column_pick(&entry.pick, choices(&names), field, window, cx);
                entry.names = names;
            } else if entry.pick.read(cx).selected_value().as_deref().unwrap_or_default() != field {
                let field = field.to_owned();
                entry.pick.update(cx, |state, cx| state.set_selected_values(&[field], window, cx));
            }
            return entry.pick.clone();
        }
        let pick = new_column_pick(choices(&names), field, window, cx);
        cx.subscribe_in(&pick, window, move |this: &mut Self, _, event: &ColumnPickEvent, window, cx| {
            if let ColumnPickEvent::Change(picked) = event {
                if let Some(name) = picked.first().cloned() {
                    this.select_mongo_filter_field(tab_id, rule_id, name, window, cx);
                }
            }
        })
        .detach();
        self.mongo_ui.filter_field_picks.insert((tab_id, rule_id), FieldPick { pick: pick.clone(), names });
        pick
    }
}

impl AppRoot {
    #[allow(clippy::too_many_arguments)] // each parameter is one input of the operation; a parameter struct would only rename the list
    pub(in crate::app) fn render_mongo_column_popover(
        &mut self,
        tab_id: u64,
        columns: Vec<String>,
        visible_columns: HashSet<String>,
        projection_draft_columns: HashSet<String>,
        column_tab: crate::mongo_result::MongoColumnTab,
        column_search: String,
        pending: usize,
        open: bool,
        trigger: Button,
        search_editor: gpui::Entity<InputState>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let selected = match column_tab {
            crate::mongo_result::MongoColumnTab::Visible => visible_columns,
            crate::mongo_result::MongoColumnTab::Projection => projection_draft_columns.clone(),
        };
        // Visible tab: columns outside the projection draft are not available.
        let unavailable = match column_tab {
            crate::mongo_result::MongoColumnTab::Visible => columns
                .iter()
                .filter(|name| !projection_draft_columns.contains(*name))
                .cloned()
                .collect(),
            crate::mongo_result::MongoColumnTab::Projection => HashSet::new(),
        };
        let tab_visible = Button::new(("mongo-column-tab-visible", tab_id))
            .with_size(gpui_component::Size::XSmall)
            .debug_selector(|| "mongo-column-tab-visible".into())
            .label("Visible")
            .flex_1()
            .h(px(24.0))
            .compact()
            .ghost()
            .selected(column_tab == crate::mongo_result::MongoColumnTab::Visible)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.set_mongo_column_tab(tab_id, crate::mongo_result::MongoColumnTab::Visible, cx);
            }));
        let tab_projection = Button::new(("mongo-column-tab-projection", tab_id))
            .with_size(gpui_component::Size::XSmall)
            .debug_selector(|| "mongo-column-tab-projection".into())
            .label("Projection")
            .flex_1()
            .h(px(24.0))
            .compact()
            .ghost()
            .selected(column_tab == crate::mongo_result::MongoColumnTab::Projection)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.set_mongo_column_tab(
                    tab_id,
                    crate::mongo_result::MongoColumnTab::Projection,
                    cx,
                );
            }));
        let tab_switch = div()
            .debug_selector(|| "mongo-column-tabs".into())
            .h(px(26.0))
            .w_full()
            .flex()
            .items_center()
            .gap(px(0.0))
            .p(px(2.0))
            .rounded(px(6.0))
            .bg(theme::background())
            .child(tab_visible)
            .child(tab_projection)
            .into_any_element();
        let footer = match column_tab {
            crate::mongo_result::MongoColumnTab::Visible => column_picker_footer(
                "mongo-column",
                "At least one column stays visible",
                Button::new(("mongo-column-show-all", tab_id))
                    .with_size(gpui_component::Size::XSmall)
                    .label("Show all")
                    .compact()
                    .ghost()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.show_all_mongo_columns(tab_id, cx);
                    })),
            ),
            crate::mongo_result::MongoColumnTab::Projection => column_picker_footer(
                "mongo-column",
                "Projection applies on query",
                div()
                    .flex()
                    .gap(px(4.0))
                    .child(
                        Button::new(("mongo-column-select-all", tab_id))
                            .with_size(gpui_component::Size::XSmall)
                            .label("Select all")
                            .compact()
                            .ghost()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.select_all_mongo_projection(tab_id, cx);
                            })),
                    )
                    .child(
                        Button::new(("mongo-column-apply", tab_id))
                            .with_size(gpui_component::Size::XSmall)
                            .label("Apply")
                            .compact()
                            .primary()
                            .disabled(pending > 0)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.apply_mongo_projection(tab_id, cx);
                            })),
                    ),
            ),
        };
        self.render_column_picker(
            ColumnPicker {
                prefix: "mongo-column",
                tab_id,
                columns,
                selected,
                unavailable,
                search: column_search,
                open,
                locked: false,
                tabs: Some(tab_switch),
                footer,
                trigger,
                search_editor,
            },
            move |this, name, cx| this.toggle_mongo_column(tab_id, name, cx),
            move |this, open, cx| this.set_mongo_columns_open(tab_id, open, cx),
            cx,
        )
    }

    pub(in crate::app) fn render_mongo_filter_menu(
        &self,
        tab_id: u64,
        target: crate::mongo_result::MongoFilterMenu,
        rule: &crate::mongo_result::MongoFilterRule,
        trigger: Button,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let rule_id = match target {
            crate::mongo_result::MongoFilterMenu::Mode(rule_id)
            | crate::mongo_result::MongoFilterMenu::ValueType(rule_id)
            | crate::mongo_result::MongoFilterMenu::Conjunction(rule_id) => rule_id,
        };
        let root = cx.entity().downgrade();
        match target {
            crate::mongo_result::MongoFilterMenu::Mode(_) => {
                let selected = rule.mode;
                trigger
                    .dropdown_menu(move |mut menu, _, _| {
                        for mode in [
                            crate::mongo_result::MongoFilterMode::Equals,
                            crate::mongo_result::MongoFilterMode::NotEquals,
                            crate::mongo_result::MongoFilterMode::Contains,
                            crate::mongo_result::MongoFilterMode::NotContains,
                            crate::mongo_result::MongoFilterMode::GreaterThan,
                            crate::mongo_result::MongoFilterMode::GreaterThanOrEqual,
                            crate::mongo_result::MongoFilterMode::LessThan,
                            crate::mongo_result::MongoFilterMode::LessThanOrEqual,
                            crate::mongo_result::MongoFilterMode::IsNull,
                            crate::mongo_result::MongoFilterMode::IsNotNull,
                        ] {
                            let root = root.clone();
                            menu = menu.item(
                                PopupMenuItem::new(mongo_filter_mode_label(mode))
                                    .checked(mode == selected)
                                    .on_click(move |_, _, app| {
                                        let _ = root.update(app, |this, cx| {
                                            this.update_mongo_filter_rule(
                                                tab_id,
                                                rule_id,
                                                |rule| rule.mode = mode,
                                                cx,
                                            );
                                        });
                                    }),
                            );
                        }
                        menu.max_w(px(220.0)).max_h(px(300.0)).scrollable(true)
                    })
                    .into_any_element()
            }
            crate::mongo_result::MongoFilterMenu::ValueType(_) => {
                let selected = rule.value_type;
                trigger
                    .dropdown_menu(move |mut menu, _, _| {
                        for value_type in [
                            crate::mongo_result::MongoFilterValueType::Auto,
                            crate::mongo_result::MongoFilterValueType::String,
                            crate::mongo_result::MongoFilterValueType::Number,
                            crate::mongo_result::MongoFilterValueType::Boolean,
                            crate::mongo_result::MongoFilterValueType::ObjectId,
                            crate::mongo_result::MongoFilterValueType::Date,
                            crate::mongo_result::MongoFilterValueType::Int32,
                            crate::mongo_result::MongoFilterValueType::Int64,
                            crate::mongo_result::MongoFilterValueType::Decimal128,
                            crate::mongo_result::MongoFilterValueType::Json,
                        ] {
                            let root = root.clone();
                            menu = menu.item(
                                PopupMenuItem::new(mongo_filter_type_label(value_type))
                                    .checked(value_type == selected)
                                    .on_click(move |_, _, app| {
                                        let _ = root.update(app, |this, cx| {
                                            this.update_mongo_filter_rule(
                                                tab_id,
                                                rule_id,
                                                |rule| rule.value_type = value_type,
                                                cx,
                                            );
                                        });
                                    }),
                            );
                        }
                        menu.max_w(px(160.0)).max_h(px(300.0)).scrollable(true)
                    })
                    .into_any_element()
            }
            crate::mongo_result::MongoFilterMenu::Conjunction(_) => {
                let selected = rule.conjunction;
                trigger
                    .dropdown_menu(move |mut menu, _, _| {
                        for conjunction in [
                            crate::mongo_result::MongoFilterConjunction::And,
                            crate::mongo_result::MongoFilterConjunction::Or,
                        ] {
                            let root = root.clone();
                            menu = menu.item(
                                PopupMenuItem::new(mongo_filter_conjunction_label(conjunction))
                                    .checked(conjunction == selected)
                                    .on_click(move |_, _, app| {
                                        let _ = root.update(app, |this, cx| {
                                            this.update_mongo_filter_rule(
                                                tab_id,
                                                rule_id,
                                                |rule| rule.conjunction = conjunction,
                                                cx,
                                            );
                                        });
                                    }),
                            );
                        }
                        menu.max_w(px(100.0))
                    })
                    .into_any_element()
            }
        }
    }

    #[allow(clippy::too_many_arguments)] // each parameter is one input of the operation; a parameter struct would only rename the list
    pub(in crate::app) fn render_mongo_filter_popover(
        &mut self,
        tab_id: u64,
        columns: Vec<String>,
        rules: Vec<crate::mongo_result::MongoFilterRule>,
        error: Option<String>,
        open: bool,
        trigger: Button,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut rows = div().flex().flex_col();
        for (index, rule) in rules.iter().enumerate() {
            let rule_id = rule.id;
            let field = rule.field.clone();
            let mode = rule.mode;
            let value_type = rule.value_type;
            let value = rule.value.clone();
            let conjunction_value = rule.conjunction;
            let value_editor = mode
                .needs_value()
                .then(|| self.mongo_filter_rule_editor(tab_id, rule_id, value, false, window, cx));
            let field_pick = self.mongo_filter_field_pick(tab_id, rule_id, &field, &columns, window, cx);
            let mode_button = mongo_filter_dropdown_button(
                mongo_filter_element_id("mongo-filter-mode", tab_id, rule_id),
                mongo_filter_mode_label(mode),
                px(94.0),
                format!("mongo-filter-mode-label-{rule_id}"),
            );
            let type_button = mongo_filter_dropdown_button(
                mongo_filter_element_id("mongo-filter-type", tab_id, rule_id),
                mongo_filter_type_label(value_type),
                px(88.0),
                format!("mongo-filter-type-label-{rule_id}"),
            )
            .disabled(!mode.needs_value());
            if index > 0 {
                let target = crate::mongo_result::MongoFilterMenu::Conjunction(rule_id);
                let conjunction_button = Button::new(mongo_filter_element_id(
                    "mongo-filter-conjunction",
                    tab_id,
                    rule_id,
                ))
                .with_size(gpui_component::Size::XSmall)
                .label(mongo_filter_conjunction_label(conjunction_value))
                .compact()
                .dropdown_caret(true)
                .h(px(20.0));
                rows = rows.child(
                    div()
                        .debug_selector(|| "mongo-filter-conjunction-row".into())
                        .h(px(20.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(self.render_mongo_filter_menu(
                            tab_id,
                            target,
                            rule,
                            conjunction_button,
                            cx,
                        )),
                );
            }
            let remove = ui::icon_button(
                mongo_filter_element_id("mongo-filter-remove", tab_id, rule_id),
                IconName::Close,
                t!("grid.remove_rule"),
            )
            .with_size(gpui_component::Size::XSmall)
            .disabled(rules.len() == 1)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.remove_mongo_filter_rule(tab_id, rule_id, cx);
            }));
            let mut row = div()
                .debug_selector(|| "mongo-filter-rule-row".into())
                .h(px(32.0))
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .debug_selector(|| format!("mongo-filter-field-control-{rule_id}"))
                        .w(px(104.0))
                        .h(px(32.0))
                        // Searchable, and offers what was typed: a nested path (`a.b`) or a field the sample lacks.
                        // As tall as the mode and type buttons and the value input beside it.
                        .child(
                            <Combobox<_> as Styled>::h(
                                Combobox::new(&field_pick)
                                    .with_size(gpui_component::Size::XSmall)
                                    .placeholder(t!("grid.column"))
                                    .search_placeholder(t!("grid.search_columns"))
                                    .menu_width(px(240.0)),
                                px(32.0),
                            ),
                        ),
                )
                .child(
                    div()
                        .debug_selector(|| "mongo-filter-mode-control".into())
                        .child(self.render_mongo_filter_menu(
                            tab_id,
                            crate::mongo_result::MongoFilterMenu::Mode(rule_id),
                            rule,
                            mode_button,
                            cx,
                        )),
                )
                .child(
                    div()
                        .debug_selector(|| format!("mongo-filter-type-control-{rule_id}"))
                        .child(self.render_mongo_filter_menu(
                            tab_id,
                            crate::mongo_result::MongoFilterMenu::ValueType(rule_id),
                            rule,
                            type_button,
                            cx,
                        )),
                );
            if let Some(value_editor) = value_editor {
                let editor = value_editor.clone();
                row = row.child(
                    div()
                        .debug_selector(|| format!("mongo-filter-value-control-{rule_id}"))
                        .w(px(104.0))
                        .h(px(32.0))
                        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                            editor.update(cx, |state, cx| state.focus(window, cx));
                            window.prevent_default();
                        })
                        .child(<Input as Styled>::h(
                            Input::new(&value_editor)
                                .appearance(true)
                                .with_size(gpui_component::Size::XSmall),
                            px(32.0),
                        )),
                );
            } else {
                row = row.child(
                    div()
                        .w(px(98.0))
                        .h(px(32.0))
                        .flex()
                        .items_center()
                        .px(px(8.0))
                        .rounded(px(4.0))
                        .border_1()
                        .border_color(theme::border())
                        .text_size(px(12.0))
                        .text_color(theme::text_muted())
                        .child(t!("grid.no_value")),
                );
            }
            rows = rows.child(row.child(remove));
        }
        let add = Button::new(("mongo-filter-add", tab_id))
            .with_size(gpui_component::Size::XSmall)
            .icon(Icon::new(IconName::Plus).size(px(14.0)))
            .label(t!("grid.add_rule"))
            .compact()
            .ghost()
            .h(px(28.0))
            .on_click(cx.listener(move |this, _, _, cx| {
                let field = this.grid(tab_id).column_name(0).unwrap_or("").to_string();
                if let Some(runtime) = this.workspace.runtime_mut(tab_id) {
                    runtime.mongo.add_filter_rule(field);
                    runtime.mongo.mark_filter_draft();
                }
                this.notify_tab(tab_id, cx);
            }));
        let reset = Button::new(("mongo-filter-reset", tab_id))
            .with_size(gpui_component::Size::XSmall)
            .label(t!("grid.reset_rules"))
            .tooltip(t!("grid.reset_rules_tooltip"))
            .compact()
            .ghost()
            .h(px(28.0))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.reset_mongo_filter_builder(tab_id, cx);
            }));
        let clear = Button::new(("mongo-filter-clear", tab_id))
            .debug_selector(|| "mongo-filter-clear".into())
            .with_size(gpui_component::Size::XSmall)
            .icon(Icon::new(IconName::Delete).size(px(14.0)))
            .label(t!("grid.clear_filter"))
            .tooltip(t!("grid.clear_filter_tooltip"))
            .compact()
            .ghost()
            .h(px(28.0))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.clear_mongo_filters(tab_id, true, window, cx);
            }));
        let apply = Button::new(("mongo-filter-apply", tab_id))
            .with_size(gpui_component::Size::XSmall)
            .label(t!("grid.apply_filter"))
            .compact()
            .primary()
            .h(px(28.0))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.apply_mongo_filter_rules(tab_id, window, cx);
            }));
        let focus = self.view_mut(tab_id).mongo.filter_focus.get_or_insert_with(|| cx.focus_handle()).clone();
        let panel = div()
            .id("mongo-filter-panel")
            .debug_selector(|| "mongo-filter-panel".into())
            // Escape closes the builder: with the panel itself focused (a key press) or from a field
            // inside it that does not use the key (the action).
            .track_focus(&focus)
            .key_context("MongoFilterBuilder")
            // A field list that is open takes the key first (it closes), the builder closes on the next one.
            .on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" && !gpui_component::GlobalState::is_in_deferred_context(cx) {
                    this.close_mongo_filter_builder(tab_id, window, cx);
                    cx.stop_propagation();
                }
            }))
            .on_action(cx.listener(move |this, _: &gpui_component::input::Escape, window, cx| {
                if gpui_component::GlobalState::is_in_deferred_context(cx) {
                    // The key goes on to the list (its Cancel is the next binding): an action stops here otherwise.
                    cx.propagate();
                } else {
                    this.close_mongo_filter_builder(tab_id, window, cx);
                }
            }))
            .w(px(468.0))
            .p(px(12.0))
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(
                div()
                    .debug_selector(|| "mongo-filter-header".into())
                    .h(px(28.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(theme::text())
                            .child(t!("grid.filter")),
                    )
                    .child(clear),
            )
            .child(rows)
            .when_some(error, |element, error| {
                element.child(
                    div()
                        .text_size(px(10.0))
                        .text_color(theme::danger())
                        .child(error),
                )
            })
            .child(
                div()
                    .debug_selector(|| "mongo-filter-footer".into())
                    .h(px(28.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(add)
                    .child(div().flex().gap(px(4.0)).child(reset).child(apply)),
            )
            .bg(theme::surface())
            .border_1()
            .border_color(theme::border())
            .rounded(px(6.0))
            .shadow_lg()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .into_any_element();
        let trigger_focus = focus.clone();
        let trigger = trigger.on_click(cx.listener(move |this, _, window, cx| {
            let field = this.grid(tab_id).column_name(0).unwrap_or("").to_string();
            let mut opened = false;
            if let Some(runtime) = this.workspace.runtime_mut(tab_id) {
                runtime.mongo.filter_open = !runtime.mongo.filter_open;
                opened = runtime.mongo.filter_open;
                if runtime.mongo.filter_open {
                    runtime.mongo.ensure_filter_rule(field);
                } else {
                    runtime.mongo.close_filter_menu();
                }
            }
            if opened {
                window.focus(&trigger_focus, cx);
            }
            this.notify_tab(tab_id, cx);
        }));
        let trigger_bounds = self.view(tab_id).mongo.filter_trigger_bounds.clone();
        let trigger = div()
            .id(("mongo-filter-anchor", tab_id))
            .relative()
            .child(trigger)
            .child(
                gpui::canvas(
                    move |bounds, _, _| *trigger_bounds.borrow_mut() = Some(bounds),
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .into_any_element();
        let overlay = open
            .then(|| *self.view(tab_id).mongo.filter_trigger_bounds.borrow())
            .flatten()
            .map(|bounds| {
                super::super::window_overlay(
                    window,
                    div()
                        .debug_selector(|| "mongo-filter-overlay".into())
                        .size_full()
                        .occlude()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                if let Some(runtime) = this.workspace.runtime_mut(tab_id) {
                                    runtime.mongo.filter_open = false;
                                    runtime.mongo.close_filter_menu();
                                }
                                this.notify_tab(tab_id, cx);
                            }),
                        )
                        .child(
                            gpui::anchored()
                                .position(Point::new(bounds.left(), bounds.bottom() + px(2.0)))
                                .snap_to_window_with_margin(px(8.0))
                                .child(panel),
                        ),
                )
            });
        div().child(trigger).children(overlay).into_any_element()
    }
}

impl AppRoot {
    /// Closes the filter builder (Escape); the rules stay as they are. The keyboard focus was in its panel,
    /// which is gone now: it goes to the grid, so the keys keep working.
    pub(in crate::app) fn close_mongo_filter_builder(&mut self, tab_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
            if !runtime.mongo.filter_open {
                return;
            }
            runtime.mongo.filter_open = false;
            runtime.mongo.close_filter_menu();
        }
        let in_panel = self.view(tab_id).mongo.filter_focus.as_ref().is_some_and(|panel| panel.contains_focused(window, cx));
        if in_panel {
            self.view_mut(tab_id).grid_focus(cx).focus(window, cx);
        }
        self.notify_tab(tab_id, cx);
    }
}
