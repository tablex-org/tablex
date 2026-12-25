//! The central Replication groups page: every saved group with its last monitor run,
//! listed on the left under the detection card that proposes a new group
//! ([`super::panels`]); the polygon status map of the selected group fills the right
//! side ([`super::map`]). Read-only: the page lists, draws, detects and checks saved
//! groups; the setup plan and its apply are later branches. Opens as a singleton tab
//! like the Tasks tab. A connection's own "Replication" menu item opens this page with
//! the detection seeded from that connection ([`super::mod`]'s `open_replication`).

use std::cell::Cell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{AnyElement, Context, Entity, Task, WeakEntity, Window};
use gpui_component::button::Button;
use gpui_component::input::InputState;

use super::checks::read_error_text;
use super::discover::{self, Detection, NodeSnapshot};
use super::map::{self, RunStatus};
use super::model::{body_json, ConflictPolicy, GroupBody, NodeId, NodeRef, Pair, PendingAction, Target, Topology};
use super::super::dashboard::{cancel_off_thread, release, with_session, Cancel, SessionSource, Slot};
use super::super::*;
use crate::connections::ConnectionKind;
use crate::ui;
use engine_storage::replication::GroupRecord;

/// The app's state for the central page: the one view the singleton tab draws.
#[derive(Default)]
pub(in crate::app) struct ReplicationGroupsUi {
    pub(in crate::app) view: Option<Entity<GroupsView>>,
}

impl AppRoot {
    /// Opens the central Replication groups tab, or shows the one that is open.
    pub(in crate::app) fn open_replication_groups(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.workspace.open_replication_groups_tab(&t!("replication.groups_title"));
        // The targets are built here, before the view exists or reloads: the view must
        // not read the root while the app is being updated. The map names its boxes
        // from them, so they are fresh on every open, not only on the setup click.
        let targets = self.replication_targets("");
        if self.replication_groups.view.is_none() {
            let (root, db) = (cx.entity().downgrade(), engine_storage::app_db::default_path());
            self.replication_groups.view = Some(cx.new(|cx| GroupsView::new(root, db, targets, window, cx)));
        } else if let Some(view) = &self.replication_groups.view {
            view.update(cx, |view, cx| {
                view.targets = targets;
                view.reload(cx);
            });
        }
        self.notify_chrome(cx);
    }

    /// The tab closed: its view goes with it.
    pub(in crate::app) fn replication_groups_tab_closing(&mut self, tab_id: u64) {
        if self.workspace.tab(tab_id).is_some_and(|tab| tab.kind == TabKind::ReplicationGroups) {
            self.replication_groups.view = None;
        }
    }
}


/// One row of the list: a saved group and its last monitor run, when it has one.
/// `pub(in crate::app)` so the status map ([`super::map`]) reads the selected row.
#[derive(Clone)]
pub(in crate::app) struct GroupRow {
    pub(in crate::app) id: String,
    pub(in crate::app) name: String,
    pub(in crate::app) nodes: usize,
    pub(in crate::app) topology: Topology,
    /// The group's body: the nodes and pairs the map draws.
    pub(in crate::app) body: GroupBody,
    pub(in crate::app) outcome: Option<String>,
    pub(in crate::app) started_by: Option<String>,
}

pub(in crate::app) struct GroupsView {
    /// Kept for the map slice: clicking a server box opens its connection through it.
    pub(in crate::app) root: WeakEntity<AppRoot>,
    /// The store groups are read and saved to; tests point it at a temp file (the real
    /// store is the user's database).
    pub(in crate::app) db: PathBuf,
    pub(in crate::app) rows: Vec<GroupRow>,
    pub(in crate::app) selected: Option<String>,
    message: Option<String>,
    /// The group the delete confirm row names, when it shows.
    confirm_delete: Option<String>,
    /// The saved PostgreSQL connections the page was opened with.
    pub(in crate::app) targets: Vec<Target>,
    /// The action running now (`"check"`): one at a time, a slow server is asked once.
    pub(in crate::app) busy: Option<&'static str>,
    pub(in crate::app) notice: Option<String>,
    pub(in crate::app) cancel: Cancel,
    pub(in crate::app) task: Option<Task<()>>,
    /// The last recorded run of each group, parsed for the map's colors.
    pub(in crate::app) runs: HashMap<String, RunStatus>,
    /// The table area under the diagram: the problems log or the objects listing.
    pub(in crate::app) box_tab: map::BoxTab,
    /// The map area's last measured size: the boxes are positioned from it (a canvas
    /// reports the size and asks for a re-render when it changes).
    pub(in crate::app) map_size: Rc<Cell<(f32, f32)>>,
    /// The right box's last measured size, written by the map card: the table column's
    /// width and the two-column guard are chosen from it.
    pub(in crate::app) panel_size: Rc<Cell<(f32, f32)>>,
    /// The app window's orientation at the last render: a landscape window splits the
    /// map card side by side, a portrait one stacks it.
    pub(in crate::app) window_landscape: bool,
    /// An action asked for while its connections were closed: the action and the
    /// connections still missing. Run by `connection_came_up` once none are missing.
    pub(in crate::app) pending: Option<(PendingAction, std::collections::BTreeSet<String>)>,
    /// The last detection run; `Err` carries the server's words when a read failed.
    pub(in crate::app) detection: Option<Result<Detection, String>>,
    /// The snapshots the last detection derived its edges from; the nodes a saved group gets.
    snapshots: Vec<NodeSnapshot>,
    /// What the reads could not tell (a denied `subconninfo`, ...): notes, never failures.
    pub(in crate::app) notes: Vec<String>,
    pub(in crate::app) group_name: Entity<InputState>,
    /// The id of the group the last save wrote, when it did.
    pub(in crate::app) saved_group_id: Option<String>,
}

impl GroupsView {
    pub(in crate::app) fn new(root: WeakEntity<AppRoot>, db: PathBuf, targets: Vec<Target>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut view = Self {
            root,
            db,
            rows: Vec::new(),
            selected: None,
            message: None,
            confirm_delete: None,
            targets,
            busy: None,
            notice: None,
            cancel: Cancel::default(),
            task: None,
            runs: HashMap::new(),
            box_tab: map::BoxTab::Log,
            map_size: Rc::new(Cell::new((0.0, 0.0))),
            panel_size: Rc::new(Cell::new((0.0, 0.0))),
            window_landscape: true,
            pending: None,
            detection: None,
            snapshots: Vec::new(),
            notes: Vec::new(),
            group_name: cx.new(|cx| InputState::new(window, cx).placeholder(tstatic!("replication.group_name_placeholder"))),
            saved_group_id: None,
        };
        view.reload(cx);
        view
    }

    /// Reads the saved groups and their last runs from the app's database.
    pub(in crate::app) fn reload(&mut self, cx: &mut Context<Self>) {
        match engine_storage::replication::list(&self.db) {
            Ok(records) => {
                let last = engine_storage::replication::last_runs(&self.db).unwrap_or_default();
                self.runs = last.iter().map(|(id, run)| (id.clone(), map::parse_run(run))).collect();
                self.rows = records
                    .into_iter()
                    .filter_map(|record| {
                        let id = record.id.clone();
                        // A record this build cannot read (unknown family or body
                        // version) stays hidden, as it did before.
                        let group = engine_replication::model::Group::from_record(record)?;
                        let run = last.get(&id);
                        let body = group.body;
                        Some(GroupRow {
                            id,
                            name: group.record.name.clone(),
                            nodes: body.nodes.len(),
                            topology: body.topology,
                            body,
                            outcome: run.map(|run| run.outcome.clone()),
                            started_by: run.map(|run| run.started_by.clone()),
                        })
                    })
                    .collect();
                if !self.rows.iter().any(|row| Some(&row.id) == self.selected.as_ref()) {
                    self.selected = self.rows.first().map(|row| row.id.clone());
                }
                self.message = None;
            }
            Err(error) => self.message = Some(format!("{}: {error}", t!("replication.groups_load_failed"))),
        }
        cx.notify();
    }

    /// Where a run's session comes from, rebuilt on each run. A run starts from a click,
    /// never from inside the app's update, so reading the root is safe.
    pub(in crate::app) fn source_for(&self, connection: &str, cx: &gpui::App) -> Result<SessionSource, String> {
        self.root.read_with(cx, |root, _| root.dashboard_source(connection)).unwrap_or_else(|_| Err(t!("replication.window_closing").into_owned()))
    }


    /// Reports an action failure to the application's Error Log as well as the page's
    /// notice: the pane keeps the full text, copyable. The central page is not one
    /// connection, so the entry names none.
    pub(in crate::app) fn report_failure(&self, message: impl AsRef<str>, cx: &mut Context<Self>) {
        let message = message.as_ref().to_string();
        let _ = self.root.update(cx, |root, _| root.report_error(crate::error_log::Area::Replication, None, &message));
    }


    /// Runs `action` now when every connection it names is open; otherwise opens the
    /// closed ones, defers the action, and returns false so the caller returns.
    /// `pub(super)` so the map slice's Check now waits the same way.
    pub(super) fn ensure_open(&mut self, connections: Vec<String>, action: PendingAction, cx: &mut Context<Self>) -> bool {
        let closed = super::open::open_closed(&self.root, &connections, cx);
        if closed.is_empty() {
            return true;
        }
        self.pending = Some((action, closed.into_iter().collect()));
        self.notice = Some(t!("replication.opening_connections").into_owned());
        cx.notify();
        false
    }

    /// Selecting a group opens its nodes' closed connections (session only, no tab), so
    /// the next Check now reads them without a trip to the sidebar. No action is
    /// deferred: the selection itself reads nothing.
    fn open_group_nodes(&mut self, cx: &mut Context<Self>) {
        let Some(row) = self.selected_row() else {
            return;
        };
        let connections: Vec<String> = row.body.nodes.iter().map(|node| node.id().connection_id).collect();
        super::open::open_closed(&self.root, &connections, cx);
    }

    /// The confirm row for the group delete: nothing is deleted without the confirm click.
    fn confirm_delete_row(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let id = self.confirm_delete.as_ref()?;
        let name = self.rows.iter().find(|row| &row.id == id).map(|row| row.name.clone()).unwrap_or_default();
        Some(
            div()
                .debug_selector(|| "replication-group-delete-confirm".into())
                .flex()
                .items_center()
                .gap(px(8.0))
                .rounded(px(6.0))
                .border_1()
                .border_color(theme::border())
                .p(px(8.0))
                .child(div().flex_1().min_w_0().text_size(px(11.5)).child(t!("replication.group_delete_confirm", name = name)))
                .child(
                    ui::action_button("replication-group-delete-yes", 0u64, t!("replication.group_delete"))
                        .debug_selector(|| "replication-group-delete-yes".into())
                        .on_click(cx.listener(|this, _, _, cx| this.delete_group(cx))),
                )
                .child(
                    ui::action_button("replication-group-delete-no", 0u64, t!("replication.cancel"))
                        .debug_selector(|| "replication-group-delete-no".into())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.confirm_delete = None;
                            cx.notify();
                        })),
                )
                .into_any_element(),
        )
    }

    /// Deletes the group the confirm row names, with its run history, and reloads the list.
    fn delete_group(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.confirm_delete.take() else {
            return;
        };
        match engine_storage::replication::delete(&self.db, &id) {
            Ok(()) => {
                if self.selected.as_deref() == Some(id.as_str()) {
                    self.selected = None;
                }
                self.notice = Some(t!("replication.group_deleted").into_owned());
                self.reload(cx);
            }
            Err(error) => {
                let message = format!("{}: {error}", t!("replication.save_failed"));
                self.notice = Some(message.clone());
                self.report_failure(message, cx);
            }
        }
        cx.notify();
    }

    /// A connection came up: drop it from the waiting set and run the deferred action
    /// once none are missing. Called by the root's fan-out, after its own update.
    pub(in crate::app) fn connection_came_up(&mut self, connection: &str, cx: &mut Context<Self>) {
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
            PendingAction::CheckNow => self.check_now(cx),
            PendingAction::Detect => self.run_detect(cx),
        }
    }

    /// A connect attempt failed terminally: stop waiting and say why.
    pub(in crate::app) fn connection_failed(&mut self, connection: &str, message: &str, cx: &mut Context<Self>) {
        let Some((_, waiting)) = &self.pending else {
            return;
        };
        if !waiting.contains(connection) {
            return;
        }
        self.pending = None;
        let message = message.to_owned();
        self.notice = Some(message.clone());
        self.report_failure(message, cx);
        cx.notify();
    }

    /// The selected list row: the group the map and the checks work on.
    pub(in crate::app) fn selected_row(&self) -> Option<&GroupRow> {
        self.rows.iter().find(|row| Some(&row.id) == self.selected.as_ref())
    }

    pub(in crate::app) fn toggle_target(&mut self, index: usize, checked: bool, cx: &mut Context<Self>) {
        if let Some(target) = self.targets.get_mut(index) {
            target.checked = checked;
        }
        cx.notify();
    }

    /// Seeds the detection from a connection the person picked in the sidebar: its
    /// targets are rebuilt with it checked, the connections that share a saved group
    /// with it are checked too, and the scan runs when that makes two. A first contact
    /// (no saved group yet) leaves the peers for the person to tick. Runs deferred from
    /// the opener: this reads the root back and the page's own store.
    pub(in crate::app) fn seed_detect(&mut self, connection: &str, cx: &mut Context<Self>) {
        let mut targets = self.root.read_with(cx, |root, _| root.replication_targets(connection)).unwrap_or_default();
        // The peers of every saved group the connection belongs to.
        let mut peers: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        if let Ok(records) = engine_storage::replication::list(&self.db) {
            for record in records {
                let Some(group) = engine_replication::model::Group::from_record(record) else {
                    continue;
                };
                let nodes = &group.body.nodes;
                if nodes.iter().any(|node| node.connection_id == connection) {
                    peers.extend(nodes.iter().map(|node| node.connection_id.clone()));
                }
            }
        }
        for target in &mut targets {
            if peers.contains(&target.connection_id) {
                target.checked = true;
            }
        }
        self.targets = targets;
        // A new seed retires the previous proposal.
        self.detection = None;
        self.snapshots = Vec::new();
        self.notes = Vec::new();
        self.saved_group_id = None;
        if self.targets.iter().filter(|target| target.checked).count() >= 2 {
            self.run_detect(cx);
        } else {
            cx.notify();
        }
    }

    /// The discovery scan on every checked connection, then the pure matching over the
    /// snapshots. Each connection gets its own second session, let go when its reads
    /// end; the scan itself comes from the driver's `replication.discovery` export
    /// when the session's driver serves it, else from the constant SELECTs.
    pub(in crate::app) fn run_detect(&mut self, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        let checked: Vec<Target> = self.targets.iter().filter(|target| target.checked).cloned().collect();
        if checked.len() < 2 {
            self.notice = Some(t!("replication.detect_needs_two").into_owned());
            cx.notify();
            return;
        }
        if !self.ensure_open(checked.iter().map(|target| target.connection_id.clone()).collect(), PendingAction::Detect, cx) {
            return;
        }
        self.busy = Some("detect");
        self.notice = None;
        cx.notify();
        // The sources are built on the UI thread: `AppRoot` is not `Send`.
        let mut sources = Vec::with_capacity(checked.len());
        for target in checked {
            let source = self.source_for(&target.connection_id, cx);
            sources.push((target, source));
        }
        let cancel = Arc::clone(&self.cancel);
        self.task = Some(cx.spawn(async move |this, cx| {
            let work = cx.background_executor().spawn(async move {
                smol::unblock(move || {
                    let mut snapshots = Vec::new();
                    let mut notes = Vec::new();
                    for (target, source) in sources {
                        let mut slot = Slot::default();
                        let node = NodeId { connection_id: target.connection_id.clone(), database: target.database.clone() };
                        let snapshot = with_session(&slot, source, &cancel, |live| {
                            let (session, _) = live.session();
                            discover::snapshot_of(session, node, target.host.clone(), target.port, &mut notes)
                        });
                        match snapshot {
                            Ok(snapshot) => snapshots.push(snapshot),
                            Err(error) => notes.push(format!("{}: {}", target.name, read_error_text(error))),
                        }
                        release(&mut slot);
                    }
                    (snapshots, notes)
                })
                .await
            });
            let (snapshots, notes) = work.await;
            let detection = discover::detect(&snapshots);
            let _ = this.update(cx, |this, cx| {
                this.busy = None;
                this.detection = Some(Ok(detection));
                this.snapshots = snapshots;
                for note in &notes {
                    this.report_note(note.clone(), cx);
                }
                this.notes = notes;
                cx.notify();
            });
        }));
    }

    /// The degraded-read notes a detection collects (a denied `subconninfo`, ...):
    /// warnings, not failures, but worth keeping copyable in the Error Log.
    fn report_note(&self, message: impl AsRef<str>, cx: &mut Context<Self>) {
        let message = message.as_ref().to_string();
        let _ = self.root.update(cx, |root, _| root.report_warning(crate::error_log::Area::Replication, None, &message));
    }

    /// The group body the current detection proposes; the same construction `save_group`
    /// stores: the detected nodes and links, with the topology the detection found.
    pub(in crate::app) fn group_body(&self, _cx: &gpui::App) -> Option<GroupBody> {
        let Some(Ok(detection)) = self.detection.clone() else {
            return None;
        };
        let nodes: Vec<NodeRef> = detection
            .nodes
            .iter()
            .map(|node| NodeRef {
                connection_id: node.node.connection_id.clone(),
                database: node.node.database.clone(),
                admin_connection_id: None,
                advertised: None,
                initialize: false,
            })
            .collect();
        let topology = detection.topology.unwrap_or(Topology::Custom);
        let pairs: Vec<Pair> = if topology == Topology::Custom {
            detection.edges.iter().map(|edge| Pair { publisher: edge.publisher.clone(), subscriber: edge.subscriber.clone() }).collect()
        } else {
            Vec::new()
        };
        Some(GroupBody { nodes, topology, pairs, conflict_policy: ConflictPolicy::Unspecified })
    }

    /// Saves the detected links as a group, once the person names it and confirms: the
    /// detection proposed, this disposes. A custom topology keeps the detected pairs.
    pub(in crate::app) fn save_group(&mut self, cx: &mut Context<Self>) {
        let Some(body) = self.group_body(cx) else {
            self.notice = Some(t!("replication.save_needs_detection").into_owned());
            cx.notify();
            return;
        };
        let name = self.group_name.read(cx).value().trim().to_owned();
        if name.is_empty() {
            self.notice = Some(t!("replication.save_needs_name").into_owned());
            cx.notify();
            return;
        }
        let problems = body.problems();
        if !problems.is_empty() {
            let message = problems.join("; ");
            self.notice = Some(message.clone());
            self.report_failure(message, cx);
            cx.notify();
            return;
        }
        let now = now();
        let record = GroupRecord {
            id: uuid::Uuid::new_v4().to_string(),
            name,
            family: ConnectionKind::Postgres.driver_id().to_owned(),
            body_json: body_json(None, &body),
            created_at: now,
            updated_at: now,
        };
        match engine_storage::replication::save(&self.db, &record) {
            Ok(()) => {
                self.saved_group_id = Some(record.id.clone());
                self.notice = Some(t!("replication.group_saved").into_owned());
                self.reload(cx);
            }
            Err(error) => {
                let message = format!("{}: {error}", t!("replication.save_failed"));
                self.notice = Some(message.clone());
                self.report_failure(message, cx);
            }
        }
        cx.notify();
    }

    /// Saves a `replication_health` task for the saved group: the Tasks tab runs it on
    /// its schedule (every 5 minutes) and the run lands in the group's history. The
    /// group must be saved first — the task names it by id. Read-only, like the page.
    pub(in crate::app) fn monitor_group(&mut self, cx: &mut Context<Self>) {
        let Some(group_id) = self.saved_group_id.clone() else {
            self.notice = Some(t!("replication.monitor_needs_save").into_owned());
            cx.notify();
            return;
        };
        let name = self.group_name.read(cx).value().trim().to_owned();
        let db = self.root.read_with(cx, |root, _| root.tasks_db()).unwrap_or_else(|_| engine_storage::app_db::default_path());
        // The task names the group by id; its connection is the group's first node.
        let connection_id = self.group_body(cx).and_then(|body| body.nodes.first().map(|node| node.connection_id.clone())).unwrap_or_default();
        let now = now();
        let record = engine_storage::tasks::TaskRecord {
            id: uuid::Uuid::new_v4().to_string(),
            name: if name.is_empty() { t!("replication.monitor_default_name").into_owned() } else { name },
            kind: crate::app::tasks::spec::TaskKind::ReplicationHealth.id().to_string(),
            connection_id,
            settings_json: crate::app::tasks::spec::settings_json(None, &crate::app::tasks::spec::ReplicationHealthBody { group_id }, false),
            schedule_json: crate::app::tasks::schedule::Schedule::Every { minutes: 5 }.to_json(None),
            enabled: true,
            run_missed: false,
            notify_success: false,
            created_at: now,
            updated_at: now,
        };
        match engine_storage::tasks::save(&db, &record) {
            Ok(()) => self.notice = Some(t!("replication.monitoring").into_owned()),
            Err(error) => {
                let message = format!("{}: {error}", t!("replication.save_failed"));
                self.notice = Some(message.clone());
                self.report_failure(message, cx);
            }
        }
        cx.notify();
    }

}

impl Render for GroupsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let size = window.bounds().size;
        self.window_landscape = size.width > size.height;
        let mut rows = Vec::new();
        for (index, row) in self.rows.iter().enumerate() {
            let id = row.id.clone();
            let selected = self.selected.as_deref() == Some(row.id.as_str());
            let last = match (&row.outcome, &row.started_by) {
                (Some(outcome), Some(by)) => format!("{} · {}", outcome, by),
                _ => t!("replication.groups_never_run").into_owned(),
            };
            let detail = format!("{} · {}", row.nodes, topology_label(row.topology));
            let delete_id = id.clone();
            rows.push(
                div()
                    .px(px(12.0))
                    .py(px(8.0))
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(if selected { theme::accent() } else { theme::border() })
                    .bg(theme::surface())
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .id(("replication-groups-row", index))
                            .debug_selector(|| "replication-groups-row".into())
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(div().text_size(px(12.0)).truncate().child(row.name.clone()))
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(theme::text_muted())
                                    .child(format!("{} · {}", detail, last)),
                            )
                            .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                                this.selected = Some(id.clone());
                                this.open_group_nodes(cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new(("replication-group-delete", index))
                            .debug_selector(|| "replication-group-delete".into())
                            .icon(Icon::new(navigator_ui::SidebarGlyph::Trash).size(px(12.0)))
                            .compact()
                            .tooltip(t!("replication.group_delete"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.confirm_delete = Some(delete_id.clone());
                                cx.notify();
                            })),
                    )
                    .into_any_element(),
            );
        }
        if rows.is_empty() && self.message.is_none() {
            rows.push(div().debug_selector(|| "replication-groups-empty".into()).text_size(px(11.5)).text_color(theme::text_muted()).child(t!("replication.groups_empty")).into_any_element());
        }
        div()
            .debug_selector(|| "replication-groups-view".into())
            .flex()
            .flex_col()
            .size_full()
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .px(px(12.0))
                    .py(px(8.0))
                    .border_b_1()
                    .border_color(theme::border())
                    .child(div().flex_1().text_size(px(13.0)).child(t!("replication.groups_title")))
                    .child(
                        ui::action_button("replication-groups-refresh", 0u64, t!("replication.groups_refresh"))
                            .debug_selector(|| "replication-groups-refresh".into())
                            .on_click(cx.listener(|this, _, _, cx| this.reload(cx))),
                    ),
            )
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
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .gap(px(12.0))
                    .p(px(12.0))
                    .child(
                        div()
                            .id(("replication-groups-list", 0u64))
                            .w(px(300.0))
                            .flex_shrink_0()
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .overflow_y_scroll()
                            .children(rows)
                            .children(self.confirm_delete_row(cx))
                            .children((!self.targets.is_empty()).then(|| self.detect_card(cx))),
                    )
                    .child(self.map_card(cx)),
            )
    }
}

impl Drop for GroupsView {
    fn drop(&mut self) {
        cancel_off_thread(&self.cancel);
    }
}

pub(in crate::app) fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|elapsed| elapsed.as_secs_f64()).unwrap_or(0.0)
}

pub(in crate::app) fn topology_label(topology: Topology) -> &'static str {
    match topology {
        Topology::FullMesh => tstatic!("replication.topology_full_mesh"),
        Topology::Ring => tstatic!("replication.topology_ring"),
        Topology::Custom => tstatic!("replication.topology_custom"),
    }
}

