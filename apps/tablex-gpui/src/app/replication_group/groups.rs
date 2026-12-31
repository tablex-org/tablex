//! The central replication page: explicitly edited clusters, their topology map,
//! Manual health checks, scheduled monitoring, and explicit read-only discovery.
//! A connection's `Replication…` menu item starts discovery from that database.
//! Only discovery, Check/Refresh, and the scheduled monitor read servers.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use gpui::{AnyElement, App, Context, Entity, SharedString, Subscription, Task, WeakEntity, Window};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::searchable_list::SearchableListItem;

use super::discover::DraftError;
use super::map::{self, RunStatus};
use super::model::{GroupBody, LinkName, PendingAction, Target, Topology};
use super::scan::{LiveScan, ScanAction, DISCOVERY_DRAFT_ID};
use super::super::dashboard::{cancel_off_thread, Cancel, SessionSource};
use super::super::*;
use crate::connections::ConnectionKind;
use crate::ui;
use engine_storage::replication::GroupRecord;

/// The app's state for the central page: the one view the singleton tab draws.
#[derive(Default)]
pub(in crate::app) struct ReplicationGroupsUi {
    pub(in crate::app) view: Option<Entity<GroupsView>>,
    /// Store override shared by the central view and sidebar actions (tests).
    pub(in crate::app) db: Option<PathBuf>,
}

impl ReplicationGroupsUi {
    pub(in crate::app) fn db(&self) -> PathBuf {
        self.db.clone().unwrap_or_else(engine_storage::app_db::default_path)
    }
}

impl AppRoot {
    /// Opens the central replication tab, or shows the one that is open.
    pub(in crate::app) fn open_replication_groups(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reload_replication_clusters(cx);
        self.workspace.open_replication_groups_tab(&t!("replication.groups_title"));
        self.ensure_replication_groups_view(window, cx);
        self.notify_chrome(cx);
    }

    /// Creates or reloads the shared health coordinator without opening its tab.
    pub(in crate::app) fn ensure_replication_groups_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let targets = self.replication_targets();
        if self.replication_groups.view.is_none() {
            let root = cx.entity().downgrade();
            let db = self.replication_groups.db();
            self.replication_groups.view = Some(cx.new(|cx| GroupsView::new(root, db, targets, window, cx)));
        } else if let Some(view) = &self.replication_groups.view {
            view.update(cx, |view, cx| {
                view.targets = targets;
                view.reload(cx);
            });
        }
    }

    /// The tab closed: its view and temporary discovery go with it.
    pub(in crate::app) fn replication_groups_tab_closing(&mut self, tab_id: u64) {
        if self.workspace.tab(tab_id).is_some_and(|tab| tab.kind == TabKind::ReplicationGroups) {
            self.replication_groups.view = None;
            self.navigator.set_temporary_cluster(None);
            self.navigator_ui.generation = self.navigator.generation();
        }
    }
}

/// One saved cluster projected for the name bar and map.
#[derive(Clone)]
pub(in crate::app) struct GroupRow {
    pub(in crate::app) id: String,
    pub(in crate::app) name: String,
    pub(in crate::app) topology: Topology,
    pub(in crate::app) body: GroupBody,
    /// Explicit subscription names keyed by directed endpoints.
    pub(in crate::app) link_names: Vec<LinkName>,
}

/// Work to resume after the root has finished reloading deleted membership.
#[derive(Default)]
pub(in crate::app) struct DeletedReplicationResume {
    pub(in crate::app) health: bool,
    pub(in crate::app) discovery: Option<ScanAction>,
    pub(in crate::app) sidebar: bool,
}

pub(in crate::app) struct GroupsView {
    pub(in crate::app) root: WeakEntity<AppRoot>,
    pub(in crate::app) db: PathBuf,
    pub(in crate::app) rows: Vec<GroupRow>,
    pub(in crate::app) selected: Option<String>,
    /// The transient explicit single-database scan, kept separate from health work.
    pub(in crate::app) live: Option<LiveScan>,
    pub(super) scan_busy: bool,
    pub(super) scan_task: Option<Task<()>>,
    pub(super) scan_cancel: Cancel,
    pub(super) scan_run_cancel: Option<Arc<AtomicBool>>,
    pub(in crate::app) scan_pending: Option<(ScanAction, BTreeSet<String>)>,
    message: Option<String>,
    pub(in crate::app) targets: Vec<Target>,
    pub(in crate::app) busy: Option<&'static str>,
    pub(in crate::app) check_queued: bool,
    pub(in crate::app) expansion_check: Option<String>,
    pub(in crate::app) notice: Option<String>,
    pub(in crate::app) cancel: Cancel,
    pub(in crate::app) task: Option<Task<()>>,
    /// The flag shared with the active health run.
    pub(super) run_cancel: Option<Arc<AtomicBool>>,
    pub(in crate::app) runs: HashMap<String, RunStatus>,
    pub(in crate::app) map_size: Rc<Cell<(f32, f32)>>,
    pub(in crate::app) map_origin: Rc<Cell<(f32, f32)>>,
    pub(in crate::app) map_hover: Rc<Cell<Option<usize>>>,
    pub(in crate::app) pending: Option<(PendingAction, BTreeSet<String>)>,
    pub(in crate::app) health_failures: BTreeMap<String, String>,
    /// Members captured by the active manual health run, for deletion cancellation.
    pub(super) health_connections: BTreeSet<String>,
    pub(super) group_name: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

/// One saved connection offered by a discovery Select. Only display metadata is
/// shown; no URI, password, or other secret is included.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ConnectionChoice {
    pub(super) connection_id: String,
    pub(super) assigned: bool,
    name: String,
    detail: String,
    title: String,
    selector: &'static str,
}

impl ConnectionChoice {
    /// A discovery picker choice. It has its own interaction selector and the same
    /// display-only metadata; constructing and filtering it perform no I/O.
    pub(super) fn remote(target: &Target, assigned: bool) -> Self {
        let mut choice = Self::with_selector(target, "replication-remote-choice-");
        choice.assigned = assigned;
        if assigned {
            let label = t!("replication.discovery_assigned_choice").into_owned();
            choice.detail = format!("{} · {label}", choice.detail);
            choice.title = format!("{} · {label}", choice.title);
        }
        choice
    }

    fn with_selector(target: &Target, selector: &'static str) -> Self {
        let host = target.host.as_deref().unwrap_or("?");
        let port = target.port.map(|port| port.to_string()).unwrap_or_else(|| "?".into());
        let user = if target.user.is_empty() { "?" } else { &target.user };
        let detail = format!("{host}:{port} · {} · {user}", target.database);
        let title = format!("{} · {detail}", target.name);
        Self { connection_id: target.connection_id.clone(), assigned: false, name: target.name.clone(), detail, title, selector }
    }
}

impl SearchableListItem for ConnectionChoice {
    type Value = String;

    fn title(&self) -> SharedString {
        self.title.clone().into()
    }

    fn display_title(&self) -> Option<AnyElement> {
        Some(div().truncate().child(self.name.clone()).into_any_element())
    }

    fn render(&self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let selector = format!("{}{}", self.selector, self.connection_id);
        div()
            .debug_selector(move || selector.clone())
            .flex()
            .flex_col()
            .child(self.name.clone())
            .child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(self.detail.clone()))
    }

    fn value(&self) -> &String {
        &self.connection_id
    }
}

impl GroupsView {
    pub(in crate::app) fn new(root: WeakEntity<AppRoot>, db: PathBuf, targets: Vec<Target>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut view = Self {
            root,
            db,
            rows: Vec::new(),
            selected: None,
            live: None,
            scan_busy: false,
            scan_task: None,
            scan_cancel: Cancel::default(),
            scan_run_cancel: None,
            scan_pending: None,
            message: None,
            targets,
            busy: None,
            check_queued: false,
            expansion_check: None,
            notice: None,
            cancel: Cancel::default(),
            task: None,
            run_cancel: None,
            runs: HashMap::new(),
            map_size: Rc::new(Cell::new((0.0, 0.0))),
            map_origin: Rc::new(Cell::new((0.0, 0.0))),
            map_hover: Rc::new(Cell::new(None)),
            pending: None,
            health_failures: BTreeMap::new(),
            health_connections: BTreeSet::new(),
            group_name: cx.new(|cx| InputState::new(window, cx).placeholder(tstatic!("replication.group_name_placeholder"))),
            _subscriptions: Vec::new(),
        };
        view.wire(cx);
        view.reload(cx);
        view
    }

    fn wire(&mut self, cx: &mut Context<Self>) {
        self._subscriptions.push(cx.subscribe(&self.group_name, |this, state, event: &InputEvent, cx| {
            if !matches!(event, InputEvent::Change) {
                return;
            }
            let entered = state.read(cx).value().trim().to_owned();
            if this.discovery_selected() {
                if let Some(live) = &mut this.live {
                    live.scan.name = entered;
                }
                this.sync_discovery_sidebar(Some(DISCOVERY_DRAFT_ID.to_owned()), cx);
            } else {
                return;
            }
            cx.notify();
        }));
    }

    /// Reads the saved groups and their latest health runs from the app database.
    pub(in crate::app) fn reload(&mut self, cx: &mut Context<Self>) {
        match engine_storage::replication::list(&self.db) {
            Ok(records) => {
                let last = engine_storage::replication::last_health_runs(&self.db).unwrap_or_default();
                self.runs = last.into_iter().map(|(id, run)| (id, map::parse_run(&run))).collect();
                self.rows = records
                    .into_iter()
                    .filter_map(|record| {
                        let id = record.id.clone();
                        let link_names = super::clusters::sidebar_link_names(&record);
                        let group = engine_replication::model::Group::from_record(record)?;
                        let body = group.body;
                        Some(GroupRow {
                            id,
                            name: group.record.name.clone(),
                            topology: body.topology,
                            body,
                            link_names,
                        })
                    })
                    .collect();
                let selected_exists = self.rows.iter().any(|row| Some(&row.id) == self.selected.as_ref())
                    || (self.live.is_some() && self.selected.as_deref() == Some(DISCOVERY_DRAFT_ID));
                if !selected_exists {
                    self.selected = self.rows.first().map(|row| row.id.clone());
                }
                self.message = None;
            }
            Err(error) => self.message = Some(format!("{}: {error}", t!("replication.groups_load_failed"))),
        }
        cx.notify();
    }

    /// Reloads both this topology and the sidebar's projection of the same store.
    pub(in crate::app) fn reload_all(&mut self, cx: &mut Context<Self>) {
        let db = self.db.clone();
        self.reload(cx);
        let _ = self.root.update(cx, |root, cx| root.reload_replication_clusters_from(&db, cx));
    }

    /// Where a run's session comes from, rebuilt on each run.
    pub(in crate::app) fn source_for(&self, connection: &str, cx: &gpui::App) -> Result<SessionSource, String> {
        self.root.read_with(cx, |root, _| root.dashboard_source(connection)).unwrap_or_else(|_| Err(t!("replication.window_closing").into_owned()))
    }

    pub(in crate::app) fn report_failure(&self, message: impl AsRef<str>, cx: &mut Context<Self>) {
        let message = message.as_ref().to_string();
        let _ = self.root.update(cx, |root, _| root.report_error(crate::error_log::Area::Replication, None, &message));
    }

    /// Stops the active manual health run without changing the saved topology.
    pub(super) fn stop_health(&mut self) {
        if let Some(cancelled) = self.run_cancel.take() {
            cancelled.store(true, Ordering::SeqCst);
        }
        cancel_off_thread(&self.cancel);
        self.task = None;
        self.busy = None;
        self.health_connections.clear();
    }

    /// Runs `action` now when every connection it names is open; otherwise opens the
    /// closed ones, defers the action, and returns false so the caller returns.
    pub(super) fn ensure_open(&mut self, connections: Vec<String>, action: PendingAction, cx: &mut Context<Self>) -> bool {
        let closed = super::open::open_closed(&self.root, &connections, cx);
        if closed.is_empty() {
            return true;
        }
        self.pending = Some((action, closed.into_iter().collect()));
        self.notice = None;
        cx.notify();
        false
    }

    pub(in crate::app) fn connection_came_up(&mut self, connection: &str, cx: &mut Context<Self>) {
        if self.scan_connection_came_up(connection, cx) {
            return;
        }
        self.health_failures.remove(connection);
        let Some((_, waiting)) = &mut self.pending else {
            return;
        };
        waiting.remove(connection);
        if !waiting.is_empty() {
            return;
        }
        let Some((action, _)) = self.pending.take() else {
            return;
        };
        self.notice = None;
        match action {
            PendingAction::CheckNow => self.check_now_inner(cx),
        }
    }

    pub(in crate::app) fn connection_failed(&mut self, connection: &str, message: &str, cx: &mut Context<Self>) {
        if self.scan_connection_failed(connection, message, cx) {
            return;
        }
        let Some((action, waiting)) = &mut self.pending else {
            return;
        };
        if !waiting.contains(connection) {
            return;
        }
        waiting.remove(connection);
        self.health_failures.insert(connection.to_owned(), message.to_owned());
        if !waiting.is_empty() {
            cx.notify();
            return;
        }
        let action = action.clone();
        self.pending = None;
        self.expansion_check = None;
        self.notice = None;
        match action {
            PendingAction::CheckNow => self.check_now_inner(cx),
        }
    }

    pub(in crate::app) fn selected_row(&self) -> Option<&GroupRow> {
        self.rows.iter().find(|row| Some(&row.id) == self.selected.as_ref())
    }

    /// Saves the current resolved discovery topology as a new cluster. Discovery
    /// never edits an existing record and never writes before this explicit action.
    pub(in crate::app) fn save_discovery(&mut self, cx: &mut Context<Self>) {
        let result = self.live.as_ref().map(|live| live.scan.resolved_topology());
        let topology = match result {
            Some(Ok(topology)) => topology,
            Some(Err(DraftError::Empty)) | None => {
                self.notice = Some(t!("replication.discovery_no_resolved").into_owned());
                cx.notify();
                return;
            }
            Some(Err(DraftError::Invalid)) => {
                self.notice = Some(t!("replication.link_invalid").into_owned());
                cx.notify();
                return;
            }
        };
        let name = self.group_name.read(cx).value().trim().to_owned();
        if name.is_empty() {
            self.notice = Some(t!("replication.save_needs_name").into_owned());
            cx.notify();
            return;
        }
        let mut body = topology.body;
        body.topology = Topology::Custom;
        let encoded_body = match super::clusters::body_json_with_link_names(None, &body, topology.link_names) {
            Ok(encoded) => encoded,
            Err(error) => {
                let message = format!("{}: {error}", t!("replication.save_failed"));
                self.notice = Some(message.clone());
                self.report_failure(message, cx);
                cx.notify();
                return;
            }
        };
        let now = now();
        let id = uuid::Uuid::new_v4().to_string();
        let record = GroupRecord {
            id: id.clone(),
            name,
            family: ConnectionKind::Postgres.driver_id().to_owned(),
            body_json: encoded_body,
            created_at: now,
            updated_at: now,
        };
        match engine_storage::replication::save(&self.db, &record) {
            Ok(()) => {
                self.clear_discovery();
                self.selected = Some(id);
                self.reload_all(cx);
                self.sync_discovery_sidebar(self.selected.clone(), cx);
                self.notice = Some(t!("replication.group_saved").into_owned());
            }
            Err(error) => {
                let message = format!("{}: {error}", t!("replication.save_failed"));
                self.notice = Some(message.clone());
                self.report_failure(message, cx);
            }
        }
        cx.notify();
    }

    /// Saves a `replication_health` task for the selected saved group. The Tasks
    /// tab starts its schedule immediately and records every run in group history.
    pub(in crate::app) fn monitor_selected(&mut self, cx: &mut Context<Self>) {
        let Some((id, name, body)) = self.selected_row().map(|row| (row.id.clone(), row.name.clone(), row.body.clone())) else {
            self.notice = Some(t!("replication.monitor_needs_group").into_owned());
            cx.notify();
            return;
        };
        let connection_id = body.nodes.first().map(|node| node.connection_id.clone()).unwrap_or_default();
        let draft = crate::app::tasks::TaskDraft {
            kind: crate::app::tasks::spec::TaskKind::ReplicationHealth,
            connection_id,
            name: name.clone(),
            body: serde_json::to_value(crate::app::tasks::spec::ReplicationHealthBody { group_id: id }).unwrap_or(serde_json::Value::Null),
            writes: None,
            existing: None,
            asks_folder: false,
            asks_script: false,
        };
        let form = crate::app::tasks::save::TaskForm {
            name,
            schedule: crate::app::tasks::schedule::Schedule::Every { minutes: 5 },
            enabled: true,
            run_missed: false,
            notify_success: false,
            allow_production: false,
        };
        let saved = self.root.update(cx, |root, cx| root.save_task(draft, form, cx));
        match saved {
            Ok(Ok(_)) => self.notice = Some(t!("replication.monitoring").into_owned()),
            Ok(Err(error)) => {
                let message = format!("{}: {error}", t!("replication.save_failed"));
                self.notice = Some(message.clone());
                self.report_failure(message, cx);
            }
            Err(_) => {
                let message = format!("{}: {}", t!("replication.save_failed"), t!("replication.window_closing"));
                self.notice = Some(message.clone());
                self.report_failure(message, cx);
            }
        }
        cx.notify();
    }
}

impl Render for GroupsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let discovering = self.discovery_selected();
        let title = if discovering {
            self.live
                .as_ref()
                .map(|live| format!("{} · {}", live.scan.name, topology_label(Topology::Custom)))
                .unwrap_or_else(|| t!("replication.groups_title").into_owned())
        } else {
            match self.selected_row() {
                Some(row) => format!("{} · {}", row.name, topology_label(row.topology)),
                None => t!("replication.groups_title").into_owned(),
            }
        };
        let title_content = if discovering {
            div()
                .debug_selector(|| "replication-group-name".into())
                .flex_1()
                .min_w_0()
                .child(Input::new(&self.group_name).small())
                .into_any_element()
        } else {
            div().flex_1().min_w_0().truncate().text_size(px(13.0)).child(title).into_any_element()
        };
        let content = self.topology_content(window, cx);
        let health_pending = !discovering && (self.busy.is_some() || self.pending.is_some());
        let has_saved = !discovering && self.selected_row().is_some();
        div()
            .debug_selector(|| "replication-groups-view".into())
            .flex()
            .flex_col()
            .size_full()
            .child(
                div()
                    .debug_selector(|| "replication-groups-title-bar".into())
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .px(px(12.0))
                    .py(px(8.0))
                    .border_b_1()
                    .border_color(theme::border())
                    .child(title_content)
                    .children(discovering.then(|| {
                        ui::action_button("replication-save", 0, t!("replication.save_group"))
                            .debug_selector(|| "replication-save".into())
                            .disabled(self.scan_busy || self.scan_pending.is_some())
                            .on_click(cx.listener(|this, _, _, cx| this.save_discovery(cx)))
                            .into_any_element()
                    }))
                    .children(discovering.then(|| {
                        ui::action_button("replication-discovery-dismiss", 0, t!("replication.dismiss_discovery"))
                            .debug_selector(|| "replication-discovery-dismiss".into())
                            .on_click(cx.listener(|this, _, _, cx| this.dismiss_discovery(cx)))
                            .into_any_element()
                    }))
                    .children(has_saved.then(|| {
                        ui::action_button("replication-check", 0, t!("replication.map_check"))
                            .debug_selector(|| "replication-check".into())
                            .disabled(self.busy.is_some() || self.pending.is_some())
                            .on_click(cx.listener(|this, _, _, cx| this.check_now(cx)))
                            .into_any_element()
                    }))
                    .children(has_saved.then(|| {
                        ui::action_button("replication-monitor", 0, t!("replication.monitor"))
                            .debug_selector(|| "replication-monitor".into())
                            .on_click(cx.listener(|this, _, _, cx| this.monitor_selected(cx)))
                            .into_any_element()
                    }))
                    .child(
                        ui::action_button("replication-groups-refresh", 0, t!("replication.groups_refresh"))
                            .debug_selector(|| "replication-groups-refresh".into())
                            .on_click(cx.listener(|this, _, _, cx| this.reload_all(cx))),
                    ),
            )
            .children(health_pending.then(|| {
                div()
                    .debug_selector(|| "replication-health-pending".into())
                    .flex_shrink_0()
                    .px(px(12.0))
                    .py(px(6.0))
                    .border_b_1()
                    .border_color(theme::border())
                    .text_size(px(11.5))
                    .text_color(theme::text_muted())
                    .child(t!("replication.checking").into_owned())
            }))
            .children(self.message.clone().map(|message| {
                div()
                    .debug_selector(|| "replication-groups-message".into())
                    .flex_shrink_0()
                    .px(px(12.0))
                    .py(px(6.0))
                    .border_b_1()
                    .border_color(theme::border())
                    .text_size(px(11.5))
                    .text_color(theme::danger())
                    .child(message)
            }))
            .children(self.notice.clone().map(|notice| {
                div()
                    .debug_selector(|| "replication-groups-notice".into())
                    .flex_shrink_0()
                    .px(px(12.0))
                    .py(px(6.0))
                    .border_b_1()
                    .border_color(theme::border())
                    .text_size(px(11.5))
                    .text_color(theme::danger())
                    .child(notice)
            }))
            .child(
                div()
                    .debug_selector(|| "replication-topology-content".into())
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .p(px(12.0))
                    .child(content),
            )
    }
}

impl Drop for GroupsView {
    fn drop(&mut self) {
        self.stop_scan();
        self.stop_health();
    }
}

pub(in crate::app) fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64())
        .unwrap_or(0.0)
}

pub(in crate::app) fn topology_label(topology: Topology) -> &'static str {
    match topology {
        Topology::FullMesh => tstatic!("replication.topology_full_mesh"),
        Topology::Ring => tstatic!("replication.topology_ring"),
        Topology::Custom => tstatic!("replication.topology_custom"),
    }
}

