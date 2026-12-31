//! GPUI state and actions for explicit single-database discovery.
//!
//! Initial Discover opens only the selected connection. Assigning a later box reads
//! only that connection and rebuilds the display from the union of read snapshots.
//! Save explicitly writes the current resolved topology without inferring a
//! saved-connection identity.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use gpui::{Context, Entity, Subscription, Window};
use gpui_component::searchable_list::SearchableVec;
use gpui_component::select::{SelectEvent, SelectState};

use super::super::dashboard::{cancel_off_thread, release, with_session, Cancel, SessionSource, Slot};
use super::super::*;
use super::checks::read_error_text;
use super::discover::{snapshot_of, Scan, SEED_KEY};
use super::groups::{ConnectionChoice, GroupsView};
use super::map::DiagramData;
use super::model::NodeId;
use crate::navigator::{ClusterMember, SidebarCluster};
use crate::sql_account::catalog::ReadError;

pub(in crate::app) const DISCOVERY_DRAFT_ID: &str = "replication-discovery-draft";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum ScanAction {
    Seed,
    Assigned,
}

/// A persistent searchable Select for one reported remote node. Rebuilding the state
/// and subscription together prevents an old dropdown confirming into a newer scan.
pub(super) struct RemoteSelect {
    pub(super) state: Entity<SelectState<SearchableVec<ConnectionChoice>>>,
    /// Connection ids plus assignment state, so a changed join target rebuilds the Select.
    pub(super) choice_signature: Vec<(String, bool)>,
    selected: Option<String>,
    _subscription: Subscription,
}

/// Temporary discovery state. Nothing here is written to the group store.
pub(in crate::app) struct LiveScan {
    pub(in crate::app) scan: Scan,
    pub(super) return_to: Option<String>,
    pub(super) remote_selects: HashMap<String, RemoteSelect>,
    /// The one box whose explicit assignment is waiting for its own read.
    pub(in crate::app) assignment: Option<String>,
    /// Terminal open failures of the current explicit read, kept per connection so
    /// one failed member does not prevent the other bound nodes being read.
    pub(super) failures: BTreeMap<String, String>,
}

struct ScanRead {
    key: String,
    result: Result<engine_replication::discover::NodeSnapshot, ReadError>,
    notes: Vec<String>,
}

/// Blocking reads, called only inside `smol::unblock`. Each source is the connection
/// explicitly selected or bound by the user; this function has no candidate list.
fn read_all(
    reads: Vec<(String, NodeId, Result<SessionSource, String>)>,
    cancel: Cancel,
    cancelled: Arc<AtomicBool>,
) -> Vec<ScanRead> {
    reads
        .into_iter()
        .take_while(|_| !cancelled.load(Ordering::Acquire))
        .map(|(key, node, source)| {
            let mut slot = Slot::default();
            let mut notes = Vec::new();
            let result = with_session(&slot, source, &cancel, |live| {
                let (session, _) = live.session();
                snapshot_of(session, node, &mut notes)
            });
            release(&mut slot);
            ScanRead { key, result, notes }
        })
        .collect()
}

impl GroupsView {
    pub(in crate::app) fn discovery_selected(&self) -> bool {
        self.live.is_some() && self.selected.as_deref() == Some(DISCOVERY_DRAFT_ID)
    }

    pub(in crate::app) fn clear_discovery(&mut self) {
        self.stop_scan();
        self.live = None;
        self.map_hover.set(None);
    }

    /// Stops only discovery work; health monitoring has its own task and cancel state.
    pub(super) fn stop_scan(&mut self) {
        if let Some(cancelled) = self.scan_run_cancel.take() {
            cancelled.store(true, Ordering::SeqCst);
        }
        cancel_off_thread(&self.scan_cancel);
        self.scan_task = None;
        self.scan_busy = false;
        self.scan_pending = None;
    }

    /// Opens only connections named by an explicit Discover or node assignment.
    /// This is separate from the health `pending` action and its scheduler.
    fn ensure_scan_open(&mut self, connections: Vec<String>, action: ScanAction, cx: &mut Context<Self>) -> bool {
        let closed = super::open::open_closed(&self.root, &connections, cx);
        if closed.is_empty() {
            return true;
        }
        self.scan_pending = Some((action, closed.into_iter().collect()));
        self.notice = None;
        cx.notify();
        false
    }

    /// Resumes the exact deferred discovery action after its connections answer or
    /// deleted membership has been reconciled.
    pub(in crate::app) fn resume_discovery(&mut self, action: ScanAction, cx: &mut Context<Self>) {
        match action {
            ScanAction::Seed => self.discover_seed_inner(cx),
            ScanAction::Assigned => self.read_assigned_inner(cx),
        }
    }

    /// Routes the shared connection lifecycle to discovery first, without touching a
    /// health wait. Returns false when no discovery wait owns this connection.
    pub(super) fn scan_connection_came_up(&mut self, connection: &str, cx: &mut Context<Self>) -> bool {
        let Some((_, waiting)) = &mut self.scan_pending else {
            return false;
        };
        if !waiting.contains(connection) {
            return false;
        }
        waiting.remove(connection);
        if !waiting.is_empty() {
            return true;
        }
        let Some((action, _)) = self.scan_pending.take() else {
            return true;
        };
        self.notice = None;
        self.resume_discovery(action, cx);
        true
    }

    pub(super) fn scan_connection_failed(&mut self, connection: &str, message: &str, cx: &mut Context<Self>) -> bool {
        let Some((action, waiting)) = &mut self.scan_pending else {
            return false;
        };
        let action = *action;
        if !waiting.contains(connection) {
            return false;
        }
        waiting.remove(connection);
        if let Some(live) = &mut self.live {
            live.failures.insert(connection.to_string(), message.to_string());
        }
        if !waiting.is_empty() {
            cx.notify();
            return true;
        }
        self.scan_pending = None;
        self.notice = None;
        self.resume_discovery(action, cx);
        true
    }

    /// Starts a user-invoked scan of exactly one saved connection.
    pub(in crate::app) fn seed_discovery(&mut self, connection: &str, window: &mut Window, cx: &mut Context<Self>) {
        if (self.busy.is_some() || self.scan_busy) || (self.pending.is_some() || self.scan_pending.is_some()) {
            self.notice = Some(t!("replication.health_running").into_owned());
            cx.notify();
            return;
        }
        let Some(target) = self.targets.iter().find(|target| target.connection_id == connection).cloned() else {
            self.notice = Some(t!("replication.groups_empty").into_owned());
            cx.notify();
            return;
        };
        let return_to = self.selected.clone().filter(|id| id != DISCOVERY_DRAFT_ID);
        let name = target.name.clone();
        self.live = Some(LiveScan {
            scan: Scan::new(&target),
            return_to,
            remote_selects: HashMap::new(),
            assignment: None,
            failures: BTreeMap::new(),
        });
        self.selected = Some(DISCOVERY_DRAFT_ID.to_string());
        self.group_name.update(cx, |state, cx| state.set_value(name, window, cx));
        self.notice = None;
        self.sync_discovery_sidebar(Some(DISCOVERY_DRAFT_ID.to_string()), cx);
        self.discover_seed_inner(cx);
    }

    /// The initial read has one source only: the seed the user selected.
    fn discover_seed_inner(&mut self, cx: &mut Context<Self>) {
        if self.busy.is_some() || self.scan_busy {
            return;
        }
        let Some(live) = &self.live else {
            return;
        };
        let seed = live.scan.seed.clone();
        let connection = seed.connection_id.clone();
        if !live.failures.contains_key(&connection) && !self.ensure_scan_open(vec![connection.clone()], ScanAction::Seed, cx) {
            return;
        }
        let source = match self.live.as_ref().and_then(|live| live.failures.get(&connection)) {
            Some(message) => Err(message.clone()),
            None => self.source_for(&connection, cx),
        };
        self.scan_busy = true;
        self.notice = None;
        cx.notify();
        let cancel = Arc::clone(&self.scan_cancel);
        let cancelled = Arc::new(AtomicBool::new(false));
        self.scan_run_cancel = Some(Arc::clone(&cancelled));
        self.scan_task = Some(cx.spawn(async move |this, cx| {
            let work = cx.background_executor().spawn(async move {
                smol::unblock(move || read_all(vec![(SEED_KEY.to_string(), seed, source)], cancel, cancelled)).await
            });
            let mut reads = work.await;
            let _ = this.update(cx, |this, cx| {
                this.scan_busy = false;
                this.scan_run_cancel = None;
                if let Some(live) = &mut this.live {
                    live.failures.clear();
                    if let Some(read) = reads.pop() {
                        match read.result {
                            Ok(snapshot) => live.scan.apply_seed_snapshot(snapshot, read.notes),
                            Err(error) => {
                                let message = read_error_text(error);
                                live.scan.notes.extend(read.notes);
                                live.scan.fail_seed(message.clone());
                                this.notice = Some(message.clone());
                                this.report_failure(message, cx);
                            }
                        }
                    }
                }
                this.sync_discovery_sidebar(None, cx);
                cx.notify();
            });
        }));
    }

    /// Resumes only the box whose explicit assignment is pending. Other bound boxes
    /// are not read as a side effect of this connection coming up.
    fn read_assigned_inner(&mut self, cx: &mut Context<Self>) {
        if self.busy.is_some() || self.scan_busy {
            return;
        }
        let assigned = self.live.as_ref().and_then(|live| {
            let key = live.assignment.as_ref()?;
            let binding = live.scan.node(key)?.binding.clone()?;
            Some((key.clone(), binding))
        });
        let Some((key, binding)) = assigned else {
            return;
        };
        self.read_connections_inner(vec![(key, binding)], ScanAction::Assigned, cx);
    }

    fn read_connections_inner(&mut self, bindings: Vec<(String, NodeId)>, action: ScanAction, cx: &mut Context<Self>) {
        if self.busy.is_some() || self.scan_busy || bindings.is_empty() {
            return;
        }
        let failures = self.live.as_ref().map(|live| live.failures.clone()).unwrap_or_default();
        let opening: Vec<String> = bindings
            .iter()
            .map(|(_, id)| id.connection_id.clone())
            .filter(|connection| !failures.contains_key(connection))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if !self.ensure_scan_open(opening, action, cx) {
            return;
        }
        let reads: Vec<(String, NodeId, Result<SessionSource, String>)> = bindings
            .into_iter()
            .map(|(key, id)| {
                let source = match failures.get(&id.connection_id) {
                    Some(message) => Err(message.clone()),
                    None => self.source_for(&id.connection_id, cx),
                };
                (key, id, source)
            })
            .collect();
        self.scan_busy = true;
        self.notice = None;
        cx.notify();
        let cancel = Arc::clone(&self.scan_cancel);
        let cancelled = Arc::new(AtomicBool::new(false));
        self.scan_run_cancel = Some(Arc::clone(&cancelled));
        self.scan_task = Some(cx.spawn(async move |this, cx| {
            let work = cx.background_executor().spawn(async move {
                smol::unblock(move || read_all(reads, cancel, cancelled)).await
            });
            let reads = work.await;
            let _ = this.update(cx, |this, cx| {
                this.scan_busy = false;
                this.scan_run_cancel = None;
                if let Some(live) = &mut this.live {
                    live.assignment = None;
                    live.failures.clear();
                    for read in reads {
                        match read.result {
                            Ok(snapshot) => {
                                live.scan.apply_remote_snapshot(&read.key, snapshot, read.notes);
                            }
                            Err(error) => {
                                let message = read_error_text(error);
                                live.scan.notes.extend(read.notes);
                                live.scan.fail_remote(&read.key, message.clone());
                                this.notice = Some(message);
                            }
                        }
                    }
                }
                this.sync_discovery_sidebar(None, cx);
                cx.notify();
            });
        }));
    }

    /// An explicit later-box assignment reads only that connection. Selecting the
    /// same full binding again joins its grey report into the existing readable node
    /// and reuses that snapshot. No candidate list or automatic peer matching is used.
    fn bind_remote(&mut self, key: &str, connection: &str, cx: &mut Context<Self>) {
        let Some(target) = self.targets.iter().find(|target| target.connection_id == connection).cloned() else {
            return;
        };
        let binding = NodeId { connection_id: target.connection_id.clone(), database: target.database.clone() };
        let mut joined = false;
        let mut join_conflict = false;
        {
            let Some(live) = self.live.as_mut() else {
                return;
            };
            if live.scan.node(key).and_then(|node| node.binding.as_ref()) == Some(&binding) {
                return;
            }
            if live.scan.join_bound_box(key, &binding).is_some() {
                joined = true;
                if live.assignment.as_deref() == Some(key) {
                    live.assignment = None;
                }
                live.remote_selects.remove(key);
            } else if live.scan.nodes.iter().any(|node| node.key != key && node.binding.as_ref() == Some(&binding)) {
                join_conflict = true;
            }
        }
        if joined {
            self.notice = None;
            self.sync_discovery_sidebar(None, cx);
            cx.notify();
            return;
        }
        if join_conflict {
            self.notice = Some(t!("replication.discovery_join_unavailable").into_owned());
            cx.notify();
            return;
        }
        let allowed = self.live.as_ref().is_some_and(|live| {
            live.scan.node(key).is_some()
                && !live.scan.nodes.iter().any(|node| {
                    node.key != key
                        && node.binding.as_ref().is_some_and(|id| id.connection_id.as_str() == binding.connection_id.as_str())
                })
        });
        if !allowed {
            self.notice = Some(t!("replication.discovery_join_unavailable").into_owned());
            cx.notify();
            return;
        }
        let changed = self.live.as_mut().is_some_and(|live| {
            let changed = live.scan.bind(key, binding, target.name);
            if changed {
                live.assignment = Some(key.to_string());
            }
            changed
        });
        if changed {
            self.notice = None;
            self.sync_discovery_sidebar(None, cx);
            cx.notify();
            self.read_assigned_inner(cx);
        }
    }

    /// Drives the assignment path for focused read and reconnect tests.
    #[cfg(test)]
    pub(in crate::app) fn bind_remote_for_test(&mut self, key: &str, connection: &str, cx: &mut Context<Self>) {
        self.bind_remote(key, connection, cx);
    }

    pub(in crate::app) fn dismiss_discovery(&mut self, cx: &mut Context<Self>) {
        let return_to = self
            .live
            .as_ref()
            .and_then(|live| live.return_to.clone())
            .filter(|id| self.rows.iter().any(|row| &row.id == id))
            .or_else(|| self.rows.first().map(|row| row.id.clone()));
        self.clear_discovery();
        self.selected = return_to;
        self.sync_discovery_sidebar(self.selected.clone(), cx);
        self.notice = None;
        cx.notify();
    }

    /// Projects explicit bindings and automatically resolved display pairs. Synthetic
    /// remote keys are never inserted as saved connections or written to storage.
    pub(super) fn sync_discovery_sidebar(&mut self, select: Option<String>, cx: &mut Context<Self>) {
        let (cluster, flow) = if let Some(live) = &self.live {
            let topology = live.scan.sidebar_topology();
            let members: Vec<ClusterMember> = topology
                .body
                .nodes
                .iter()
                .map(|node| ClusterMember { connection_id: node.connection_id.clone(), database: node.database.clone() })
                .collect();
            let flow = super::clusters::discovery_replication_flow(&topology.body, &topology.link_names, &self.targets);
            (
                Some(SidebarCluster {
                    id: DISCOVERY_DRAFT_ID.to_string(),
                    name: live.scan.name.clone(),
                    members,
                    link_publications: Vec::new(),
                    temporary: true,
                }),
                Some((DISCOVERY_DRAFT_ID.to_string(), flow)),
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

    /// Creates or refreshes the real searchable Select of every reported remote box.
    /// Opening and filtering perform no I/O. Confirming reads a newly assigned box,
    /// or reuses the existing snapshot when the same full binding joins two boxes.
    pub(super) fn sync_remote_selects(&mut self, data: &DiagramData, window: &mut Window, cx: &mut Context<Self>) {
        let remotes: Vec<(String, Vec<ConnectionChoice>, Option<String>)> = {
            let Some(live) = &self.live else {
                return;
            };
            data.nodes
                .iter()
                .filter_map(|node| node.remote_key.clone())
                .map(|key| {
                    let bound: BTreeSet<(String, String)> = live
                        .scan
                        .nodes
                        .iter()
                        .filter(|node| node.key != key)
                        .filter_map(|node| {
                            node.binding
                                .as_ref()
                                .map(|id| (id.connection_id.clone(), id.database.clone()))
                        })
                        .collect();
                    let choices: Vec<ConnectionChoice> = self
                        .targets
                        .iter()
                        .map(|target| {
                            let assigned = bound.contains(&(target.connection_id.clone(), target.database.clone()));
                            ConnectionChoice::remote(target, assigned)
                        })
                        .collect();
                    let selected = live
                        .scan
                        .node(&key)
                        .and_then(|node| node.binding.as_ref())
                        .map(|id| id.connection_id.clone());
                    (key, choices, selected)
                })
                .collect()
        };
        let keys: BTreeSet<String> = remotes.iter().map(|(key, _, _)| key.clone()).collect();
        if let Some(live) = &mut self.live {
            live.remote_selects.retain(|key, _| keys.contains(key));
        }
        for (key, choices, selected) in remotes {
            let choice_signature: Vec<(String, bool)> = choices
                .iter()
                .map(|choice| (choice.connection_id.clone(), choice.assigned))
                .collect();
            if self.live.as_ref().is_some_and(|live| {
                live.remote_selects.get(&key).is_some_and(|remote| {
                    remote.choice_signature == choice_signature && remote.selected == selected
                })
            }) {
                continue;
            }
            let selected_for_state = selected.clone();
            let state = cx.new(|cx| {
                let mut state = SelectState::new(SearchableVec::new(choices), None, window, cx).searchable(true);
                if let Some(selected) = selected_for_state {
                    state.set_selected_value(&selected, window, cx);
                }
                state
            });
            let event_key = key.clone();
            let subscription = cx.subscribe(&state, move |this, _, event: &SelectEvent<SearchableVec<ConnectionChoice>>, cx| {
                if let SelectEvent::Confirm(Some(connection)) = event {
                    this.bind_remote(&event_key, connection, cx);
                }
            });
            if let Some(live) = &mut self.live {
                live.remote_selects.insert(
                    key,
                    RemoteSelect { state, choice_signature, selected, _subscription: subscription },
                );
            }
        }
    }

}
