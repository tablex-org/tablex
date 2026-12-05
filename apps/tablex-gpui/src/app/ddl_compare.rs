//! Compare DDL: two tables or views of the tree (of one connection or two) shown as a line diff in a read-only tab.
//!
//! "Compare DDL" with exactly two of them selected, or "Compare DDL With…" on one, which asks for the second through the Go to
//! Object dialog. The two definitions are fetched the way the Properties DDL and the source tabs fetch theirs (`describe_object`
//! on each connection's session, off the UI thread). `imara-diff` makes the unified patch; the view is the component's `Diff`
//! (it shows a patch, it does not make one), read-only, with removed and added lines coloured and the changed words inside a
//! line marked. It is shown unified: a DDL line is long and the tab is narrow, and the component gives two
//! columns only half the width each.
//!
//! The tab holds what was fetched and is never persisted. Refresh fetches both again. No migration script is made.
//!
//! The same tab compares two values too (`values`): two cells of a grid, a cell and the clipboard, the editor's text and the
//! clipboard. It then has no source to fetch again; the diff is made off the UI thread, split or unified, with toggles. A compare
//! of grid values shows in the Compare tab of the result tab's Value panel (one per result tab, see [`PanelCompare`]) and can be
//! opened as a workspace tab from there.

pub(super) mod values;

use gpui_component::diff::{Diff, DiffFile, DiffMode, DiffState};

use super::*;
use engine_driver_api::sql::{SchemaObjectKind, SchemaObjectRef, SchemaObjectSource};

/// Where a compare tab stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum CompareStatus {
    Loading,
    Ready,
    Failed(String),
}

/// Which compare a call is about: the workspace Compare tab `Tab(id)`, or the compare of the Value panel of result tab `Panel(id)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum CompareKey {
    Tab(u64),
    Panel(u64),
}

impl CompareKey {
    /// The tab the compare belongs to (for the ids of its elements).
    pub(super) fn id(self) -> u64 {
        match self {
            Self::Tab(id) | Self::Panel(id) => id,
        }
    }
}

/// What a compare of the Value panel is made of, which says what a new selection recompares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CompareSource {
    /// Exactly two selected cells.
    TwoCells,
    /// Exactly two selected rows of a document store.
    Documents,
    /// The marked value against the one selected cell.
    Marked,
    /// The one selected cell against the clipboard.
    Clipboard,
    /// The one selected cell that has a change staged on it, against its stored value.
    Original,
}

/// The values compare of one result tab, shown in the Compare tab of its Value panel.
pub(super) struct PanelCompare {
    pub(super) state: DdlCompareState,
    pub(super) source: CompareSource,
    /// The cells it compares: a selection of the same cells is not diffed again.
    pub(super) at: crate::grid::CellRange,
}

/// One side of a compare.
pub(super) struct CompareSide {
    /// The row it shows the DDL of; `None` for a side that is plain text (a file against its editor).
    pub(super) id: Option<NavigatorNodeId>,
    /// `connection · schema.object`: what the toolbar calls it.
    pub(super) label: String,
}

pub(super) struct DdlCompareState {
    pub(super) left: CompareSide,
    pub(super) right: CompareSide,
    pub(super) status: CompareStatus,
    /// The unified patch of the two definitions (what Copy hands out); `None`: they are identical, or not read yet.
    pub(super) patch: Option<String>,
    pub(super) additions: usize,
    pub(super) deletions: usize,
    pub(super) diff: Option<gpui::Entity<DiffState>>,
    /// What a compare of two values holds (the values, the toggles, what the last diff found); `None` for a DDL or a file.
    pub(super) values: Option<values::ValuesCompare>,
    /// Orders fetches: the answer of an older one is dropped.
    pub(super) fetch: u64,
    task: Option<Task<()>>,
}

/// The unified patch that turns `left` into `right` (3 lines of context), `None` when they are the same text. The two sides are
/// always named `left.sql` and `right.sql` in it: the view shows its own labels.
pub(super) fn unified_patch(left: &str, right: &str) -> Option<String> {
    unified_patch_as(left, right, ("a/left.sql", "b/right.sql"))
}

/// Lines of context around a hunk of the patch.
const CONTEXT: u32 = 3;

/// [`unified_patch`] with the names of the two sides in its header (they decide the language the view highlights). The lines are
/// diffed with Myers' algorithm (`imara-diff`), then slid to where the indentation says a hunk reads best. Its own cut-off (a bound
/// on the edit cost searched per split, about the square root of the line count) keeps the time near linear on any input: past it
/// it takes a good split instead of the best one, so the patch is always right and nearly always the shortest.
fn unified_patch_as(left: &str, right: &str, names: (&str, &str)) -> Option<String> {
    use std::fmt::Write as _;

    let (left, right) = (with_final_newline(left), with_final_newline(right));
    if left == right {
        return None;
    }
    let input = imara_diff::InternedInput::new(left.as_str(), right.as_str());
    let mut diff = imara_diff::Diff::compute(imara_diff::Algorithm::Myers, &input);
    diff.postprocess_lines(&input);
    let hunks: Vec<imara_diff::Hunk> = diff.hunks().collect();
    // Every line ends with a newline here (see `with_final_newline`). The imara-diff printer of unified patches is not used: the
    // header of a first hunk less than 7 lines from the top starts 3 lines too early.
    let line = |side: &[imara_diff::Token], at: u32| input.interner[side[at as usize]];
    // `@@ -3,2 +3 @@`: a count of 1 is left out, and an empty range starts at the line before it (what `diff -u` writes and the
    // view's parser reads).
    let range = |start: u32, len: u32| match len {
        1 => format!("{}", start + 1),
        0 => format!("{start},0"),
        _ => format!("{},{len}", start + 1),
    };
    let mut patch = format!("--- {}\n+++ {}\n", names.0, names.1);
    // Hunks closer than twice the context share one group (and its context lines).
    for group in hunks.chunk_by(|a, b| b.before.start - a.before.end <= 2 * CONTEXT) {
        let (first, last) = (&group[0], &group[group.len() - 1]);
        let start = first.before.start.saturating_sub(CONTEXT);
        let end = (last.before.end + CONTEXT).min(input.before.len() as u32);
        let new_start = first.after.start - (first.before.start - start);
        let new_end = last.after.end + (end - last.before.end);
        // Writing to a String does not fail.
        let _ = writeln!(patch, "@@ -{} +{} @@", range(start, end - start), range(new_start, new_end - new_start));
        let mut at = start;
        for hunk in group {
            (at..hunk.before.start).for_each(|n| _ = write!(patch, " {}", line(&input.before, n)));
            hunk.before.clone().for_each(|n| _ = write!(patch, "-{}", line(&input.before, n)));
            hunk.after.clone().for_each(|n| _ = write!(patch, "+{}", line(&input.after, n)));
            at = hunk.before.end;
        }
        (at..end).for_each(|n| _ = write!(patch, " {}", line(&input.before, n)));
    }
    Some(patch)
}

/// A last line without its newline would make the patch say so on a line of its own.
fn with_final_newline(text: &str) -> String {
    let mut text = text.replace("\r\n", "\n");
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text
}

impl DdlCompareState {
    /// Makes `patch` what the view shows (`None`: nothing differs), with the counts of its lines. The view is made the first time
    /// and kept after, so its scroll stays; `language` is how its lines are highlighted, `None` for plain text.
    fn show_patch(&mut self, patch: Option<String>, language: Option<&str>, mode: DiffMode, cx: &mut Context<AppRoot>) -> Result<(), String> {
        self.patch = patch;
        let mut files = self.patch.as_deref().map(DiffFile::parse).transpose().map_err(|error| error.to_string())?.unwrap_or_default();
        if let Some(language) = language {
            files = files.into_iter().map(|file| file.with_language(language)).collect();
        }
        self.additions = files.iter().map(DiffFile::additions).sum();
        self.deletions = files.iter().map(DiffFile::deletions).sum();
        match (&self.diff, files.is_empty()) {
            (_, true) => self.diff = None,
            (Some(diff), false) => diff.update(cx, |diff, cx| {
                diff.set_files(files, cx);
                diff.set_mode(mode, cx);
            }),
            (None, false) => self.diff = Some(cx.new(|cx| DiffState::new(files, cx).with_mode(mode))),
        }
        Ok(())
    }
}

impl AppRoot {
    /// Whether the row `id` is a table, view or materialized view (what has a DDL to compare).
    fn comparable(&self, id: &NavigatorNodeId) -> bool {
        matches!(id, NavigatorNodeId::Object { .. }) && object_actions::ObjectKind::of(self.navigator.object_kind(id)).is_some()
    }

    /// The two rows "Compare DDL" on `id` compares: `id` and the other one of exactly two selected tables or views.
    pub(super) fn compare_pair(&self, id: &NavigatorNodeId) -> Option<(NavigatorNodeId, NavigatorNodeId)> {
        let selected = self.navigator.selection_in_visible_order();
        if selected.len() != 2 || !selected.contains(id) || !selected.iter().all(|row| self.comparable(row)) {
            return None;
        }
        Some((selected[0].clone(), selected[1].clone()))
    }

    /// "Compare DDL With…" on `id`: asks for the second object with the Go to Object dialog.
    pub(super) fn compare_ddl_with(&mut self, id: &NavigatorNodeId, window: &mut Window, cx: &mut Context<Self>) {
        if self.comparable(id) {
            self.open_goto(Some(super::command_palette::CompareFrom::Ddl(id.clone())), window, cx);
        }
    }

    /// `connection · schema.object`.
    fn compare_label(&self, id: &NavigatorNodeId) -> String {
        let NavigatorNodeId::Object { connection, database, schema, object } = id else { return String::new() };
        let place = if schema.is_empty() { database } else { schema };
        let name = self.saved_connections.iter().find(|saved| saved.matches_id(connection)).map_or(connection.as_str(), |saved| saved.name.as_str());
        format!("{name} \u{00B7} {place}.{object}")
    }

    /// Opens a tab with the diff of the DDL of `left` and `right`, and fetches both.
    pub(super) fn open_ddl_compare(&mut self, left: NavigatorNodeId, right: NavigatorNodeId, cx: &mut Context<Self>) {
        if !self.comparable(&left) || !self.comparable(&right) {
            return;
        }
        let (NavigatorNodeId::Object { connection, object: left_name, .. }, NavigatorNodeId::Object { object: right_name, .. }) = (&left, &right) else { return };
        let title = t!("schema_compare.title_ddl", left = left_name, right = right_name).into_owned();
        let tab_id = self.workspace.open_compare_tab(connection, &title);
        let state = DdlCompareState {
            left: CompareSide { label: self.compare_label(&left), id: Some(left) },
            right: CompareSide { label: self.compare_label(&right), id: Some(right) },
            status: CompareStatus::Loading,
            patch: None,
            additions: 0,
            deletions: 0,
            diff: None,
            values: None,
            fetch: 0,
            task: None,
        };
        self.compare_tabs.insert(tab_id, state);
        self.fetch_compare(tab_id, cx);
        self.activate_tab_ui(tab_id, cx);
        self.notify_chrome(cx);
        cx.notify();
    }

    /// Opens a tab with the diff of two texts that are already at hand (`left` becomes `right`), e.g. a file on disk against
    /// its editor. It has no source to fetch again, so Refresh is off.
    pub(super) fn open_text_compare(&mut self, connection: &str, title: &str, left: (String, &str), right: (String, &str), cx: &mut Context<Self>) {
        let tab_id = self.workspace.open_compare_tab(connection, title);
        let state = DdlCompareState {
            left: CompareSide { label: left.1.to_owned(), id: None },
            right: CompareSide { label: right.1.to_owned(), id: None },
            status: CompareStatus::Loading,
            patch: None,
            additions: 0,
            deletions: 0,
            diff: None,
            values: None,
            fetch: 0,
            task: None,
        };
        self.compare_tabs.insert(tab_id, state);
        self.compare_fetched(tab_id, 0, Ok(left.0), Ok(right.0), cx);
        self.activate_tab_ui(tab_id, cx);
        self.notify_chrome(cx);
        cx.notify();
    }

    /// Fetches both definitions of the tab again (Refresh, and the first time).
    pub(super) fn fetch_compare(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        // A side that is plain text has nothing to fetch again.
        let Some((Some(left), Some(right))) = self.compare_tabs.get(&tab_id).map(|state| (state.left.id.clone(), state.right.id.clone())) else { return };
        let (left_task, right_task) = (self.compare_ddl_task(&left, cx), self.compare_ddl_task(&right, cx));
        let Some(state) = self.compare_tabs.get_mut(&tab_id) else { return };
        state.status = CompareStatus::Loading;
        state.fetch += 1;
        let fetch = state.fetch;
        state.task = Some(cx.spawn(async move |this, cx| {
            let (left, right) = (left_task.await, right_task.await);
            let _ = this.update(cx, |this, cx| this.compare_fetched(tab_id, fetch, left, right, cx));
        }));
        cx.notify();
    }

    /// The definition of the table, view or materialized view `id`, off the UI thread.
    fn compare_ddl_task(&mut self, id: &NavigatorNodeId, cx: &mut Context<Self>) -> Task<Result<String, String>> {
        let NavigatorNodeId::Object { connection, database, schema, object } = id else {
            return cx.spawn(async move |_, _| Err("This row has no definition.".to_owned()));
        };
        let materialized = self.navigator.object_kind(id) == Some(KindOfObject::MaterializedView);
        let missing = |what: &str| format!("The server returned no definition for {what}.");
        if let Some(service) = self.scenario_ui.service.as_ref() {
            let result = if materialized {
                let reference = SchemaObjectRef { database: Some(database.clone()), schema: Some(schema.clone()), kind: SchemaObjectKind::MaterializedView, name: object.clone(), arguments: None, table: None, identity: None };
                crate::ui_fixture::schema_object_source(service.scenario().fixture, &reference).map_err(|error| error.to_string())
            } else {
                crate::ui_fixture_properties::table_properties(service.scenario().fixture, connection, schema, object)
                    .and_then(|properties| properties.ddl.filter(|ddl| !ddl.trim().is_empty()).ok_or_else(|| missing(object)))
            };
            return cx.spawn(async move |_, _| result);
        }
        let Some(session) = self.driver_runtime.sessions.get(connection).cloned() else {
            return cx.spawn(async move |_, _| Err("The connection is not open.".to_owned()));
        };
        let (database, schema, object) = (database.clone(), schema.clone(), object.clone());
        let work = cx.background_executor().spawn(async move {
            smol::unblock(move || -> Result<String, String> {
                let text = if materialized {
                    let reference = SchemaObjectRef { database: Some(database), schema: Some(schema), kind: SchemaObjectKind::MaterializedView, name: object.clone(), arguments: None, table: None, identity: None };
                    let request = serde_json::to_value(&reference).map_err(|error| error.to_string())?;
                    let described = session.describe_object(&request).map_err(|error| error.to_string())?;
                    serde_json::from_value::<SchemaObjectSource>(described).map(|described| described.source).map_err(|error| error.to_string())?
                } else {
                    let request = serde_json::to_value(engine_driver_api::sql::SqlObjectRef {
                        database: Some(database).filter(|database| !database.is_empty()),
                        schema: Some(schema).filter(|schema| !schema.is_empty()),
                        object: object.clone(),
                    })
                    .map_err(|error| error.to_string())?;
                    let described = session.describe_object(&request).map_err(|error| error.to_string())?;
                    serde_json::from_value::<crate::catalog::TableProperties>(described).map_err(|error| error.to_string())?.ddl.unwrap_or_default()
                };
                Some(text).filter(|text| !text.trim().is_empty()).ok_or_else(|| format!("The server returned no definition for {object}."))
            })
            .await
        });
        cx.spawn(async move |_, _| work.await.map_err(|error| crate::sessions::redact_secrets(&error)))
    }

    fn compare_fetched(&mut self, tab_id: u64, fetch: u64, left: Result<String, String>, right: Result<String, String>, cx: &mut Context<Self>) {
        let Some(state) = self.compare_tabs.get_mut(&tab_id).filter(|state| state.fetch == fetch) else { return };
        state.task = None;
        let (left, right) = match (left, right) {
            (Ok(left), Ok(right)) => (left, right),
            (Err(error), _) | (_, Err(error)) => {
                state.status = CompareStatus::Failed(error);
                return cx.notify();
            }
        };
        let patch = unified_patch(&left, &right);
        state.status = match state.show_patch(patch, Some("sql"), DiffMode::Unified, cx) {
            Ok(()) => CompareStatus::Ready,
            Err(error) => CompareStatus::Failed(error),
        };
        cx.notify();
    }

    /// The state of the compare `key` names.
    pub(super) fn compare_state(&self, key: CompareKey) -> Option<&DdlCompareState> {
        match key {
            CompareKey::Tab(id) => self.compare_tabs.get(&id),
            CompareKey::Panel(id) => self.panel_compares.get(&id).map(|panel| &panel.state),
        }
    }

    pub(super) fn compare_state_mut(&mut self, key: CompareKey) -> Option<&mut DdlCompareState> {
        match key {
            CompareKey::Tab(id) => self.compare_tabs.get_mut(&id),
            CompareKey::Panel(id) => self.panel_compares.get_mut(&id).map(|panel| &mut panel.state),
        }
    }

    fn copy_compare(&self, key: CompareKey, cx: &mut Context<Self>) {
        if let Some(patch) = self.compare_state(key).and_then(|state| state.patch.clone()) {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(patch));
        }
    }

    /// The content of a compare tab: the toolbar (what is compared, Copy, Refresh) over the diff, or the state the fetch is in.
    pub(super) fn render_compare_tab(&mut self, tab_id: u64, cx: &mut Context<Self>) -> gpui::Stateful<Div> {
        let body = if self.compare_tabs.contains_key(&tab_id) { self.compare_body(CompareKey::Tab(tab_id), cx) } else { div().flex_1() };
        body.id(("compare-tab", tab_id)).debug_selector(|| "compare-tab".into())
    }

    /// What a compare shows, in the workspace tab and in the Value panel alike: the toolbar (the delta chip, the value controls,
    /// Copy, and Refresh for a DDL) and the legend over the diff, or the state it is in. Empty without the state.
    pub(super) fn compare_body(&self, key: CompareKey, cx: &mut Context<Self>) -> Div {
        let tab_id = key.id();
        let Some(state) = self.compare_state(key) else {
            return div().flex_1();
        };
        let (status, diff, has_patch) = (state.status.clone(), state.diff.clone(), state.patch.is_some());
        let (left, right) = (state.left.label.clone(), state.right.label.clone());
        let counts = (state.additions, state.deletions);
        let refreshable = state.left.id.is_some() && state.right.id.is_some();
        let values = state.values.as_ref().map(values::ValuesCompare::view);
        let button =|id: &'static str, icon: &'static str, label: std::borrow::Cow<'static, str>, enabled: bool| {
            Button::new((id, tab_id)).icon(Icon::empty().path(icon).size(px(14.0))).label(label).with_size(Size::Small).compact().outline().disabled(!enabled)
        };
        let wrap = |id: &'static str, button: Button| div().debug_selector(move || id.into()).child(button);
        let actions = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(6.0))
            .when_some(values.as_ref(), |this, view| this.child(Self::value_controls(key, view, cx)))
            .child(wrap(
                "compare-copy",
                button("compare-copy", "icons/copy.svg", t!("menu.copy"), has_patch).on_click(cx.listener(move |this, _, _, cx| this.copy_compare(key, cx))),
            ))
            .when(values.is_none(), |this| {
                this.child(wrap(
                    "compare-refresh",
                    button("compare-refresh", "icons/refresh-cw.svg", t!("menu.refresh"), refreshable && status != CompareStatus::Loading).on_click(cx.listener(move |this, _, _, cx| this.fetch_compare(tab_id, cx))),
                ))
            });
        let side = |sign: &'static str, label: String, color: gpui::Rgba, null: Option<&'static str>| {
            div()
                .flex()
                .items_center()
                .gap(px(4.0))
                .text_size(px(11.0))
                .text_color(color)
                .child(sign)
                .child(div().text_color(theme::text()).child(label))
                .when_some(null, |this, selector| {
                    this.child(
                        div()
                            .debug_selector(move || selector.into())
                            .px(px(4.0))
                            .rounded(px(3.0))
                            .border_1()
                            .border_color(theme::border())
                            .text_size(px(10.0))
                            .text_color(theme::text_muted())
                            .child("NULL"),
                    )
                })
        };
        let nulls = values.as_ref().map_or((false, false), |view| view.null);
        let delta = values.as_ref().and_then(|view| view.delta.clone());
        let legend = div()
            .debug_selector(|| "compare-legend".into())
            .flex_shrink_0()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(px(16.0))
            .gap_y(px(2.0))
            .px(px(12.0))
            .py(px(4.0))
            .border_b_1()
            .border_color(theme::border())
            .child(side("\u{2212}", left, theme::danger(), nulls.0.then_some("compare-null-left")))
            .child(side("+", right, theme::success(), nulls.1.then_some("compare-null-right")))
            .child(div().flex_1())
            .when(values.as_ref().is_some_and(|view| view.identical), |this| {
                this.child(
                    div()
                        .debug_selector(|| "compare-identical-note".into())
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .text_size(px(11.0))
                        .text_color(theme::text_muted())
                        .child(Icon::empty().path("icons/check.svg").size(px(12.0)).text_color(theme::success()))
                        .child(t!("ddl.values_identical_short").into_owned()),
                )
            })
            .when(values.as_ref().is_some_and(|view| view.whitespace_only && view.note.is_none()), |this| {
                this.child(div().debug_selector(|| "compare-whitespace-note".into()).text_size(px(11.0)).text_color(theme::text_muted()).child(t!("ddl.only_whitespace_differs").into_owned()))
            })
            .when(status == CompareStatus::Ready && (values.is_none() || has_patch), |this| {
                this.child(div().debug_selector(|| "compare-counts".into()).text_size(px(11.0)).text_color(theme::text_muted()).child(t!("sidebar.compare_counts", added = counts.0, removed = counts.1).into_owned()))
            });
        let note = |selector: &'static str, text: String, color: gpui::Rgba| {
            div().debug_selector(move || selector.into()).flex_1().p(px(16.0)).text_size(px(12.0)).text_color(color).child(text).into_any_element()
        };
        let value_note = values.as_ref().and_then(|view| view.note.clone()).filter(|_| status == CompareStatus::Ready);
        let body = match (&status, diff) {
            (CompareStatus::Ready, _) if value_note.is_some() => {
                let (selector, lines) = value_note.unwrap_or_default();
                div()
                    .debug_selector(move || selector.into())
                    .flex_1()
                    .p(px(16.0))
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .text_size(px(12.0))
                    .text_color(theme::text_muted())
                    .children(lines)
                    .into_any_element()
            }
            (CompareStatus::Ready, Some(diff)) => div()
                .debug_selector(|| "compare-diff".into())
                .flex_1()
                .min_h_0()
                .font_family("Menlo")
                .text_size(px(12.0))
                .child(Diff::new(&diff).header_visible(false).soft_wrap(values.is_some()).h_full())
                .into_any_element(),
            (CompareStatus::Ready, None) => note("compare-identical", t!("sidebar.compare_identical").into_owned(), theme::text_muted()),
            (CompareStatus::Failed(error), _) => note("compare-error", error.clone(), theme::danger()),
            _ => note("compare-loading", t!("sidebar.compare_loading").into_owned(), theme::text_muted()),
        };
        // The Value panel is narrow and its tab already says Compare: no title, the modes and the icon actions on one line,
        // the options under them.
        let toolbar = match (key, values.as_ref()) {
            (CompareKey::Panel(_), Some(view)) => div()
                .debug_selector(|| "compare-panel-toolbar".into())
                .flex_shrink_0()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .px(px(8.0))
                .py(px(6.0))
                .border_b_1()
                .border_color(theme::border())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .child(Self::value_modes(key, view, cx))
                        .child(div().flex_1())
                        .child(Self::swap_button(key, true, cx))
                        .child(wrap(
                            "compare-copy",
                            Button::new(("compare-copy", tab_id))
                                .icon(Icon::empty().path("icons/copy.svg").size(px(14.0)))
                                .with_size(Size::Small)
                                .compact()
                                .ghost()
                                .tooltip(t!("menu.copy"))
                                .disabled(!has_patch)
                                .on_click(cx.listener(move |this, _, _, cx| this.copy_compare(key, cx))),
                        )),
                )
                // How far apart the two are gets a line of its own: it is the answer, and a long one does not fit beside the modes.
                .when_some(delta, |this, delta| this.child(div().flex().child(Self::delta_chip(key, delta, cx))))
                .child(Self::value_checks(key, view, cx))
                .into_any_element(),
            _ => Self::properties_toolbar(
                if values.is_some() { t!("grid.compare_values").into_owned() } else { t!("sidebar.compare_title").into_owned() },
                div().flex_1().flex().items_center().when_some(delta, |this, delta| this.child(Self::delta_chip(key, delta, cx))),
            )
            .child(actions)
            .into_any_element(),
        };
        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme::background())
            .child(toolbar)
            .child(legend)
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_patch_of_two_definitions_marks_what_changed_and_nothing_when_they_are_the_same() {
        let left = "CREATE TABLE t (\n  id integer,\n  name text\n);";
        let right = "CREATE TABLE t (\n  id bigint,\n  name text,\n  born date\n);\n";
        let patch = unified_patch(left, right).expect("they differ");
        assert!(patch.starts_with("--- a/left.sql\n+++ b/right.sql\n@@"), "{patch}");
        assert!(patch.contains("\n-  id integer,\n") && patch.contains("\n+  id bigint,\n") && patch.contains("\n+  born date\n"), "{patch}");
        // A line that only differs at the end of the text is no change, nor is the line ending style.
        assert_eq!(unified_patch("a\nb", "a\r\nb\n"), None);
        assert_eq!(unified_patch(left, left), None);
        // The component reads what is made.
        let files = DiffFile::parse(&patch).expect("a patch the view can parse");
        assert_eq!(files.len(), 1);
        assert_eq!((files[0].additions(), files[0].deletions()), (3, 2));
    }

    /// The `+` and `-` lines of a patch, counted without parsing it (a big patch is slow to parse).
    fn changed_lines(patch: &str) -> (usize, usize) {
        let added = patch.lines().filter(|line| line.starts_with('+') && !line.starts_with("+++ ")).count();
        let removed = patch.lines().filter(|line| line.starts_with('-') && !line.starts_with("--- ")).count();
        (added, removed)
    }

    /// Checks every hunk of `patch` against the two texts: its header says where its lines are and how many, and they are those.
    fn check_hunks(patch: &str, left: &str, right: &str) {
        let (left, right) = (with_final_newline(left), with_final_newline(right));
        let (left, right): (Vec<&str>, Vec<&str>) = (left.lines().collect(), right.lines().collect());
        let range = |text: &str| {
            let (start, len) = text.split_once(',').map_or((text, "1"), |(start, len)| (start, len));
            let (start, len): (usize, usize) = (start.parse().unwrap(), len.parse().unwrap());
            // An empty range names the line before it.
            (if len == 0 { start } else { start - 1 }, len)
        };
        for hunk in patch.split("\n@@ ").skip(1) {
            let (header, body) = hunk.split_once(" @@\n").expect("a header");
            let (old, new) = header.split_once(" +").expect("two ranges");
            let ((old_start, old_len), (new_start, new_len)) = (range(old.trim_start_matches('-')), range(new));
            let mut old_lines = Vec::new();
            let mut new_lines = Vec::new();
            for line in body.lines().take_while(|line| !line.starts_with("@@ ")) {
                match line.split_at(1) {
                    (" ", text) => (old_lines.push(text), new_lines.push(text)),
                    ("-", text) => (old_lines.push(text), ()),
                    ("+", text) => (new_lines.push(text), ()),
                    _ => panic!("a line of a hunk: {line:?}"),
                };
            }
            assert_eq!((old_lines.len(), new_lines.len()), (old_len, new_len), "{header}");
            assert_eq!(old_lines, left[old_start..old_start + old_len], "{header}");
            assert_eq!(new_lines, right[new_start..new_start + new_len], "{header}");
        }
    }

    #[test]
    fn identical_sides_and_empty_sides() {
        assert_eq!(unified_patch("", ""), None);
        assert_eq!(unified_patch("a\nb\n", "a\nb\n"), None);
        // An empty side is one empty line (as before): the other side is all added or all removed.
        let added = unified_patch("", "a\nb\n").expect("they differ");
        assert_eq!(changed_lines(&added), (2, 1), "{added}");
        let removed = unified_patch("a\nb\n", "").expect("they differ");
        assert_eq!(changed_lines(&removed), (1, 2), "{removed}");
        assert_eq!(DiffFile::parse(&added).expect("a patch the view reads").len(), 1);
        check_hunks(&added, "", "a\nb\n");
        check_hunks(&removed, "a\nb\n", "");
    }

    #[test]
    fn a_final_newline_on_one_side_only_is_no_change() {
        assert_eq!(unified_patch("a\nb\n", "a\nb"), None);
        assert_eq!(unified_patch("a\nb", "a\nb\n"), None);
        let patch = unified_patch("a\nb", "a\nc\n").expect("they differ");
        assert!(patch.contains("\n-b\n+c\n") && !patch.contains("No newline"), "{patch}");
    }

    #[test]
    fn crlf_and_lf_are_the_same_text() {
        assert_eq!(unified_patch("a\r\nb\r\nc", "a\nb\nc\n"), None);
        // A real change among CRLF lines is the one line, whatever the other side uses.
        let patch = unified_patch("a\r\nb\r\nc\r\n", "a\nx\nc\n").expect("they differ");
        assert_eq!(changed_lines(&patch), (1, 1), "{patch}");
        assert!(!patch.contains('\r'), "{patch}");
    }

    #[test]
    fn unicode_lines_are_compared_whole() {
        let left = "caf\u{e9}\n\u{65e5}\u{672c}\u{8a9e}\n\u{1f600} smile\ne\u{301}\n";
        let right = "caf\u{e9}\n\u{65e5}\u{672c}\u{8a9e}!\n\u{1f600} smile\n\u{e9}\n";
        let patch = unified_patch(left, right).expect("they differ");
        assert_eq!(changed_lines(&patch), (2, 2), "{patch}");
        assert!(patch.contains("-\u{65e5}\u{672c}\u{8a9e}\n") && patch.contains("+\u{65e5}\u{672c}\u{8a9e}!\n"), "{patch}");
        check_hunks(&patch, left, right);
    }

    #[test]
    fn a_moved_block_is_the_block_removed_and_added() {
        let lines = |range: std::ops::Range<u32>| range.map(|n| format!("line {n}\n")).collect::<String>();
        let left = format!("{}{}{}", lines(0..5), lines(100..110), lines(5..40));
        let right = format!("{}{}{}", lines(0..5), lines(5..40), lines(100..110));
        let patch = unified_patch(&left, &right).expect("they differ");
        // The block is 10 lines, the rest 35: moving the block is the shortest way.
        assert_eq!(changed_lines(&patch), (10, 10), "{patch}");
        check_hunks(&patch, &left, &right);
    }

    #[test]
    fn the_hunks_are_valid_on_random_text_and_the_shortest_when_lines_are_not_repeated_much() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move |bound: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % bound
        };
        // Lines drawn from a small alphabet repeat a lot (the hard case for placing a hunk, and the one in which Myers' own
        // preprocessing treats the most repeated lines as noise, so the script is right but not always the shortest); lines that
        // are all different within a side are matched as the shortest script does.
        for distinct in [false, true] {
            for _ in 0..300 {
                let (left_len, right_len) = (next(60), next(60));
                let mut text = |len: u64| {
                    let mut pool: Vec<u64> = (0..80).collect();
                    (0..len)
                        .map(|at| {
                            let pick = if distinct { at + next(80 - at) } else { next(5) };
                            if distinct {
                                pool.swap(at as usize, pick as usize);
                            }
                            format!("  line {}\n", if distinct { pool[at as usize] } else { pick })
                        })
                        .collect::<String>()
                };
                let left = text(left_len);
                let right = text(right_len);
                let expected = similar::TextDiff::from_lines(&with_final_newline(&left), &with_final_newline(&right))
                    .iter_all_changes()
                    .filter(|change| change.tag() != similar::ChangeTag::Equal)
                    .count();
                match unified_patch(&left, &right) {
                    None => assert_eq!(expected, 0),
                    Some(patch) => {
                        let (added, removed) = changed_lines(&patch);
                        let changed = added + removed;
                        assert!(changed >= expected, "{left:?} {right:?} {patch}");
                        if distinct {
                            assert_eq!(changed, expected, "{left:?} {right:?} {patch}");
                        }
                        DiffFile::parse(&patch).expect("a patch the view can parse");
                        check_hunks(&patch, &with_final_newline(&left), &with_final_newline(&right));
                    }
                }
            }
        }
    }

    /// A pretty-printed JSON array of about `lines` lines, `edited_every`th of them changed on the other side.
    fn big_texts(lines: usize, edited_every: usize) -> (String, String, usize) {
        let line = |n: usize| format!("    \"field_{n}\": {{ \"id\": {n}, \"name\": \"value number {}\" }},\n", n.wrapping_mul(2_654_435_761) % 1_000_003);
        let (mut left, mut right, mut edited) = (String::new(), String::new(), 0);
        for n in 0..lines {
            left.push_str(&line(n));
            if n % edited_every == edited_every - 1 {
                right.push_str(&format!("    \"field_{n}\": {{ \"id\": -{n}, \"name\": \"edited\" }},\n"));
                edited += 1;
            } else {
                right.push_str(&line(n));
            }
        }
        (left, right, edited)
    }

    #[test]
    fn a_few_megabytes_with_a_fifth_of_the_lines_edited_diff_exactly_and_fast() {
        let (left, right, edited) = big_texts(50_000, 5);
        assert!(left.len() > 3_000_000, "{}", left.len());
        let started = std::time::Instant::now();
        let patch = unified_patch(&left, &right).expect("they differ");
        let took = started.elapsed();
        // Every edited line is one removed and one added, and nothing else: the diff is the exact one, not a degraded one.
        assert_eq!(changed_lines(&patch), (edited, edited));
        assert!(took < std::time::Duration::from_secs(10), "took {took:?}");
        check_hunks(&patch, &left, &right);
    }

    /// `CARGO_PROFILE_DEV_OPT_LEVEL=3 cargo test -p tablex-gpui -- compare_line_diff_bench --ignored --nocapture`: the old line diff
    /// (`similar`, Myers with a 500 ms deadline) against the current one on 1, 4 and 8 MB with a fifth of the lines edited. The
    /// numbers mean something only when optimised (the app's tests do not build with `--release`).
    #[test]
    #[ignore = "benchmark: run on demand, optimised"]
    fn compare_line_diff_bench() {
        for megabytes in [1usize, 4, 8] {
            let (left, right, _) = big_texts(megabytes * 15_000, 5);
            let (left, right) = (with_final_newline(&left), with_final_newline(&right));
            let started = std::time::Instant::now();
            let old = similar::TextDiff::configure().timeout(std::time::Duration::from_millis(500)).diff_lines(&left, &right).unified_diff().to_string();
            let old_took = started.elapsed();
            let started = std::time::Instant::now();
            let new = unified_patch(&left, &right).expect("they differ");
            let new_took = started.elapsed();
            eprintln!("{megabytes} MB: similar {old_took:?} ({:?} changed lines), imara-diff {new_took:?} ({:?})", changed_lines(&old), changed_lines(&new));
        }
    }
}
