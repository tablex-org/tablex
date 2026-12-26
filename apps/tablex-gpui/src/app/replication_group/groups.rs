//! The central Replication groups page: every saved group with its last monitor run,
//! The singleton central topology for the sidebar's saved clusters and for transient
//! live discovery. A saved cluster has a slim name bar and its polygon map
//! ([`super::map`]); membership and health actions live in [`super::clusters`]. Live
//! discovery keeps its save/dismiss controls until it becomes a saved cluster.
//! Read-only: the page draws, detects and checks; setup plan and apply are later
//! branches. A connection's own "Replication" menu item seeds discovery from that
//! connection ([`super::mod`]'s `open_replication`).

use std::cell::Cell;
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{AnyElement, Context, Entity, Subscription, Task, WeakEntity, Window};
use gpui_component::button::{Button, DropdownButton};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::menu::PopupMenuItem;

use super::checks::read_error_text;
use super::discover::{self, same_host, Candidate, Detection, NodeSnapshot};
use super::map::{self, RunStatus};
use super::model::{body_json, ConflictPolicy, GroupBody, NodeId, NodeRef, Pair, PendingAction, Target, Topology};
use super::super::dashboard::{cancel_off_thread, release, with_session, Cancel, SessionSource, Slot};
use super::super::*;
use crate::connections::ConnectionKind;
use crate::navigator::{ClusterMember, SidebarCluster};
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
    /// Opens the central Replication groups tab, or shows the one that is open.
    pub(in crate::app) fn open_replication_groups(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reload_replication_clusters(cx);
        self.workspace.open_replication_groups_tab(&t!("replication.groups_title"));
        self.ensure_replication_groups_view(window, cx);
        self.notify_chrome(cx);
    }

    /// Creates or reloads the shared health coordinator without opening its tab. A
    /// sidebar expansion uses the same runner as the central page, so the two paths
    /// cannot start competing health scans.
    pub(in crate::app) fn ensure_replication_groups_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The targets are built here, before the view exists or reloads: the view must
        // not read the root while the app is being updated. The map names its boxes
        // from them, so they are fresh on every open, not only on the setup click.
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

    /// The tab closed: its view goes with it.
    pub(in crate::app) fn replication_groups_tab_closing(&mut self, tab_id: u64) {
        if self.workspace.tab(tab_id).is_some_and(|tab| tab.kind == TabKind::ReplicationGroups) {
            self.replication_groups.view = None;
            self.navigator.set_temporary_cluster(None);
            self.navigator_ui.generation = self.navigator.generation();
        }
    }
}


/// The stable, non-persistent id of the single discovery draft. It never comes from
/// the store, so saved-cluster operations can reject it explicitly.
pub(in crate::app) const DISCOVERY_DRAFT_ID: &str = "replication-discovery-draft";

/// One saved cluster projected for the central name bar and status map.
/// `pub(in crate::app)` so the status map ([`super::map`]) reads the selected row.
#[derive(Clone)]
pub(in crate::app) struct GroupRow {
    pub(in crate::app) id: String,
    pub(in crate::app) name: String,
    pub(in crate::app) topology: Topology,
    /// The group's body: the nodes and pairs the map draws.
    pub(in crate::app) body: GroupBody,
}

type NodeKey = (String, String);
type PairKey = (NodeKey, NodeKey);

fn node_key(id: &NodeId) -> NodeKey {
    (id.connection_id.clone(), id.database.clone())
}

fn pair_key(pair: &Pair) -> PairKey {
    (node_key(&pair.publisher), node_key(&pair.subscriber))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecordedPubSub {
    Same,
    Missing,
    Different,
}

/// A stored credential variant can match a scanned snapshot by exact connection id or
/// by the same database and configured/reported endpoint. Different databases never
/// fold together, even on one PostgreSQL cluster.
fn snapshot_matches_target(target: &Target, stored: &NodeId, snapshot: &NodeSnapshot) -> bool {
    if snapshot.node == *stored {
        return true;
    }
    if snapshot.node.database != stored.database || target.database != stored.database {
        return false;
    }
    let configured = match (&snapshot.configured_host, &target.host) {
        (Some(snapshot_host), Some(target_host)) => {
            snapshot.configured_port == target.port && same_host(snapshot_host, target_host)
        }
        _ => false,
    };
    let reported = match (&snapshot.server_addr, &target.host) {
        (Some(snapshot_host), Some(target_host)) => {
            snapshot.server_port == target.port && same_host(snapshot_host, target_host)
        }
        _ => false,
    };
    configured || reported
}

/// Maps every stored node to one distinct detected logical node. The returned vector
/// is indexed by the stored node position and contains detected node positions.
fn named_node_mapping(
    row: &GroupRow,
    targets: &[Target],
    detection: &Detection,
    snapshots: &[NodeSnapshot],
) -> Option<Vec<usize>> {
    if detection.nodes.len() != row.body.nodes.len() {
        return None;
    }
    let mut used = BTreeSet::new();
    let mut mapping = Vec::with_capacity(row.body.nodes.len());
    for node in &row.body.nodes {
        let stored = node.id();
        let target = targets
            .iter()
            .find(|target| target.connection_id == stored.connection_id && target.database == stored.database);
        let found = detection.nodes.iter().enumerate().find(|(index, logical)| {
            if used.contains(index) {
                return false;
            }
            logical.members.contains(&stored)
                || target.is_some_and(|target| {
                    logical.members.iter().any(|member| {
                        snapshots.iter().any(|snapshot| {
                            snapshot.node == *member && snapshot_matches_target(target, &stored, snapshot)
                        })
                    })
                })
        });
        let Some((index, _)) = found else {
            return None;
        };
        used.insert(index);
        mapping.push(index);
    }
    Some(mapping)
}

/// The directed endpoint pairs must agree after credential variants are mapped back to
/// the named cluster's stored connection ids.
fn named_pairs_match(
    row: &GroupRow,
    detection: &Detection,
    mapping: &[usize],
) -> bool {
    let mut inverse = vec![None; detection.nodes.len()];
    for (stored, detected) in mapping.iter().copied().enumerate() {
        inverse[detected] = Some(stored);
    }
    let expected: BTreeSet<PairKey> = row.body.pairs().iter().map(pair_key).collect();
    let mut actual = BTreeSet::new();
    for edge in &detection.edges {
        let Some(publisher_logical) = detection.nodes.iter().position(|node| node.node == edge.publisher) else {
            return false;
        };
        let Some(subscriber_logical) = detection.nodes.iter().position(|node| node.node == edge.subscriber) else {
            return false;
        };
        let Some(publisher) = inverse[publisher_logical] else {
            return false;
        };
        let Some(subscriber) = inverse[subscriber_logical] else {
            return false;
        };
        actual.insert((
            node_key(&row.body.nodes[publisher].id()),
            node_key(&row.body.nodes[subscriber].id()),
        ));
    }
    expected == actual
}

/// Compares the detected publication/subscription names with the latest recorded
/// objects. Missing object history is refreshable; a conflict is a different mesh and
/// must remain a live discovery rather than overwriting the named cluster.
fn recorded_pubsub(
    row: &GroupRow,
    runs: &HashMap<String, RunStatus>,
    detection: &Detection,
    snapshots: &[NodeSnapshot],
    mapping: &[usize],
) -> RecordedPubSub {
    let Some(run) = runs.get(&row.id) else {
        return RecordedPubSub::Missing;
    };
    let mut missing = false;
    for (stored_index, node) in row.body.nodes.iter().enumerate() {
        let Some(objects) = run.objects.get(&node_key(&node.id())) else {
            missing = true;
            continue;
        };
        let detected_index = mapping[stored_index];
        let logical = &detection.nodes[detected_index];
        let recorded_publications: BTreeSet<String> = objects
            .publications
            .iter()
            .map(|publication| publication.name.clone())
            .collect();
        let mut detected_publications = BTreeSet::new();
        for snapshot in snapshots.iter().filter(|snapshot| logical.members.contains(&snapshot.node)) {
            for publication in &snapshot.publications {
                detected_publications.insert(publication.name.clone());
            }
        }
        if recorded_publications != detected_publications {
            return RecordedPubSub::Different;
        }
        let recorded_subscriptions: BTreeSet<String> = objects
            .subscriptions
            .iter()
            .map(|subscription| subscription.name.clone())
            .collect();
        let mut detected_subscriptions = BTreeSet::new();
        for edge in &detection.edges {
            let subscriber = detection.nodes.iter().position(|node| node.node == edge.subscriber);
            if subscriber == Some(detected_index) {
                detected_subscriptions.insert(edge.subscription.clone());
            }
        }
        if recorded_subscriptions != detected_subscriptions {
            return RecordedPubSub::Different;
        }
    }
    if missing {
        RecordedPubSub::Missing
    } else {
        RecordedPubSub::Same
    }
}

/// Finds a named cluster equivalent to a completed detection. The bool is true when
/// the cluster has no complete recorded pub/sub history and should be refreshed.
fn matching_named_cluster(
    rows: &[GroupRow],
    runs: &HashMap<String, RunStatus>,
    targets: &[Target],
    detection: &Detection,
    snapshots: &[NodeSnapshot],
) -> Option<(String, String, bool)> {
    if !detection.unknown.is_empty() || !detection.pending.is_empty() || !detection.unmatched.is_empty() {
        return None;
    }
    rows.iter().find_map(|row| {
        if row.body.nodes.len() < 2 {
            return None;
        }
        let mapping = named_node_mapping(row, targets, detection, snapshots)?;
        if !named_pairs_match(row, detection, &mapping) {
            return None;
        }
        match recorded_pubsub(row, runs, detection, snapshots, &mapping) {
            RecordedPubSub::Different => None,
            RecordedPubSub::Same => Some((row.id.clone(), row.name.clone(), false)),
            RecordedPubSub::Missing => Some((row.id.clone(), row.name.clone(), true)),
        }
    })
}

pub(in crate::app) struct GroupsView {
    /// Kept for the map slice: clicking a server box opens its connection through it.
    pub(in crate::app) root: WeakEntity<AppRoot>,
    /// The store groups are read and saved to; tests point it at a temp file (the real
    /// store is the user's database).
    pub(in crate::app) db: PathBuf,
    pub(in crate::app) rows: Vec<GroupRow>,
    pub(in crate::app) selected: Option<String>,
    /// The unsaved detection currently projected as a temporary sidebar cluster.
    /// Saved rows remain separate so named-cluster matching never considers the draft.
    pub(in crate::app) draft: Option<GroupRow>,
    message: Option<String>,
    /// The saved PostgreSQL connections the page was opened with.
    pub(in crate::app) targets: Vec<Target>,
    /// The action running now (`"check"`): one at a time, a slow server is asked once.
    pub(in crate::app) busy: Option<&'static str>,
    /// A topology open asked for a check while another run was active. The latest
    /// selected cluster is checked once when that run finishes.
    pub(in crate::app) check_queued: bool,
    /// The cluster whose sidebar expansion already scheduled a check. Opening that
    /// cluster immediately afterwards reuses the run instead of recording a duplicate.
    pub(in crate::app) expansion_check: Option<String>,
    pub(in crate::app) notice: Option<String>,
    pub(in crate::app) cancel: Cancel,
    pub(in crate::app) task: Option<Task<()>>,
    /// The last recorded run of each group, parsed for the map's colors.
    pub(in crate::app) runs: HashMap<String, RunStatus>,
    /// The map area's last measured size: the boxes are positioned from it (a canvas
    /// reports the size and asks for a re-render when it changes).
    pub(in crate::app) map_size: Rc<Cell<(f32, f32)>>,
    /// An action asked for while its connections were closed: the action and the
    /// connections still missing. Run by `connection_came_up` once none are missing.
    pub(in crate::app) pending: Option<(PendingAction, std::collections::BTreeSet<String>)>,
    /// The transient discovery draft: a found mesh around one seeded connection,
    /// re-derived on each seed and never persisted until saved as a named cluster.
    pub(in crate::app) live: Option<LiveMesh>,
    pub(in crate::app) group_name: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

/// The snapshots read for one seeded connection (the seed first, then the candidates
/// its snapshot pointed at), and the detection over them when the scan completes.
pub(in crate::app) struct LiveMesh {
    /// The seeded connection.
    pub(in crate::app) seed: String,
    /// The saved selection to restore when the draft is dismissed.
    pub(in crate::app) return_to: Option<String>,
    pub(in crate::app) snapshots: Vec<NodeSnapshot>,
    /// The candidate connections the seed's snapshot pointed at (after the seed read):
    /// direct address matches, or the same-database fallback when none matched.
    pub(in crate::app) candidates: Vec<String>,
    /// Stored members when this is a named-cluster refresh; None for an unscoped
    /// connection discovery. This also scopes the connection listing and fallback reads.
    pub(in crate::app) member_connections: Option<BTreeSet<String>>,
    pub(in crate::app) detection: Option<Detection>,
}

/// The connection choices shown by Discover and used for its reads. Named-cluster
/// scope keeps alternative credential variants out; unscoped discovery keeps all.
fn scoped_discovery_targets(targets: &[Target], members: Option<&BTreeSet<String>>) -> Vec<Target> {
    targets
        .iter()
        .filter(|target| members.is_none_or(|members| members.contains(&target.connection_id)))
        .cloned()
        .collect()
}

/// Connections to read after the seed snapshot. A named cluster already declares its
/// membership, so every other stored member is read: a direct match for one peer must
/// not hide a second peer that needs the same-database fallback. Unscoped discovery
/// keeps the narrower direct-then-fallback search.
fn discovery_read_candidates(snapshot: &NodeSnapshot, saved: &[Candidate], named_scope: bool) -> Vec<NodeId> {
    if named_scope {
        return saved
            .iter()
            .filter(|candidate| candidate.node != snapshot.node)
            .map(|candidate| candidate.node.clone())
            .collect();
    }
    let direct = discover::candidates(snapshot, saved);
    if direct.is_empty() {
        discover::same_database_candidates(snapshot, saved)
    } else {
        direct
    }
}

impl GroupsView {
    pub(in crate::app) fn new(root: WeakEntity<AppRoot>, db: PathBuf, targets: Vec<Target>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut view = Self {
            root,
            db,
            rows: Vec::new(),
            selected: None,
            draft: None,
            message: None,
            targets,
            busy: None,
            check_queued: false,
            expansion_check: None,
            notice: None,
            cancel: Cancel::default(),
            task: None,
            runs: HashMap::new(),
            map_size: Rc::new(Cell::new((0.0, 0.0))),
            pending: None,
            live: None,
            group_name: cx.new(|cx| InputState::new(window, cx).placeholder(tstatic!("replication.group_name_placeholder"))),
            _subscriptions: Vec::new(),
        };
        view.wire(cx);
        view.reload(cx);
        view
    }

    fn wire(&mut self, cx: &mut Context<Self>) {
        self._subscriptions.push(cx.subscribe(&self.group_name, |this, state, event: &InputEvent, cx| {
            if !matches!(event, InputEvent::Change) || this.draft.is_none() {
                return;
            }
            let entered = state.read(cx).value().trim().to_owned();
            if let Some(draft) = &mut this.draft {
                draft.name = if entered.is_empty() {
                    t!("replication.discovery_draft").into_owned()
                } else {
                    entered
                };
            }
            this.sync_draft_sidebar(Some(DISCOVERY_DRAFT_ID.to_owned()), cx);
            cx.notify();
        }));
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
                        let body = group.body;
                        Some(GroupRow {
                            id,
                            name: group.record.name.clone(),
                            topology: body.topology,
                            body,
                        })
                    })
                    .collect();
                let selected_exists = self.rows.iter().any(|row| Some(&row.id) == self.selected.as_ref())
                    || self.draft.as_ref().is_some_and(|row| Some(&row.id) == self.selected.as_ref());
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

    /// Projects the draft without writing a group record. The sidebar slot is
    /// separate from saved clusters, so an ordinary store reload preserves it.
    fn sync_draft_sidebar(&mut self, select: Option<String>, cx: &mut Context<Self>) {
        let (cluster, flow) = if let Some(row) = self.draft.as_ref() {
            let members: Vec<ClusterMember> = row
                .body
                .nodes
                .iter()
                .map(|node| ClusterMember {
                    connection_id: node.connection_id.clone(),
                    database: node.database.clone(),
                })
                .collect();
            let snapshots = self.live.as_ref().map(|live| live.snapshots.clone()).unwrap_or_default();
            let flow = super::clusters::discovery_replication_flow(&members, &self.targets, snapshots);
            (
                Some(SidebarCluster {
                    id: row.id.clone(),
                    name: row.name.clone(),
                    members,
                    link_publications: Vec::new(),
                    temporary: true,
                }),
                Some((row.id.clone(), flow)),
            )
        } else {
            (None, None)
        };
        let _ = self.root.update(cx, move |root, cx| {
            root.set_temporary_replication_cluster(cluster, select, cx);
            if let Some((id, flow)) = flow {
                root.apply_temporary_replication_flow(&id, flow, cx);
            }
        });
    }

    pub(in crate::app) fn clear_discovery(&mut self) {
        self.live = None;
        self.draft = None;
    }

    /// Gives a new detection the same central page and sidebar shape as a saved
    /// cluster. It remains unsaved until the name is confirmed with Save.
    fn present_discovery_draft(&mut self, cx: &mut Context<Self>) {
        let Some(live) = &self.live else {
            return;
        };
        let Some(detection) = live.detection.clone() else {
            return;
        };
        let body = body_of(&detection);
        let entered_name = self.group_name.read(cx).value().trim().to_owned();
        let name = if entered_name.is_empty() {
            t!("replication.discovery_draft").into_owned()
        } else {
            entered_name
        };
        self.draft = Some(GroupRow {
            id: DISCOVERY_DRAFT_ID.to_owned(),
            name,
            topology: body.topology,
            body,
        });
        self.selected = Some(DISCOVERY_DRAFT_ID.to_owned());
        self.sync_draft_sidebar(Some(DISCOVERY_DRAFT_ID.to_owned()), cx);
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
        self.expansion_check = None;
        let message = message.to_owned();
        self.notice = Some(message.clone());
        self.report_failure(message, cx);
        cx.notify();
    }

    /// The cluster selected in the sidebar: what the map and health actions work on.
    pub(in crate::app) fn selected_row(&self) -> Option<&GroupRow> {
        self.draft
            .iter()
            .chain(self.rows.iter())
            .find(|row| Some(&row.id) == self.selected.as_ref())
    }

    fn draft_selected(&self) -> bool {
        self.draft.as_ref().is_some_and(|row| Some(&row.id) == self.selected.as_ref())
    }

    /// The header's Discover button: the button half re-seeds the live view (or the
    /// selected connection/cluster member on a fresh page). The caret menu lists the
    /// saved PostgreSQL connections in the current scope: stored members for a named
    /// cluster, or every connection for an unscoped discovery.
    fn discover_button(&self, cx: &mut Context<Self>) -> AnyElement {
        let root = self.root.clone();
        let member_connections = self
            .live
            .as_ref()
            .and_then(|live| live.member_connections.clone())
            .or_else(|| self.root.read_with(cx, |root, _| root.replication_discovery_members()).ok().flatten())
            .or_else(|| {
                self.selected_row().map(|row| {
                    row.body
                        .nodes
                        .iter()
                        .map(|node| node.connection_id.clone())
                        .collect()
                })
            });
        let targets = scoped_discovery_targets(&self.targets, member_connections.as_ref());
        let live_seed = self.live.as_ref().map(|live| live.seed.clone());
        let cluster_seed = member_connections
            .as_ref()
            .and_then(|_| self.selected_row())
            .and_then(|row| row.body.nodes.first())
            .map(|node| node.connection_id.clone());
        let selected_seed = self.root.read_with(cx, |root, _| root.replication_discovery_seed()).ok().flatten();
        let button_root = self.root.clone();
        let button_members = member_connections.clone();
        let button_seed = live_seed.or(cluster_seed).or(selected_seed);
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
                            // open_replication reloads this same view through the root.
                            // Run after the button listener releases its GroupsView lease.
                            let root = button_root.clone();
                            let members = button_members.clone();
                            window.defer(cx, move |window, cx| {
                                let _ = root.update(cx, |root, cx| root.open_replication_with_members(&seed, members, window, cx));
                            });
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
                    let members = member_connections.clone();
                    menu = menu.item(PopupMenuItem::new(target.name.clone()).on_click(move |_, window, app| {
                        let members = members.clone();
                        let _ = root.update(app, |this, cx| this.open_replication_with_members(&id, members, window, cx));
                    }));
                }
                menu
            })
            .into_any_element()
    }

    /// Seeds the live discovery from a connection: the mesh around it is re-derived
    /// now — the seed's snapshot first, then the direct candidates its upstreams and
    /// senders point at; when no address matches, the saved connections to the same
    /// database are the fallback behind Docker DNS and localhost port mappings.
    /// Runs deferred from the opener: this reads the root back for the targets.
    pub(in crate::app) fn seed_detect(
        &mut self,
        connection: &str,
        member_connections: Option<BTreeSet<String>>,
        cx: &mut Context<Self>,
    ) {
        let targets = self.root.read_with(cx, |root, _| root.replication_targets()).unwrap_or_default();
        let member_connections = member_connections.filter(|members| members.contains(connection));
        let had_draft = self.draft.is_some();
        let return_to = self
            .live
            .as_ref()
            .and_then(|live| live.return_to.clone())
            .or_else(|| self.selected.clone())
            .filter(|id| self.rows.iter().any(|row| &row.id == id));
        self.clear_discovery();
        self.sync_draft_sidebar(if had_draft { return_to.clone() } else { None }, cx);
        self.targets = targets;
        self.live = Some(LiveMesh {
            seed: connection.to_owned(),
            return_to,
            snapshots: Vec::new(),
            candidates: Vec::new(),
            member_connections,
            detection: None,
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
            let member_connections = live.member_connections.clone();
            let named_scope = member_connections.is_some();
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
                .filter(|target| member_connections.as_ref().is_none_or(|members| members.contains(&target.connection_id)))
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
                        let found = snapshot
                            .as_ref()
                            .ok()
                            .map(|snap| discovery_read_candidates(snap, &saved, named_scope))
                            .unwrap_or_default();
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
            if !self.adopt_named_detection(cx) {
                self.present_discovery_draft(cx);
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
                }
                if !this.adopt_named_detection(cx) {
                    this.present_discovery_draft(cx);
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

    /// Adopts a completed detection that is already represented by a named cluster.
    /// Identical recorded pub/sub simply selects that cluster; missing object history
    /// starts the same health-plus-sidebar refresh as an explicit Check now.
    fn adopt_named_detection(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(live) = &self.live else {
            return false;
        };
        let Some(detection) = live.detection.clone() else {
            return false;
        };
        let snapshots = live.snapshots.clone();
        let Some((id, name, refresh)) = matching_named_cluster(&self.rows, &self.runs, &self.targets, &detection, &snapshots) else {
            return false;
        };
        self.clear_discovery();
        self.selected = Some(id.clone());
        self.sync_draft_sidebar(Some(id), cx);
        if refresh {
            self.check_when_idle(cx);
        }
        self.notice = Some(
            if refresh {
                t!("replication.discovery_refresh", name = name)
            } else {
                t!("replication.discovery_existing", name = name)
            }
            .into_owned(),
        );
        cx.notify();
        true
    }

    /// Dismisses the draft and removes its temporary sidebar row, restoring the
    /// saved selection from which discovery started.
    pub(in crate::app) fn dismiss_live(&mut self, cx: &mut Context<Self>) {
        let return_to = self
            .live
            .as_ref()
            .and_then(|live| live.return_to.clone())
            .or_else(|| self.selected.clone())
            .filter(|id| self.rows.iter().any(|row| &row.id == id))
            .or_else(|| self.rows.first().map(|row| row.id.clone()));
        self.clear_discovery();
        self.selected = return_to;
        self.sync_draft_sidebar(self.selected.clone(), cx);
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
                self.clear_discovery();
                self.selected = Some(record.id.clone());
                self.reload_all(cx);
                self.sync_draft_sidebar(self.selected.clone(), cx);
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
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let drafting = self.draft_selected();
        let title = match self.selected_row() {
            Some(row) => format!("{} · {}", row.name, topology_label(row.topology)),
            None => t!("replication.groups_title").into_owned(),
        };
        let title_content = if drafting {
            div()
                .debug_selector(|| "replication-group-name".into())
                .flex_1()
                .min_w_0()
                .child(Input::new(&self.group_name).small())
                .into_any_element()
        } else {
            div().flex_1().min_w_0().truncate().text_size(px(13.0)).child(title).into_any_element()
        };
        let discovery_pending = self.live.is_some() && !drafting;
        let content = if drafting {
            self.map_area(cx)
        } else {
            self.topology_content(cx)
        };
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
                    .children(drafting.then(|| {
                        ui::action_button("replication-save", 0u64, t!("replication.save_group"))
                            .debug_selector(|| "replication-save".into())
                            .disabled(self.busy.is_some())
                            .on_click(cx.listener(|this, _, _, cx| this.save_live(cx)))
                            .into_any_element()
                    }))
                    .children(drafting.then(|| {
                        ui::action_button("replication-live-dismiss", 0u64, t!("replication.live_dismiss"))
                            .debug_selector(|| "replication-live-dismiss".into())
                            .on_click(cx.listener(|this, _, _, cx| this.dismiss_live(cx)))
                            .into_any_element()
                    }))
                    .child(self.discover_button(cx))
                    .child(
                        ui::action_button("replication-groups-refresh", 0u64, t!("replication.groups_refresh"))
                            .debug_selector(|| "replication-groups-refresh".into())
                            .on_click(cx.listener(|this, _, _, cx| this.reload_all(cx))),
                    ),
            )
            .children(discovery_pending.then(|| {
                div()
                    .debug_selector(|| "replication-live-scanning".into())
                    .flex_shrink_0()
                    .px(px(12.0))
                    .py(px(6.0))
                    .border_b_1()
                    .border_color(theme::border())
                    .text_size(px(11.5))
                    .text_color(theme::text_muted())
                    .child(if self.busy == Some("discover") {
                        t!("replication.live_scanning").into_owned()
                    } else {
                        t!("replication.opening_connections").into_owned()
                    })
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
                    .p(px(12.0))
                    .child(content),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn target(id: &str, port: u16) -> Target {
        Target {
            connection_id: id.into(),
            name: id.into(),
            user: if id.ends_with("admin") { "postgres".into() } else { "db_owner".into() },
            database: "shop".into(),
            host: Some("localhost".into()),
            port: Some(port),
        }
    }

    #[test]
    fn named_discovery_lists_only_stored_members_and_unscoped_lists_all_variants() {
        let targets = vec![
            target("pg1", 55431),
            target("pg2", 55432),
            target("pg3", 55433),
            target("pg1 admin", 55431),
            target("pg2 admin", 55432),
            target("pg3 admin", 55433),
        ];
        let members = BTreeSet::from(["pg1 admin".to_string(), "pg2 admin".to_string(), "pg3 admin".to_string()]);
        let scoped = scoped_discovery_targets(&targets, Some(&members));
        let ids: Vec<String> = scoped.into_iter().map(|target| target.connection_id).collect();
        assert_eq!(ids, vec!["pg1 admin".to_string(), "pg2 admin".to_string(), "pg3 admin".to_string()]);
        assert_eq!(scoped_discovery_targets(&targets, None).len(), 6, "an ordinary connection discovery keeps every variant");
    }

    #[test]
    fn named_discovery_reads_every_stored_member_when_only_one_peer_matches_directly() {
        let targets = vec![target("pg1 admin", 55431), target("pg2 admin", 55432), target("pg3 admin", 55433)];
        let saved: Vec<Candidate> = targets
            .iter()
            .map(|target| Candidate {
                node: NodeId {
                    connection_id: target.connection_id.clone(),
                    database: target.database.clone(),
                },
                host: target.host.clone(),
                port: target.port,
                user: Some(target.user.clone()),
            })
            .collect();
        let mut snapshot = NodeSnapshot {
            node: NodeId {
                connection_id: "pg1 admin".into(),
                database: "shop".into(),
            },
            configured_host: Some("localhost".into()),
            configured_port: Some(55431),
            ..Default::default()
        };
        snapshot.subscriptions.push(discover::SubSnapshot {
            name: "sub_pg2".into(),
            enabled: true,
            origin: "none".into(),
            slot_name: Some("sub_pg2".into()),
            upstream: Some(discover::Conninfo {
                host: Some("localhost".into()),
                port: Some(55432),
                dbname: Some("shop".into()),
                user: Some("postgres".into()),
            }),
            sender_host: None,
            sender_port: None,
        });

        let unscoped = discovery_read_candidates(&snapshot, &saved, false);
        assert_eq!(unscoped, vec![NodeId {
            connection_id: "pg2 admin".into(),
            database: "shop".into(),
        }], "a direct match keeps the unscoped search narrow");
        let named = discovery_read_candidates(&snapshot, &saved, true);
        let ids: Vec<String> = named.into_iter().map(|node| node.connection_id).collect();
        assert_eq!(ids, vec!["pg2 admin".to_string(), "pg3 admin".to_string()], "the named mesh reads the fallback peer too");
    }

    #[test]
    fn a_three_node_first_run_adopts_the_named_mesh_after_reading_the_fallback_peer() {
        let make_snapshot = |id: &str| {
            let mut snapshot = NodeSnapshot {
                node: NodeId { connection_id: id.into(), database: "shop".into() },
                configured_host: Some(format!("{id}.internal")),
                configured_port: Some(5432),
                cluster: Some(format!("cluster-{id}")),
                ..Default::default()
            };
            for other in ["pg1", "pg2", "pg3"].into_iter().filter(|other| *other != id) {
                let name = format!("sub_{id}_from_{other}");
                snapshot.subscriptions.push(discover::SubSnapshot {
                    name: name.clone(),
                    enabled: true,
                    origin: "none".into(),
                    slot_name: Some(name),
                    upstream: Some(discover::Conninfo {
                        host: Some(format!("{other}.internal")),
                        port: Some(5432),
                        dbname: Some("shop".into()),
                        user: Some("postgres".into()),
                    }),
                    sender_host: None,
                    sender_port: None,
                });
            }
            snapshot
        };
        let snapshots = vec![make_snapshot("pg1"), make_snapshot("pg2"), make_snapshot("pg3")];
        let mut targets = vec![target("pg1", 5432), target("pg2", 5432), target("pg3", 55433)];
        for (index, target) in targets.iter_mut().enumerate() {
            target.user = "postgres".into();
            target.host = Some(if index == 2 { "localhost".into() } else { format!("pg{}.internal", index + 1) });
        }
        let saved: Vec<Candidate> = targets
            .iter()
            .map(|target| Candidate {
                node: NodeId { connection_id: target.connection_id.clone(), database: target.database.clone() },
                host: target.host.clone(),
                port: target.port,
                user: Some(target.user.clone()),
            })
            .collect();
        let row = GroupRow {
            id: "g1".into(),
            name: "cx".into(),
            topology: Topology::FullMesh,
            body: GroupBody {
                nodes: ["pg1", "pg2", "pg3"]
                    .into_iter()
                    .map(|id| NodeRef {
                        connection_id: id.into(),
                        database: "shop".into(),
                        admin_connection_id: None,
                        advertised: None,
                        initialize: false,
                    })
                    .collect(),
                topology: Topology::FullMesh,
                pairs: Vec::new(),
                conflict_policy: ConflictPolicy::Unspecified,
            },
        };
        let rows = vec![row];
        let runs = HashMap::new();

        // The old unscoped search stops after the direct pg2 match. pg3 remains
        // unknown, so the first run cannot adopt the saved three-node mesh.
        let narrow = discovery_read_candidates(&snapshots[0], &saved, false);
        assert_eq!(narrow.len(), 1, "the fixture has one direct and one fallback peer");
        let partial = vec![snapshots[0].clone(), snapshots[1].clone()];
        let partial_detection = discover::detect(&partial);
        assert!(matching_named_cluster(&rows, &runs, &targets, &partial_detection, &partial).is_none());

        let read = discovery_read_candidates(&snapshots[0], &saved, true);
        assert_eq!(read.len(), 2, "named scope reads both pg2 and pg3");
        let detection = discover::detect(&snapshots);
        assert_eq!(detection.edges.len(), 6, "{detection:?}");
        assert_eq!(detection.topology, Some(Topology::FullMesh));
        let adopted = matching_named_cluster(&rows, &runs, &targets, &detection, &snapshots)
            .expect("the complete first run adopts cx for a pub/sub refresh");
        assert_eq!(adopted, ("g1".to_string(), "cx".to_string(), true));
    }
}

