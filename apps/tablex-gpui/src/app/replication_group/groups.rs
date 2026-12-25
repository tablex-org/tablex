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
use gpui_component::button::{Button, DropdownButton};
use gpui_component::input::InputState;
use gpui_component::menu::PopupMenuItem;

use super::checks::read_error_text;
use super::discover::{self, Candidate, Detection, NodeSnapshot};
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
        let targets = self.replication_targets();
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
    /// The live discovery view: a found mesh around one seeded connection, re-derived
    /// on each seed and never persisted until saved as a named group.
    pub(in crate::app) live: Option<LiveMesh>,
    pub(in crate::app) group_name: Entity<InputState>,
}

/// The live discovery view of one seeded connection: the snapshots read so far (the
/// seed first, then the candidates its snapshot pointed at), the detection over them
/// when the scan completed, and the notes of the reads that failed.
pub(in crate::app) struct LiveMesh {
    /// The seeded connection and its saved-connection name.
    pub(in crate::app) seed: String,
    pub(in crate::app) seed_name: String,
    pub(in crate::app) snapshots: Vec<NodeSnapshot>,
    /// The candidate connections the seed's snapshot pointed at (after the seed read).
    pub(in crate::app) candidates: Vec<String>,
    pub(in crate::app) detection: Option<Detection>,
    pub(in crate::app) notes: Vec<String>,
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
            live: None,
            group_name: cx.new(|cx| InputState::new(window, cx).placeholder(tstatic!("replication.group_name_placeholder"))),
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
            PendingAction::Discover => self.discover_step(cx),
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

    /// The header's Discover button: the button half re-seeds the live view (or the
    /// first saved PostgreSQL connection on a fresh page), the caret menu lists every
    /// saved PostgreSQL connection, each seeding the live view the way the
    /// connection's own menu item does.
    fn discover_button(&self, cx: &mut Context<Self>) -> AnyElement {
        let root = self.root.clone();
        let targets = self.targets.clone();
        let live_seed = self.live.as_ref().map(|live| live.seed.clone());
        let button_root = self.root.clone();
        let button_seed = live_seed.or_else(|| targets.first().map(|t| t.connection_id.clone()));
        DropdownButton::new(("replication-discover", 0u64))
            .small()
            .button(
                Button::new(("replication-discover-action", 0u64))
                    .small()
                    .debug_selector(|| "replication-discover".into())
                    .label(t!("replication.discover"))
                    .compact()
                    .ghost()
                    .disabled(button_seed.is_none())
                    .on_click(cx.listener(move |_, _, window, cx| {
                        if let Some(seed) = &button_seed {
                            let seed = seed.clone();
                            let _ = button_root.update(cx, |root, cx| root.open_replication(&seed, window, cx));
                        }
                    })),
            )
            .ghost()
            .dropdown_menu(move |menu, _, _| {
                let mut menu = menu;
                if targets.is_empty() {
                    return menu.item(PopupMenuItem::new(t!("replication.groups_empty")).disabled(true));
                }
                for target in &targets {
                    let root = root.clone();
                    let id = target.connection_id.clone();
                    menu = menu.item(PopupMenuItem::new(target.name.clone()).on_click(move |_, window, app| {
                        let _ = root.update(app, |this, cx| this.open_replication(&id, window, cx));
                    }));
                }
                menu
            })
            .into_any_element()
    }

    /// Seeds the live discovery from a connection: the mesh around it is re-derived
    /// now — the seed's snapshot first, then the candidates its upstreams and senders
    /// point at, matched against the saved connections without reading them all.
    /// Runs deferred from the opener: this reads the root back for the targets.
    pub(in crate::app) fn seed_detect(&mut self, connection: &str, cx: &mut Context<Self>) {
        self.targets = self.root.read_with(cx, |root, _| root.replication_targets()).unwrap_or_default();
        let seed_name = self
            .targets
            .iter()
            .find(|t| t.connection_id == connection)
            .map(|t| t.name.clone())
            .unwrap_or_else(|| connection.to_owned());
        self.live = Some(LiveMesh {
            seed: connection.to_owned(),
            seed_name,
            snapshots: Vec::new(),
            candidates: Vec::new(),
            detection: None,
            notes: Vec::new(),
        });
        self.notice = None;
        self.discover_step(cx);
    }

    /// One step of the live discovery: read the seed, then the candidates its
    /// snapshot pointed at, then match over every snapshot read. Re-entered when a
    /// waited connection answers (`PendingAction::Discover`) and when a read ends.
    pub(in crate::app) fn discover_step(&mut self, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        let Some(live) = &self.live else {
            return;
        };
        if live.detection.is_some() {
            return;
        }
        if live.snapshots.is_empty() {
            // Phase 1: the seed's own snapshot, then the candidate search over it.
            let seed = live.seed.clone();
            if !self.ensure_open(vec![seed.clone()], PendingAction::Discover, cx) {
                return;
            }
            let Some(target) = self.targets.iter().find(|t| t.connection_id == seed).cloned() else {
                self.live = None;
                return;
            };
            let source = self.source_for(&seed, cx);
            let saved: Vec<Candidate> = self
                .targets
                .iter()
                .map(|t| Candidate {
                    node: NodeId { connection_id: t.connection_id.clone(), database: t.database.clone() },
                    host: t.host.clone(),
                    port: t.port,
                    user: if t.user.is_empty() { None } else { Some(t.user.clone()) },
                })
                .collect();
            self.busy = Some("discover");
            self.notice = None;
            cx.notify();
            let cancel = Arc::clone(&self.cancel);
            self.task = Some(cx.spawn(async move |this, cx| {
                let work = cx.background_executor().spawn(async move {
                    smol::unblock(move || {
                        let mut slot = Slot::default();
                        let node = NodeId { connection_id: target.connection_id.clone(), database: target.database.clone() };
                        let mut notes = Vec::new();
                        let snapshot = with_session(&slot, source, &cancel, |live| {
                            let (session, _) = live.session();
                            discover::snapshot_of(session, node, target.host.clone(), target.port, &mut notes)
                        });
                        release(&mut slot);
                        let found = snapshot.as_ref().ok().map(|snap| discover::candidates(snap, &saved)).unwrap_or_default();
                        (snapshot, found, notes)
                    })
                    .await
                });
                let (snapshot, found, notes) = work.await;
                let _ = this.update(cx, |this, cx| {
                    this.busy = None;
                    match snapshot {
                        Ok(snap) => {
                            for note in &notes {
                                this.report_note(note.clone(), cx);
                            }
                            if let Some(live) = &mut this.live {
                                live.snapshots.push(snap);
                                live.candidates = found.into_iter().map(|node| node.connection_id).collect();
                                live.notes.extend(notes);
                            }
                        }
                        Err(error) => {
                            let message = read_error_text(error);
                            this.live = None;
                            this.notice = Some(message.clone());
                            this.report_failure(message, cx);
                        }
                    }
                    this.discover_step(cx);
                });
            }));
            return;
        }
        // Phase 2: the candidates the seed pointed at, then the matching.
        let (candidates, seed_snapshots) = {
            let live = self.live.as_ref().expect("the live view");
            (live.candidates.clone(), live.snapshots.clone())
        };
        if candidates.is_empty() {
            // No peer answered the candidate search: the mesh is the seed alone, with
            // the unknown servers its subscriptions and senders recovered.
            let detection = discover::detect(&seed_snapshots);
            if let Some(live) = &mut self.live {
                live.detection = Some(detection);
            }
            cx.notify();
            return;
        }
        if !self.ensure_open(candidates.clone(), PendingAction::Discover, cx) {
            return;
        }
        let mut reads = Vec::new();
        for id in &candidates {
            let Some(target) = self.targets.iter().find(|t| &t.connection_id == id).cloned() else {
                continue;
            };
            let source = self.source_for(id, cx);
            reads.push((target, source));
        }
        self.busy = Some("discover");
        self.notice = None;
        cx.notify();
        let cancel = Arc::clone(&self.cancel);
        self.task = Some(cx.spawn(async move |this, cx| {
            let work = cx.background_executor().spawn(async move {
                smol::unblock(move || {
                    let mut snapshots = seed_snapshots;
                    let mut notes = Vec::new();
                    for (target, source) in reads {
                        let mut slot = Slot::default();
                        let node = NodeId { connection_id: target.connection_id.clone(), database: target.database.clone() };
                        let snapshot = with_session(&slot, source, &cancel, |live| {
                            let (session, _) = live.session();
                            discover::snapshot_of(session, node, target.host.clone(), target.port, &mut notes)
                        });
                        match snapshot {
                            Ok(snap) => snapshots.push(snap),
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
                for note in &notes {
                    this.report_note(note.clone(), cx);
                }
                if let Some(live) = &mut this.live {
                    live.snapshots = snapshots;
                    live.detection = Some(detection);
                    live.notes.extend(notes);
                }
                cx.notify();
            });
        }));
    }

    /// The degraded-read notes a discovery collects (a denied `subconninfo`, ...):
    /// warnings, not failures, but worth keeping copyable in the Error Log.
    fn report_note(&self, message: impl AsRef<str>, cx: &mut Context<Self>) {
        let message = message.as_ref().to_string();
        let _ = self.root.update(cx, |root, _| root.report_warning(crate::error_log::Area::Replication, None, &message));
    }

    /// Dismisses the live discovery view, back to the saved groups.
    pub(in crate::app) fn dismiss_live(&mut self, cx: &mut Context<Self>) {
        self.live = None;
        self.notice = None;
        cx.notify();
    }

    /// Saves the live mesh as a named group — the monitoring unit: the Tasks tab
    /// watches it and its checks record history. Blocked while any node is still
    /// unknown: those nodes need a connection bound to them first.
    pub(in crate::app) fn save_live(&mut self, cx: &mut Context<Self>) {
        let Some(live) = &self.live else {
            return;
        };
        let Some(detection) = live.detection.clone() else {
            self.notice = Some(t!("replication.save_needs_detection").into_owned());
            cx.notify();
            return;
        };
        if !detection.unknown.is_empty() {
            let names = detection.unknown.iter().map(|u| u.id.clone()).collect::<Vec<_>>().join(", ");
            self.notice = Some(format!("{}: {names}", t!("replication.save_blocked_unknown")));
            cx.notify();
            return;
        }
        let body = body_of(&detection);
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
                self.notice = Some(t!("replication.group_saved").into_owned());
                self.live = None;
                self.selected = Some(record.id.clone());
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

    /// Saves a `replication_health` task for the selected named group: the Tasks tab
    /// runs it on its schedule (every 5 minutes) and the run lands in the group's
    /// history. Read-only, like the page.
    pub(in crate::app) fn monitor_selected(&mut self, cx: &mut Context<Self>) {
        let Some((id, name, body)) = self.selected_row().map(|row| (row.id.clone(), row.name.clone(), row.body.clone())) else {
            self.notice = Some(t!("replication.monitor_needs_group").into_owned());
            cx.notify();
            return;
        };
        let db = self.root.read_with(cx, |root, _| root.tasks_db()).unwrap_or_else(|_| engine_storage::app_db::default_path());
        let connection_id = body.nodes.first().map(|node| node.connection_id.clone()).unwrap_or_default();
        let now = now();
        let record = engine_storage::tasks::TaskRecord {
            id: uuid::Uuid::new_v4().to_string(),
            name,
            kind: crate::app::tasks::spec::TaskKind::ReplicationHealth.id().to_string(),
            connection_id,
            settings_json: crate::app::tasks::spec::settings_json(None, &crate::app::tasks::spec::ReplicationHealthBody { group_id: id }, false),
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
                    .child(self.discover_button(cx))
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
                            .children(self.confirm_delete_row(cx)),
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

/// The group body a detection proposes: the detected nodes and links, with the
/// topology the detection found. A custom topology keeps the detected pairs.
fn body_of(detection: &Detection) -> GroupBody {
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
    GroupBody { nodes, topology, pairs, conflict_policy: ConflictPolicy::Unspecified }
}

pub(in crate::app) fn topology_label(topology: Topology) -> &'static str {
    match topology {
        Topology::FullMesh => tstatic!("replication.topology_full_mesh"),
        Topology::Ring => tstatic!("replication.topology_ring"),
        Topology::Custom => tstatic!("replication.topology_custom"),
    }
}

