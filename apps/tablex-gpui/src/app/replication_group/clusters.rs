//! Sidebar clusters project the existing engine_storage replication records into a
//! fixed-depth outgoing adjacency view. Member roots are unique; publication and peer
//! rows below them are references, not additional memberships. Stored directed pairs
//! supply the topology and health supplies subscription details. Uncertain relations
//! stay grey and can be assigned explicitly without changing a server.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use engine_storage::replication::GroupRecord;
use gpui::{Context, WeakEntity};
use gpui_component::input::{Input, InputState};
use gpui_component::menu::{PopupMenu, PopupMenuItem};

use super::checks::{node_health_of, read_error_text, subscription_ongoing, NodeHealth, PublicationHealth, SubscriptionHealth};
use super::groups::now;
use super::model::{body_json, normalize_link_names, GroupBody, LinkName, NodeId, NodeRef, Target, Topology};
use super::super::dashboard::{release, with_session, Cancel, Slot};
use super::super::navigator_ui::SidebarDrag;
use super::super::*;
use crate::navigator::{
    ClusterLinkOverride, ClusterMember, LoadRequest, NavigatorNodeId, ReplicationFlow, ReplicationObjects,
    ReplicationPublication, ReplicationPeer, SidebarCluster,
};

/// Optional app-owned presentation metadata. `body_json` preserves this unknown key
/// on later membership writes, and the engine ignores it when reading `GroupBody`.
const SIDEBAR_METADATA_KEY: &str = "x-tablex-sidebar";

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct SidebarMetadata {
    #[serde(default)]
    link_publications: Vec<ClusterLinkOverride>,
    #[serde(default)]
    link_names: Vec<LinkName>,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

fn sidebar_metadata(record: &GroupRecord) -> SidebarMetadata {
    serde_json::from_str::<serde_json::Value>(&record.body_json)
        .ok()
        .and_then(|value| value.get(SIDEBAR_METADATA_KEY).cloned())
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default()
}

/// The link names saved as app-owned presentation metadata.
pub(in crate::app) fn sidebar_link_names(record: &GroupRecord) -> Vec<LinkName> {
    normalize_link_names(sidebar_metadata(record).link_names)
}

/// Writes a group's body together with its explicit link names, preserving unknown
/// top-level and app-owned metadata already present in `previous`.
pub(in crate::app) fn body_json_with_link_names(
    previous: Option<&str>,
    body: &GroupBody,
    link_names: Vec<LinkName>,
) -> Result<String, String> {
    let encoded = body_json(previous, body);
    let mut object = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&encoded).map_err(|error| error.to_string())?;
    let mut metadata = object
        .get(SIDEBAR_METADATA_KEY)
        .cloned()
        .and_then(|value| serde_json::from_value::<SidebarMetadata>(value).ok())
        .unwrap_or_default();
    let names = normalize_link_names(link_names);
    let pairs = body.pairs();
    let same = |node: &NodeId, member: &ClusterMember| {
        node.connection_id == member.connection_id && node.database == member.database
    };
    metadata.link_publications.retain(|link| {
        pairs.iter().any(|pair| same(&pair.publisher, &link.publisher) && same(&pair.subscriber, &link.subscriber))
            && names.iter().any(|name| {
                same(&name.publisher, &link.publisher)
                    && same(&name.subscriber, &link.subscriber)
                    && name.subscription == link.subscription
            })
    });
    metadata.link_names = names;
    object.insert(
        SIDEBAR_METADATA_KEY.to_owned(),
        serde_json::to_value(metadata).map_err(|error| error.to_string())?,
    );
    Ok(serde_json::Value::Object(object).to_string())
}

/// The sidebar projection of the records this build can read. Unknown families and
/// body versions stay in the store but are not drawn as clusters.
fn sidebar_clusters(records: Vec<GroupRecord>) -> Vec<SidebarCluster> {
    records
        .into_iter()
        .filter_map(|record| {
            let link_publications = sidebar_metadata(&record).link_publications;
            let group = engine_replication::model::Group::from_record(record)?;
            Some(SidebarCluster {
                id: group.record.id,
                name: group.record.name,
                members: group
                    .body
                    .nodes
                    .into_iter()
                    .map(|node| ClusterMember {
                        connection_id: node.connection_id,
                        database: node.database,
                    })
                    .collect(),
                link_publications,
                temporary: false,
            })
        })
        .collect()
}

fn node_key(node: &NodeId) -> (String, String) {
    (node.connection_id.clone(), node.database.clone())
}

fn member_key(member: &ClusterMember) -> (String, String) {
    (member.connection_id.clone(), member.database.clone())
}

fn member_of(node: &NodeId) -> ClusterMember {
    ClusterMember {
        connection_id: node.connection_id.clone(),
        database: node.database.clone(),
    }
}

fn node_of(member: &ClusterMember) -> NodeId {
    NodeId {
        connection_id: member.connection_id.clone(),
        database: member.database.clone(),
    }
}

fn has_member(members: &[ClusterMember], wanted: &ClusterMember) -> bool {
    members.iter().any(|member| member == wanted)
}

#[derive(Debug, Clone)]
struct FlowRead {
    node: NodeId,
    health: Option<NodeHealth>,
}

impl AppRoot {
    /// Reloads the sidebar projection from the real app store.
    pub(in crate::app) fn reload_replication_clusters(&mut self, cx: &mut Context<Self>) {
        let db = self.replication_groups.db();
        self.reload_replication_clusters_from(&db, cx);
    }

    /// Reloads the sidebar projection from `db` (tests use an isolated store).
    pub(in crate::app) fn reload_replication_clusters_from(&mut self, db: &Path, cx: &mut Context<Self>) {
        match engine_storage::replication::list(db) {
            Ok(records) => self.navigator.set_clusters(sidebar_clusters(records)),
            Err(error) => {
                let message = format!("{}: {error}", t!("replication.groups_load_failed"));
                self.report_warning(crate::error_log::Area::Replication, None, &message);
                self.sidebar.notice = Some(message);
            }
        }
        self.navigator_ui.generation = self.navigator.generation();
        cx.notify();
    }

    /// Projects the in-memory discovery beside the saved clusters. The optional
    /// selection is applied after the row exists, so it can become the sidebar's
    /// current cluster without a second click.
    pub(in crate::app) fn set_temporary_replication_cluster(
        &mut self,
        cluster: Option<SidebarCluster>,
        select: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.navigator.set_temporary_cluster(cluster);
        if let Some(id) = select {
            self.navigator.select_visible(&NavigatorNodeId::cluster(&id), false, false);
        }
        self.navigator_ui.generation = self.navigator.generation();
        cx.notify();
    }

    pub(in crate::app) fn apply_temporary_replication_flow(&mut self, cluster: &str, flow: ReplicationFlow, cx: &mut Context<Self>) {
        self.navigator.apply_temporary_replication_flow(cluster, flow);
        self.navigator_ui.generation = self.navigator.generation();
        self.continue_replication_link_locate(cx);
        cx.notify();
    }

    pub(in crate::app) fn clear_temporary_replication_cluster(&mut self, cx: &mut Context<Self>) {
        self.set_temporary_replication_cluster(None, None, cx);
    }

    /// Opens the temporary discovery row without starting a saved-cluster health run.
    pub(in crate::app) fn open_replication_temporary(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.open_replication_groups(window, cx);
        if let Some(view) = &self.replication_groups.view {
            let selected = id.to_owned();
            view.update(cx, |view, cx| {
                view.selected = Some(selected);
                cx.notify();
            });
        }
    }

    /// Opens the central topology of one sidebar cluster, selects it, and refreshes
    /// its objects and health after the opening update ends.
    pub(in crate::app) fn open_replication_cluster(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.open_replication_cluster_inner(id, window, cx, true, false);
    }

    /// A double-click is preceded by its single-click expansion. Reuse that fresh run
    /// only on this path; menu and toolbar opens always check again.
    pub(in crate::app) fn open_replication_cluster_from_double_click(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.open_replication_cluster_inner(id, window, cx, true, true);
    }

    fn open_replication_cluster_inner(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>, refresh: bool, reuse_expansion: bool) {
        self.open_replication_groups(window, cx);
        self.clear_temporary_replication_cluster(cx);
        let mut expansion_checked = false;
        if let Some(view) = &self.replication_groups.view {
            let selected = id.to_owned();
            let expansion = id.to_owned();
            view.update(cx, |view, cx| {
                view.selected = Some(selected);
                view.clear_discovery();
                expansion_checked = refresh && reuse_expansion && view.expansion_check.as_deref() == Some(expansion.as_str());
                view.expansion_check = None;
                cx.notify();
            });
        }
        if refresh && !expansion_checked {
            let view = self.replication_groups.view.clone();
            cx.defer(move |cx| {
                if let Some(view) = view {
                    let _ = view.update(cx, |view, cx| view.check_when_idle(cx));
                }
            });
        }
    }

    /// Runs the same recorded health check as the central page after a sidebar branch
    /// expands, without opening the topology tab. Its completion refreshes pub/sub.
    pub(in crate::app) fn check_replication_cluster_expansion(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.reload_replication_clusters(cx);
        self.ensure_replication_groups_view(window, cx);
        self.clear_temporary_replication_cluster(cx);
        let view = self.replication_groups.view.clone();
        if let Some(view) = &view {
            let selected = id.to_owned();
            view.update(cx, |view, cx| {
                view.selected = Some(selected);
                view.clear_discovery();
                cx.notify();
            });
        }
        let expansion = id.to_owned();
        cx.defer(move |cx| {
            if let Some(view) = view {
                let _ = view.update(cx, |view, cx| {
                    view.check_when_idle(cx);
                    // Keep the marker through connection waits and the active run: an
                    // immediate open reuses it instead of queuing a duplicate check.
                    view.expansion_check = Some(expansion);
                });
            }
        });
    }

    /// Collapsing schedules nothing; it only forgets an unused expansion marker.
    pub(in crate::app) fn clear_replication_cluster_expansion(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(view) = &self.replication_groups.view {
            let id = id.to_owned();
            view.update(cx, |view, _| {
                if view.expansion_check.as_deref() == Some(id.as_str()) {
                    view.expansion_check = None;
                }
            });
        }
    }

    /// The reference a normal connection row contributes when dropped on a cluster.
    pub(in crate::app) fn replication_member_for(&self, connection: &str) -> Option<NodeRef> {
        self.replication_targets()
            .into_iter()
            .find(|target| target.connection_id == connection)
            .map(|target| NodeRef {
                connection_id: target.connection_id,
                database: target.database,
            })
    }

    fn after_cluster_write(&mut self, cx: &mut Context<Self>) {
        self.reload_replication_clusters(cx);
        if let Some(view) = &self.replication_groups.view {
            view.update(cx, |view, cx| view.reload(cx));
        }
    }

    fn cluster_write_failed(&mut self, error: String, cx: &mut Context<Self>) {
        self.sidebar.notice = Some(error.clone());
        self.report_error(crate::error_log::Area::Replication, None, &error);
        cx.notify();
    }

    pub(in crate::app) fn create_replication_cluster(&mut self, name: &str, cx: &mut Context<Self>) -> Result<String, String> {
        let db = self.replication_groups.db();
        let result = create_cluster_record(&db, name, Vec::new());
        match &result {
            Ok(_) => self.after_cluster_write(cx),
            Err(error) => self.cluster_write_failed(error.clone(), cx),
        }
        result
    }

    pub(in crate::app) fn rename_replication_cluster(&mut self, id: &str, name: &str, cx: &mut Context<Self>) -> Result<(), String> {
        let db = self.replication_groups.db();
        let result = rename_cluster_record(&db, id, name);
        match &result {
            Ok(()) => self.after_cluster_write(cx),
            Err(error) => self.cluster_write_failed(error.clone(), cx),
        }
        result
    }

    pub(in crate::app) fn delete_replication_cluster(&mut self, id: &str, cx: &mut Context<Self>) -> Result<(), String> {
        let db = self.replication_groups.db();
        let result = engine_storage::replication::delete(&db, id).map_err(|error| error.to_string());
        if let Err(error) = &result {
            self.cluster_write_failed(error.clone(), cx);
            return result;
        }
        // A deleted group must not leave a scheduled health run pointing at it.
        let remaining = HashMap::from([(id.to_owned(), Vec::new())]);
        let tasks_db = self.tasks_db();
        let task_result = self.cleanup_replication_tasks(&remaining, &tasks_db, cx);
        self.after_cluster_write(cx);
        self.tasks_changed(cx);
        result?;
        task_result
    }

    /// Removes deleted connections from every readable cluster and makes their monitor
    /// tasks follow the remaining membership. Empty clusters stay as named, editable
    /// groups; their monitor tasks are removed (after cancellation when running).
    pub(in crate::app) fn cleanup_deleted_replication_connections(
        &mut self,
        deleted: &HashSet<String>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if deleted.is_empty() {
            return Ok(());
        }
        let db = self.replication_groups.db();
        let cleanup = cleanup_deleted_connection_records(&db, deleted)?;
        let tasks_db = self.tasks_db();
        let task_result = self.cleanup_replication_tasks(&cleanup.remaining, &tasks_db, cx);
        // Reload even when a task write failed after the group write succeeded.
        if cleanup.changed {
            self.after_cluster_write(cx);
        }
        let targets = self.replication_targets();
        let view = self.replication_groups.view.clone();
        if let Some(view) = view {
            let resume = view.update(cx, |view, cx| view.connections_deleted(deleted, targets, cx));
            if resume.health || resume.discovery.is_some() || resume.sidebar {
                cx.defer(move |cx| {
                    let _ = view.update(cx, |view, cx| {
                        if resume.sidebar {
                            let selected = view.selected.clone();
                            view.sync_discovery_sidebar(selected, cx);
                        }
                        if resume.health {
                            view.check_now(cx);
                        }
                        if let Some(action) = resume.discovery {
                            view.resume_discovery(action, cx);
                        }
                    });
                });
            }
        }
        if !cleanup.remaining.is_empty() {
            self.tasks_changed(cx);
        }
        task_result
    }

    fn cleanup_replication_tasks(
        &mut self,
        remaining: &HashMap<String, Vec<String>>,
        db: &Path,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        for mut task in engine_storage::tasks::list(db).map_err(|error| error.to_string())? {
            let Some(group_id) = replication_health_group(&task) else {
                continue;
            };
            let Some(members) = remaining.get(&group_id) else {
                continue;
            };
            if members.is_empty() {
                if self.tasks.running.contains_key(&task.id) {
                    if task.enabled {
                        task.enabled = false;
                        task.updated_at = now();
                        engine_storage::tasks::save(db, &task).map_err(|error| error.to_string())?;
                    }
                    self.tasks.restart_when_finished.remove(&task.id);
                    self.tasks.delete_when_finished.insert(task.id.clone());
                    self.cancel_task(&task.id, cx);
                } else {
                    engine_storage::tasks::delete(db, &task.id).map_err(|error| error.to_string())?;
                }
            } else {
                if !members.contains(&task.connection_id) {
                    task.connection_id = members[0].clone();
                    task.updated_at = now();
                    engine_storage::tasks::save(db, &task).map_err(|error| error.to_string())?;
                }
                if self.tasks.running.contains_key(&task.id) {
                    // The active run captured the old group body. Finish it as
                    // cancelled, then start the saved task from the cleaned body.
                    self.tasks.restart_when_finished.insert(task.id.clone());
                    self.cancel_task(&task.id, cx);
                }
            }
        }
        Ok(())
    }

    pub(in crate::app) fn add_replication_cluster_member(&mut self, id: &str, member: NodeRef, cx: &mut Context<Self>) -> Result<(), String> {
        let db = self.replication_groups.db();
        let result = add_cluster_member_record(&db, id, member);
        match &result {
            Ok(()) => self.after_cluster_write(cx),
            Err(error) => self.cluster_write_failed(error.clone(), cx),
        }
        result
    }

    pub(in crate::app) fn remove_replication_cluster_member(
        &mut self,
        id: &str,
        connection: &str,
        database: &str,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let db = self.replication_groups.db();
        let result = remove_cluster_member_record(&db, id, connection, database);
        match &result {
            Ok(()) => self.after_cluster_write(cx),
            Err(error) => self.cluster_write_failed(error.clone(), cx),
        }
        result
    }

    /// Handles drops whose source or target belongs to a replication cluster.
    /// Publication and link references never become membership rows.
    pub(in crate::app) fn drop_replication_cluster_drag(&mut self, drag: &SidebarDrag, target: &NavigatorNodeId, cx: &mut Context<Self>) -> bool {
        let target_cluster = match target {
            NavigatorNodeId::Cluster { id } => Some(id.clone()),
            NavigatorNodeId::ClusterConnection { cluster, .. } => Some(cluster.clone()),
            NavigatorNodeId::ClusterPublication { .. } | NavigatorNodeId::ClusterLink { .. } => {
                self.cluster_write_failed(t!("replication.drag_cluster_target").into_owned(), cx);
                return true;
            }
            _ => None,
        };
        let nodes: Vec<NavigatorNodeId> = drag
            .ids
            .as_deref()
            .map(|ids| ids.to_vec())
            .unwrap_or_else(|| vec![drag.id.clone()]);
        let from_cluster = nodes
            .iter()
            .any(|node| matches!(node, NavigatorNodeId::ClusterConnection { .. }));
        let Some(target_cluster) = target_cluster else {
            if from_cluster {
                self.cluster_write_failed(t!("replication.drag_cluster_target").into_owned(), cx);
                return true;
            }
            return false;
        };
        let db = self.replication_groups.db();
        let mut result: Result<(), String> = Ok(());
        for node in nodes {
            let (source, member) = match node {
                NavigatorNodeId::Connection { connection } => (None, self.replication_member_for(&connection)),
                NavigatorNodeId::ClusterConnection {
                    cluster,
                    connection,
                    database,
                } => (
                    Some(cluster),
                    Some(NodeRef {
                        connection_id: connection,
                        database,
                    }),
                ),
                _ => {
                    result = Err(t!("replication.drag_connection_only").into_owned());
                    break;
                }
            };
            let Some(member) = member else {
                result = Err(t!("replication.not_supported").into_owned());
                break;
            };
            if source.as_deref() == Some(target_cluster.as_str()) {
                continue;
            }
            if let Err(error) = add_cluster_member_record(&db, &target_cluster, member.clone()) {
                result = Err(error);
                break;
            }
            if let Some(source) = source {
                if let Err(error) = remove_cluster_member_record(&db, &source, &member.connection_id, &member.database) {
                    result = Err(error);
                    break;
                }
            }
        }
        match result {
            Ok(()) => self.after_cluster_write(cx),
            Err(error) => self.cluster_write_failed(error, cx),
        }
        true
    }

    /// Reads health for every explicit member and projects the stored pairs. A refresh
    /// never rewrites topology or subscription names.
    pub(in crate::app) fn dispatch_replication_load(&mut self, request: LoadRequest, cx: &mut Context<Self>) {
        let LoadRequest::Replication { cluster, .. } = &request else {
            return;
        };
        let cluster = cluster.clone();
        let Some(generation) = self.navigator.load_generation(&request) else {
            return;
        };
        let Some(projected) = self.navigator.cluster(&cluster).cloned() else {
            return;
        };
        let db = self.replication_groups.db();
        let (body, names) = match cluster_record(&db, &cluster) {
            Ok((record, body)) => (body, sidebar_link_names(&record)),
            Err(error) => {
                self.cluster_write_failed(error, cx);
                return;
            }
        };
        let targets = self.replication_targets();
        let overrides = projected.link_publications.clone();
        let members = projected.members.clone();
        let mut sources = Vec::new();
        let mut notes: Vec<(NodeId, String)> = Vec::new();
        for member in &members {
            let node = node_of(member);
            let Some(target) = targets
                .iter()
                .find(|target| target.connection_id == node.connection_id && target.database == node.database)
                .cloned()
            else {
                notes.push((node.clone(), t!("replication.cluster_member_unavailable").into_owned()));
                continue;
            };
            let source = self.dashboard_source(&node.connection_id);
            sources.push((target, source));
        }
        self.watch_load(&request, generation, cx);
        let task = cx.background_executor().spawn(async move {
            smol::unblock(move || {
                let mut reads = Vec::new();
                for (target, source) in sources {
                    let node = NodeId {
                        connection_id: target.connection_id.clone(),
                        database: target.database.clone(),
                    };
                    let mut slot = Slot::default();
                    let result = with_session(&slot, source, &Cancel::default(), |live| {
                        let (session, _) = live.session();
                        node_health_of(session, &node.database)
                    });
                    release(&mut slot);
                    match result {
                        Ok(health) => {
                            for note in &health.notes {
                                notes.push((node.clone(), note.clone()));
                            }
                            reads.push(FlowRead { node, health: Some(health) });
                        }
                        Err(error) => notes.push((node, read_error_text(error))),
                    }
                }
                replication_flow(&members, &targets, &body, &names, &overrides, reads, notes)
            })
            .await
        });
        cx.spawn(async move |this, cx| {
            let flow = task.await;
            let _ = this.update(cx, |this, cx| {
                this.apply_navigator_load(&request, generation, Ok(Vec::new()), cx);
                this.navigator.apply_replication_flow(&request, generation, flow);
                this.navigator_ui.generation = this.navigator.generation();
                this.continue_replication_link_locate(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Saves a user-confirmed sidebar grouping and refreshes the scanned cluster.
    /// The optional connections allow correcting a variant prefill as well as the
    /// publication. This writes presentation metadata only, never server configuration.
    /// Refreshing the whole projection also handles known nested links and publisher
    /// changes that move a row to another root or require a different publication.
    pub(in crate::app) fn assign_replication_link(
        &mut self,
        link: &NavigatorNodeId,
        publication: &str,
        publisher: Option<ClusterMember>,
        subscriber: Option<ClusterMember>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let NavigatorNodeId::ClusterLink {
            cluster,
            root_connection,
            root_database,
            connection,
            database,
            link_id,
            ..
        } = link
        else {
            return Err(t!("replication.cluster_not_found").into_owned());
        };
        let publisher = publisher.unwrap_or_else(|| ClusterMember {
            connection_id: root_connection.clone(),
            database: root_database.clone(),
        });
        let subscriber = subscriber.unwrap_or_else(|| ClusterMember {
            connection_id: connection.clone(),
            database: database.clone(),
        });
        let assignment = ClusterLinkOverride {
            publisher,
            subscriber,
            subscription: link_id.clone(),
            publication: publication.to_owned(),
        };
        let db = self.replication_groups.db();
        let (record, body) = cluster_record(&db, cluster)?;
        let pairs = body.pairs();
        let same = |node: &NodeId, member: &ClusterMember| {
            node.connection_id == member.connection_id && node.database == member.database
        };
        let pair_exists = pairs.iter().any(|pair| {
            same(&pair.publisher, &assignment.publisher) && same(&pair.subscriber, &assignment.subscriber)
        });
        let name_exists = sidebar_link_names(&record).iter().any(|name| {
            same(&name.publisher, &assignment.publisher)
                && same(&name.subscriber, &assignment.subscriber)
                && name.subscription == assignment.subscription
        });
        if !pair_exists || !name_exists {
            return Err(t!("replication.link_assignment_missing").into_owned());
        }
        let result = assign_link_publication_record(&db, cluster, assignment);
        match &result {
            Ok(()) => {
                let root = NavigatorNodeId::cluster_member(cluster, root_connection, root_database);
                self.after_cluster_write(cx);
                if let Some(request) = self.navigator.reload_children(&root) {
                    self.navigator_ui.generation = self.navigator.generation();
                    self.ensure_connected_then_load(request, cx);
                }
                self.sidebar.notice = Some(t!("replication.link_assigned").into_owned());
                cx.notify();
            }
            Err(error) => self.cluster_write_failed(error.clone(), cx),
        }
        result
    }
}

impl AppRoot {
    pub(in crate::app) fn open_create_replication_cluster_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_cluster_name_dialog(None, window, cx);
    }

    pub(in crate::app) fn open_rename_replication_cluster_dialog(&mut self, id: &str, current: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.open_cluster_name_dialog(Some((id.to_owned(), current.to_owned())), window, cx);
    }

    fn open_cluster_name_dialog(&mut self, flow: Option<(String, String)>, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(t!("replication.group_name_placeholder")));
        if let Some((_, current)) = &flow {
            input.update(cx, |state, cx| state.set_value(current, window, cx));
        }
        let root = cx.entity().downgrade();
        let title = if flow.is_some() {
            t!("replication.rename_cluster")
        } else {
            t!("replication.new_cluster")
        };
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let root = root.clone();
            let flow = flow.clone();
            let input = input.clone();
            dialog
                .title(title.clone())
                .child(Input::new(&input))
                .button_props(gpui_component::dialog::DialogButtonProps::default().ok_text(t!("replication.cluster_save")))
                .confirm()
                .on_ok(move |_, _, cx| {
                    let name = input.read(cx).value().to_string();
                    let _ = root.update(cx, |this, cx| match &flow {
                        Some((id, _)) => this.rename_replication_cluster(id, &name, cx),
                        None => this.create_replication_cluster(&name, cx).map(|_| ()),
                    });
                    true
                })
        });
    }

    pub(in crate::app) fn confirm_delete_replication_cluster(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(name) = self.navigator.cluster(id).map(|cluster| cluster.name.clone()) else {
            return;
        };
        let root = cx.entity().downgrade();
        let id = id.to_owned();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let root = root.clone();
            let id = id.clone();
            dialog
                .title(t!("replication.group_delete"))
                .child(t!("replication.group_delete_confirm", name = name).into_owned())
                .button_props(gpui_component::dialog::DialogButtonProps::default().ok_text(t!("replication.group_delete")))
                .confirm()
                .on_ok(move |_, _, cx| root.update(cx, |this, cx| this.delete_replication_cluster(&id, cx).is_ok()).unwrap_or(false))
        });
    }

    pub(in crate::app) fn check_replication_cluster(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.open_replication_cluster_inner(id, window, cx, false, false);
        let view = self.replication_groups.view.clone();
        cx.defer(move |cx| {
            if let Some(view) = view {
                let _ = view.update(cx, |view, cx| view.check_when_idle(cx));
            }
        });
    }

    pub(in crate::app) fn monitor_replication_cluster(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.open_replication_cluster(id, window, cx);
        let view = self.replication_groups.view.clone();
        cx.defer(move |cx| {
            if let Some(view) = view {
                let _ = view.update(cx, |view, cx| view.monitor_selected(cx));
            }
        });
    }

    /// Reloads the central map and sidebar after a scheduled health task records its
    /// run. The view update is deferred so completion cannot re-enter a view that is
    /// already updating; partial failed runs reload exactly like successful ones.
    pub(in crate::app) fn replication_health_task_finished(&mut self, cluster: &str, cx: &mut Context<Self>) {
        let db = self.replication_groups.db();
        self.reload_replication_clusters_from(&db, cx);
        let view = self.replication_groups.view.clone();
        if let Some(view) = view {
            cx.defer(move |cx| {
                let _ = view.update(cx, |view, cx| view.reload(cx));
            });
        }
        self.refresh_replication_cluster(cluster, cx);
    }

    /// Refreshes every member's outgoing objects without expanding the sidebar.
    /// The central Check now path calls this after all member connections are open.
    pub(in crate::app) fn refresh_replication_cluster(&mut self, cluster: &str, cx: &mut Context<Self>) {
        let Some(request) = self.navigator.refresh_replication_cluster(cluster) else {
            return;
        };
        self.navigator_ui.generation = self.navigator.generation();
        self.dispatch_replication_load(request, cx);
    }

    pub(in crate::app) fn refresh_replication_member(&mut self, cluster: &str, connection: &str, database: &str, cx: &mut Context<Self>) {
        let id = NavigatorNodeId::cluster_member(cluster, connection, database);
        if let Some(row) = self.navigator.visible_rows().into_iter().find(|row| row.id == id) {
            if let Some(request) = self.navigator.reload_children(&id) {
                self.navigator_ui.generation = self.navigator.generation();
                self.ensure_connected_then_load(request, cx);
            } else {
                self.refresh_connection(&row, cx);
            }
        }
    }
}

fn publication_detail(publication: &PublicationHealth) -> String {
    if publication.all_tables {
        t!("replication.publication_all_tables").into_owned()
    } else {
        t!("replication.publication_tables", count = publication.tables.unwrap_or(0)).into_owned()
    }
}

fn ensure_publication(objects: &mut ReplicationObjects, name: &str, detail: String) {
    if let Some(existing) = objects.publications.iter_mut().find(|publication| publication.name == name) {
        if existing.detail.is_empty() {
            existing.detail = detail;
        }
        return;
    }
    objects.publications.push(ReplicationPublication {
        name: name.to_owned(),
        detail,
        peers: Vec::new(),
    });
}

fn subscription_parts(health: Option<&SubscriptionHealth>, assigned: bool, unknown: bool) -> String {
    let mut parts = Vec::new();
    if let Some(health) = health {
        parts.push(if health.enabled {
            t!("replication.enabled").into_owned()
        } else {
            t!("replication.disabled").into_owned()
        });
        parts.push(t!("replication.origin", origin = health.origin.as_str()).into_owned());
        parts.push(if subscription_ongoing(health) {
            t!("replication.status_ongoing").into_owned()
        } else {
            t!("replication.status_unused").into_owned()
        });
        if let Some(slot) = &health.slot {
            parts.push(t!("replication.slot", name = slot.as_str()).into_owned());
        }
    }
    if assigned {
        parts.push(t!("replication.assigned_sidebar").into_owned());
    }
    if unknown {
        parts.push(t!("replication.unknown_publication_relation").into_owned());
    }
    parts.join(" · ")
}

fn make_peer(
    subscriber: &ClusterMember,
    subscription: &str,
    health: Option<&SubscriptionHealth>,
    targets: &[Target],
    assigned: bool,
    unknown: bool,
    suggested_publication: Option<String>,
) -> ReplicationPeer {
    let name = targets
        .iter()
        .find(|target| target.connection_id == subscriber.connection_id && target.database == subscriber.database)
        .map(|target| target.name.as_str())
        .unwrap_or(&subscriber.connection_id);
    let label = if subscription.is_empty() {
        name.to_owned()
    } else {
        format!("{name} · {subscription}")
    };
    ReplicationPeer {
        connection_id: subscriber.connection_id.clone(),
        database: subscriber.database.clone(),
        link_id: subscription.to_owned(),
        label,
        detail: subscription_parts(health, assigned, unknown),
        suggested_publication,
        unknown_relation: unknown,
    }
}

/// Builds sidebar rows only from the stored body, explicit names, and health reads.
/// Undeclared health subscriptions never become topology edges.
fn replication_flow(
    members: &[ClusterMember],
    targets: &[Target],
    body: &GroupBody,
    names: &[LinkName],
    overrides: &[ClusterLinkOverride],
    reads: Vec<FlowRead>,
    notes: Vec<(NodeId, String)>,
) -> ReplicationFlow {
    let pairs = body.pairs();
    let mut flow: ReplicationFlow = members
        .iter()
        .map(|member| (member_key(member), ReplicationObjects::default()))
        .collect();
    for (node, note) in notes {
        if let Some(objects) = flow.get_mut(&node_key(&node)) {
            objects.notes.push(note);
        }
    }
    for read in &reads {
        let Some(health) = read.health.as_ref() else {
            continue;
        };
        if let Some(objects) = flow.get_mut(&node_key(&read.node)) {
            for publication in &health.publications {
                ensure_publication(objects, &publication.name, publication_detail(publication));
            }
        }
    }
    for pair in &pairs {
        let publisher = member_of(&pair.publisher);
        let subscriber = member_of(&pair.subscriber);
        if !has_member(members, &publisher) || !has_member(members, &subscriber) {
            continue;
        }
        let mut subscriptions: Vec<String> = names
            .iter()
            .filter(|name| name.publisher == pair.publisher && name.subscriber == pair.subscriber)
            .map(|name| name.subscription.clone())
            .collect();
        if subscriptions.is_empty() {
            subscriptions.push(String::new());
        }
        for subscription in subscriptions {
            let health_subscription = if subscription.is_empty() {
                None
            } else {
                reads
                    .iter()
                    .find(|read| read.node == pair.subscriber)
                    .and_then(|read| read.health.as_ref())
                    .and_then(|health| health.subscriptions.iter().find(|candidate| candidate.name == subscription))
            };
            let assignment = overrides.iter().rev().find(|candidate| {
                candidate.publisher == publisher && candidate.subscriber == subscriber && candidate.subscription == subscription
            });
            let publisher_health = reads
                .iter()
                .find(|read| read.node == pair.publisher)
                .and_then(|read| read.health.as_ref());
            let publisher_publications: Vec<String> = publisher_health
                .map(|health| health.publications.iter().map(|publication| publication.name.clone()).collect())
                .unwrap_or_default();
            let reported = health_subscription
                .map(|subscription| subscription.publications.clone())
                .unwrap_or_default();
            let (publication_names, assigned) = if let Some(assignment) = assignment {
                (vec![assignment.publication.clone()], true)
            } else {
                let confirmed = reported
                    .iter()
                    .filter(|name| publisher_publications.contains(name))
                    .cloned()
                    .collect::<Vec<_>>();
                (confirmed, false)
            };
            if publication_names.is_empty() {
                let suggestion = reported.first().cloned().or_else(|| {
                    (publisher_publications.len() == 1).then(|| publisher_publications[0].clone())
                });
                if let Some(objects) = flow.get_mut(&member_key(&publisher)) {
                    objects.peers.push(make_peer(
                        &subscriber,
                        &subscription,
                        health_subscription,
                        targets,
                        false,
                        true,
                        suggestion,
                    ));
                }
                continue;
            }
            for publication in publication_names {
                let detail = publisher_health
                    .and_then(|health| health.publications.iter().find(|candidate| candidate.name == publication))
                    .map(publication_detail)
                    .unwrap_or_default();
                if let Some(objects) = flow.get_mut(&member_key(&publisher)) {
                    ensure_publication(objects, &publication, detail);
                    let publication_row = objects
                        .publications
                        .iter_mut()
                        .find(|candidate| candidate.name == publication)
                        .expect("the publication was inserted");
                    publication_row.peers.push(make_peer(
                        &subscriber,
                        &subscription,
                        health_subscription,
                        targets,
                        assigned,
                        false,
                        None,
                    ));
                }
            }
        }
    }
    for objects in flow.values_mut() {
        objects.publications.sort_by(|a, b| a.name.cmp(&b.name));
        for publication in &mut objects.publications {
            publication.peers.sort_by(|a, b| a.label.cmp(&b.label).then(a.link_id.cmp(&b.link_id)));
            publication.peers.dedup_by(|a, b| {
                a.connection_id == b.connection_id && a.database == b.database && a.link_id == b.link_id
            });
        }
        objects.peers.sort_by(|a, b| a.label.cmp(&b.label).then(a.link_id.cmp(&b.link_id)));
        objects.peers.dedup_by(|a, b| {
            a.connection_id == b.connection_id && a.database == b.database && a.link_id == b.link_id
        });
        objects.notes.sort();
        objects.notes.dedup();
    }
    flow
}

/// Projects the explicit discovery topology without health reads. Its rows come
/// only from resolved pairs and names; unresolved publication relations stay grey.
pub(in crate::app) fn discovery_replication_flow(body: &GroupBody, names: &[LinkName], targets: &[Target]) -> ReplicationFlow {
    let members: Vec<ClusterMember> = body
        .nodes
        .iter()
        .map(|node| ClusterMember {
            connection_id: node.connection_id.clone(),
            database: node.database.clone(),
        })
        .collect();
    replication_flow(&members, targets, body, names, &[], Vec::new(), Vec::new())
}

/// Replaces the metadata extension without touching the engine's group body.
fn write_sidebar_metadata(record: &mut GroupRecord, metadata: &SidebarMetadata) -> Result<(), String> {
    let mut body = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&record.body_json)
        .map_err(|error| error.to_string())?;
    body.insert(
        SIDEBAR_METADATA_KEY.to_owned(),
        serde_json::to_value(metadata).map_err(|error| error.to_string())?,
    );
    record.body_json = serde_json::Value::Object(body).to_string();
    record.updated_at = now();
    Ok(())
}

/// Test helper for explicit link-name metadata. Unchanged names do not rewrite the
/// record or advance its modification time.
#[cfg(test)]
pub(in crate::app) fn record_link_names(db: &Path, cluster: &str, link_names: Vec<LinkName>) -> Result<(), String> {
    let link_names = normalize_link_names(link_names);
    let mut record = engine_storage::replication::get(db, cluster)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| t!("replication.cluster_not_found").into_owned())?;
    let mut metadata = sidebar_metadata(&record);
    if normalize_link_names(metadata.link_names.clone()) == link_names {
        return Ok(());
    }
    metadata.link_names = link_names;
    write_sidebar_metadata(&mut record, &metadata)?;
    engine_storage::replication::save(db, &record).map_err(|error| error.to_string())
}

/// Stores one explicit sidebar assignment in the preserved extension key. Later
/// assignments for the same displayed endpoints and subscription replace older ones.
pub(in crate::app) fn assign_link_publication_record(
    db: &Path,
    cluster: &str,
    assignment: ClusterLinkOverride,
) -> Result<(), String> {
    if assignment.publication.trim().is_empty() || assignment.subscription.trim().is_empty() {
        return Err(t!("replication.save_needs_name").into_owned());
    }
    let mut record = engine_storage::replication::get(db, cluster)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| t!("replication.cluster_not_found").into_owned())?;
    let mut metadata = sidebar_metadata(&record);
    metadata.link_publications.retain(|existing| {
        existing.publisher != assignment.publisher
            || existing.subscriber != assignment.subscriber
            || existing.subscription != assignment.subscription
    });
    metadata.link_publications.push(assignment);
    write_sidebar_metadata(&mut record, &metadata)?;
    engine_storage::replication::save(db, &record).map_err(|error| error.to_string())
}

/// A publication or outgoing peer reference. Assignment menus are prefilled with the
/// current best guess and always allow another publication or connection variant.
pub(in crate::app) fn build_cluster_link_menu(
    menu: PopupMenu,
    root: WeakEntity<AppRoot>,
    link: NavigatorNodeId,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let NavigatorNodeId::ClusterLink {
        cluster,
        root_connection,
        root_database,
        publication,
        connection,
        database,
        ..
    } = &link
    else {
        return menu;
    };
    let (members, publications, suggestion, connected) = root
        .read_with(cx, |this, _| {
            let members = this.navigator.cluster(cluster).map(|cluster| cluster.members.clone()).unwrap_or_default();
            let publications = this
                .navigator
                .cluster_publication_names(cluster, root_connection, root_database);
            let suggestion = publication
                .clone()
                .or_else(|| this.navigator.replication_link_suggestion(&link).map(str::to_owned));
            let connected = this.sessions.is_connected(connection);
            (members, publications, suggestion, connected)
        })
        .unwrap_or_default();
    let (open_root, open_connection) = (root.clone(), connection.clone());
    let menu = menu
        .item(cluster_menu_item(t!("sidebar.open"), "cluster-link-open").on_click(move |_, _, app| {
            let _ = open_root.update(app, |this, cx| this.open_connection_target(&open_connection, cx));
        }))
        .item(cluster_menu_item(t!("menu.connect"), "cluster-link-connect").disabled(connected).on_click({
            let root = root.clone();
            let connection = connection.clone();
            move |_, _, app| {
                let _ = root.update(app, |this, cx| this.ensure_connected(connection.clone(), None, cx));
            }
        }));
    let publication_root = root.clone();
    let publication_link = link.clone();
    let publication_suggestion = suggestion.clone();
    let menu = menu.submenu(t!("replication.assign_publication"), window, cx, move |mut submenu, _, _| {
        for name in &publications {
            let label = if publication_suggestion.as_deref() == Some(name.as_str()) {
                format!("● {name}")
            } else {
                name.clone()
            };
            let selector = format!("cluster-link-publication-{name}");
            let root = publication_root.clone();
            let link = publication_link.clone();
            let name = name.clone();
            submenu = submenu.item(cluster_menu_item_owned(label, selector).on_click(move |_, _, app| {
                let _ = root.update(app, |this, cx| this.assign_replication_link(&link, &name, None, None, cx));
            }));
        }
        if publications.is_empty() {
            submenu = submenu.item(PopupMenuItem::new(t!("replication.no_publication_available")).disabled(true));
        }
        submenu
    });
    // Connection menus use the current publication as the prefill. An uncertain link
    // must first have a publication suggestion or an explicit publication assignment.
    let root_database = root_database.clone();
    let database = database.clone();
    let mut menu = menu;
    for publisher in [true, false] {
        let connection_root = root.clone();
        let connection_link = link.clone();
        let connection_members = members.clone();
        let connection_publication = suggestion.clone();
        let loop_root_database = root_database.clone();
        let loop_database = database.clone();
        let current = if publisher { root_connection.clone() } else { connection.clone() };
        let title = if publisher {
            t!("replication.publisher_connection")
        } else {
            t!("replication.subscriber_connection")
        };
        menu = menu.submenu(title, window, cx, move |mut submenu, _, _| {
            let Some(publication) = connection_publication.clone() else {
                return submenu.item(PopupMenuItem::new(t!("replication.no_publication_available")).disabled(true));
            };
            for member in &connection_members {
                let selected = member.connection_id == current && member.database == if publisher { loop_root_database.clone() } else { loop_database.clone() };
                let label = if selected {
                    format!("● {} · {}", member.connection_id, member.database)
                } else {
                    format!("{} · {}", member.connection_id, member.database)
                };
                let selector = format!(
                    "cluster-link-{}-{}-{}",
                    if publisher { "publisher" } else { "subscriber" },
                    member.connection_id,
                    member.database
                );
                let root = connection_root.clone();
                let link = connection_link.clone();
                let member = member.clone();
                let publication = publication.clone();
                submenu = submenu.item(cluster_menu_item_owned(label, selector).on_click(move |_, _, app| {
                    let _ = root.update(app, |this, cx| {
                        if publisher {
                            this.assign_replication_link(&link, &publication, Some(member.clone()), None, cx)
                        } else {
                            this.assign_replication_link(&link, &publication, None, Some(member.clone()), cx)
                        }
                    });
                }));
            }
            submenu
        });
    }
    menu
}

fn cluster_menu_item_owned(label: impl ToString, selector: String) -> PopupMenuItem {
    let label = gpui::SharedString::from(label.to_string());
    PopupMenuItem::element(move |_, _| {
        let selector = selector.clone();
        let debug_selector = selector.clone();
        div()
            .id(selector)
            .debug_selector(move || debug_selector.clone())
            .child(label.clone())
    })
}

fn cluster_record(db: &Path, id: &str) -> Result<(GroupRecord, GroupBody), String> {
    let record = engine_storage::replication::get(db, id)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| t!("replication.cluster_not_found").into_owned())?;
    let group = engine_replication::model::Group::from_record(record.clone())
        .ok_or_else(|| t!("replication.cluster_not_found").into_owned())?;
    Ok((record, group.body))
}

#[derive(Default)]
struct ConnectionCleanup {
    changed: bool,
    /// Group id -> the connection ids still in its body, for membership changes only.
    remaining: HashMap<String, Vec<String>>,
}

/// Removes every reference to deleted connections without rewriting group bodies this
/// build cannot read. The named group itself stays, even when its last member leaves.
fn cleanup_deleted_connection_records(db: &Path, deleted: &HashSet<String>) -> Result<ConnectionCleanup, String> {
    let mut cleanup = ConnectionCleanup::default();
    for mut record in engine_storage::replication::list(db).map_err(|error| error.to_string())? {
        let Some(group) = engine_replication::model::Group::from_record(record.clone()) else {
            continue;
        };
        let mut body = group.body;
        let nodes_before = body.nodes.len();
        let pairs_before = body.pairs.len();
        body.nodes.retain(|node| !deleted.contains(&node.connection_id));
        body.pairs.retain(|pair| {
            !deleted.contains(&pair.publisher.connection_id) && !deleted.contains(&pair.subscriber.connection_id)
        });
        let membership_changed = body.nodes.len() != nodes_before;
        let pairs_changed = body.pairs.len() != pairs_before;

        let mut metadata = sidebar_metadata(&record);
        let publications_before = metadata.link_publications.len();
        let names_before = metadata.link_names.len();
        metadata.link_publications.retain(|link| {
            !deleted.contains(&link.publisher.connection_id) && !deleted.contains(&link.subscriber.connection_id)
        });
        metadata.link_names.retain(|link| {
            !deleted.contains(&link.publisher.connection_id) && !deleted.contains(&link.subscriber.connection_id)
        });
        let metadata_changed = metadata.link_publications.len() != publications_before || metadata.link_names.len() != names_before;
        if !membership_changed && !pairs_changed && !metadata_changed {
            continue;
        }

        record.body_json = body_json(Some(&record.body_json), &body);
        if metadata_changed {
            let mut object = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&record.body_json)
                .map_err(|error| error.to_string())?;
            object.insert(
                SIDEBAR_METADATA_KEY.to_owned(),
                serde_json::to_value(metadata).map_err(|error| error.to_string())?,
            );
            record.body_json = serde_json::Value::Object(object).to_string();
        }
        record.updated_at = now();
        engine_storage::replication::save(db, &record).map_err(|error| error.to_string())?;
        cleanup.changed = true;
        if membership_changed {
            cleanup.remaining.insert(
                record.id.clone(),
                body.nodes.iter().map(|node| node.connection_id.clone()).collect(),
            );
        }
    }
    Ok(cleanup)
}

fn replication_health_group(task: &engine_storage::tasks::TaskRecord) -> Option<String> {
    if task.kind != crate::app::tasks::spec::TaskKind::ReplicationHealth.id() {
        return None;
    }
    serde_json::from_str::<serde_json::Value>(&task.settings_json)
        .ok()?
        .get("group_id")?
        .as_str()
        .map(str::to_owned)
}

fn write_cluster_body(db: &Path, mut record: GroupRecord, body: &GroupBody) -> Result<(), String> {
    record.body_json = body_json(Some(&record.body_json), body);
    record.updated_at = now();
    engine_storage::replication::save(db, &record).map_err(|error| error.to_string())
}

/// Creates an empty custom-topology cluster. Membership is added by drops or the
/// cluster menu; no full mesh is assumed merely because connections were grouped.
pub(in crate::app) fn create_cluster_record(db: &Path, name: &str, members: Vec<NodeRef>) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(t!("replication.save_needs_name").into_owned());
    }
    let id = uuid::Uuid::new_v4().to_string();
    let at = now();
    let body = GroupBody {
        nodes: members,
        topology: Topology::Custom,
        pairs: Vec::new(),
    };
    let record = GroupRecord {
        id: id.clone(),
        name: name.to_owned(),
        family: crate::connections::ConnectionKind::Postgres.driver_id().to_owned(),
        body_json: body_json(None, &body),
        created_at: at,
        updated_at: at,
    };
    engine_storage::replication::save(db, &record).map_err(|error| error.to_string())?;
    Ok(id)
}

pub(in crate::app) fn rename_cluster_record(db: &Path, id: &str, name: &str) -> Result<(), String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(t!("replication.save_needs_name").into_owned());
    }
    let (mut record, body) = cluster_record(db, id)?;
    record.name = name.to_owned();
    write_cluster_body(db, record, &body)
}

pub(in crate::app) fn add_cluster_member_record(db: &Path, id: &str, member: NodeRef) -> Result<(), String> {
    let (record, mut body) = cluster_record(db, id)?;
    if !body.nodes.iter().any(|node| node.id() == member.id()) {
        body.nodes.push(member);
    }
    write_cluster_body(db, record, &body)
}

pub(in crate::app) fn remove_cluster_member_record(db: &Path, id: &str, connection: &str, database: &str) -> Result<(), String> {
    let (mut record, mut body) = cluster_record(db, id)?;
    let removed = NodeId {
        connection_id: connection.to_owned(),
        database: database.to_owned(),
    };
    body.nodes.retain(|node| node.id() != removed);
    body.pairs
        .retain(|pair| pair.publisher != removed && pair.subscriber != removed);
    let mut metadata = sidebar_metadata(&record);
    metadata.link_names
        .retain(|name| name.publisher != removed && name.subscriber != removed);
    metadata.link_publications.retain(|link| {
        (link.publisher.connection_id != removed.connection_id || link.publisher.database != removed.database)
            && (link.subscriber.connection_id != removed.connection_id || link.subscriber.database != removed.database)
    });
    record.body_json = body_json(Some(&record.body_json), &body);
    write_sidebar_metadata(&mut record, &metadata)?;
    engine_storage::replication::save(db, &record).map_err(|error| error.to_string())
}

fn cluster_menu_item(label: impl ToString, selector: &'static str) -> PopupMenuItem {
    let label = gpui::SharedString::from(label.to_string());
    PopupMenuItem::element(move |_, _| {
        div()
            .id(selector)
            .debug_selector(move || selector.to_string())
            .child(label.clone())
    })
}

/// The sidebar toolbar creates an empty cluster.
pub(in crate::app) fn build_cluster_toolbar_menu(menu: PopupMenu, root: WeakEntity<AppRoot>) -> PopupMenu {
    menu.item(cluster_menu_item(t!("replication.new_cluster"), "cluster-toolbar-new").on_click(move |_, window, app| {
        let _ = root.update(app, |this, cx| this.open_create_replication_cluster_dialog(window, cx));
    }))
}

/// A cluster row: topology, membership, rename, health actions and delete.
pub(in crate::app) fn build_cluster_menu(
    menu: PopupMenu,
    root: WeakEntity<AppRoot>,
    id: String,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let (name, members, targets, temporary) = root
        .read_with(cx, |this, _| {
            let cluster = this.navigator.cluster(&id).cloned();
            let targets = this
                .replication_targets()
                .into_iter()
                .map(|target| (target.connection_id, target.name, target.database))
                .collect::<Vec<_>>();
            let temporary = cluster.as_ref().is_some_and(|cluster| cluster.temporary);
            (
                cluster.as_ref().map(|cluster| cluster.name.clone()).unwrap_or_default(),
                cluster.map(|cluster| cluster.members).unwrap_or_default(),
                targets,
                temporary,
            )
        })
        .unwrap_or_default();
    let (open_root, open_id) = (root.clone(), id.clone());
    if temporary {
        let dismiss_root = root.clone();
        return menu
            .item(cluster_menu_item(t!("replication.open_cluster"), "cluster-menu-open").on_click(move |_, window, app| {
                let _ = open_root.update(app, |this, cx| this.open_replication_temporary(&open_id, window, cx));
            }))
            .item(cluster_menu_item(t!("replication.dismiss_discovery"), "cluster-menu-dismiss").on_click(move |_, _, app| {
                let _ = dismiss_root.update(app, |this, cx| {
                    let view = this.replication_groups.view.clone();
                    cx.defer(move |cx| {
                        if let Some(view) = view {
                            let _ = view.update(cx, |view, cx| view.dismiss_discovery(cx));
                        }
                    });
                });
            }));
    }
    let (rename_root, rename_id, rename_name) = (root.clone(), id.clone(), name);
    let (check_root, check_id) = (root.clone(), id.clone());
    let (monitor_root, monitor_id) = (root.clone(), id.clone());
    let (delete_root, delete_id) = (root.clone(), id.clone());
    let (add_root, add_id) = (root.clone(), id.clone());
    let present: std::collections::HashSet<(String, String)> = members
        .into_iter()
        .map(|member| (member.connection_id, member.database))
        .collect();
    menu.item(cluster_menu_item(t!("replication.open_cluster"), "cluster-menu-open").on_click(move |_, window, app| {
        let _ = open_root.update(app, |this, cx| this.open_replication_cluster(&open_id, window, cx));
    }))
    .item(cluster_menu_item(t!("replication.rename_cluster"), "cluster-menu-rename").on_click(move |_, window, app| {
        let _ = rename_root.update(app, |this, cx| this.open_rename_replication_cluster_dialog(&rename_id, &rename_name, window, cx));
    }))
    .submenu(t!("replication.add_cluster_member"), window, cx, move |mut submenu, _, _| {
        let mut any = false;
        for (connection, name, database) in targets.iter().cloned() {
            if present.contains(&(connection.clone(), database.clone())) {
                continue;
            }
            any = true;
            let item_root = add_root.clone();
            let item_id = add_id.clone();
            submenu = submenu.item(PopupMenuItem::new(format!("{name} · {database}")).on_click(move |_, _, app| {
                let _ = item_root.update(app, |this, cx| {
                    if let Some(member) = this.replication_member_for(&connection) {
                        let _ = this.add_replication_cluster_member(&item_id, member, cx);
                    }
                });
            }));
        }
        if !any {
            submenu = submenu.item(PopupMenuItem::new(t!("replication.cluster_members_empty")).disabled(true));
        }
        submenu
    })
    .separator()
    .item(cluster_menu_item(t!("replication.map_check"), "cluster-menu-check").on_click(move |_, window, app| {
        let _ = check_root.update(app, |this, cx| this.check_replication_cluster(&check_id, window, cx));
    }))
    .item(cluster_menu_item(t!("replication.monitor"), "cluster-menu-monitor").on_click(move |_, window, app| {
        let _ = monitor_root.update(app, |this, cx| this.monitor_replication_cluster(&monitor_id, window, cx));
    }))
    .separator()
    .item(cluster_menu_item(t!("replication.group_delete"), "cluster-menu-delete").on_click(move |_, window, app| {
        let _ = delete_root.update(app, |this, cx| this.confirm_delete_replication_cluster(&delete_id, window, cx));
    }))
}

/// A cluster member: the usual connection lifecycle plus membership removal.
pub(in crate::app) fn build_cluster_member_menu(
    menu: PopupMenu,
    root: WeakEntity<AppRoot>,
    cluster: String,
    connection: String,
    database: String,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let connected = root.read_with(cx, |this, _| this.sessions.is_connected(&connection)).unwrap_or(false);
    let (open_root, open_connection) = (root.clone(), connection.clone());
    let (connect_root, connect_connection) = (root.clone(), connection.clone());
    let (disconnect_root, disconnect_connection) = (root.clone(), connection.clone());
    let (refresh_root, refresh_cluster, refresh_connection, refresh_database) =
        (root.clone(), cluster.clone(), connection.clone(), database.clone());
    menu.item(cluster_menu_item(t!("sidebar.open"), "cluster-member-open").on_click(move |_, _, app| {
        let _ = open_root.update(app, |this, cx| this.open_connection_target(&open_connection, cx));
    }))
    .item(cluster_menu_item(t!("menu.connect"), "cluster-member-connect").disabled(connected).on_click(move |_, _, app| {
        let _ = connect_root.update(app, |this, cx| this.ensure_connected(connect_connection.clone(), None, cx));
    }))
    .item(cluster_menu_item(t!("menu.disconnect"), "cluster-member-disconnect").disabled(!connected).on_click(move |_, window, app| {
        let _ = disconnect_root.update(app, |this, cx| this.request_disconnect(&disconnect_connection, window, cx));
    }))
    .item(cluster_menu_item(t!("replication.refresh_cluster_member"), "cluster-member-refresh").on_click(move |_, _, app| {
        let _ = refresh_root.update(app, |this, cx| {
            this.refresh_replication_member(&refresh_cluster, &refresh_connection, &refresh_database, cx)
        });
    }))
    .separator()
    .item(cluster_menu_item(t!("replication.remove_cluster_member"), "cluster-member-remove").on_click(move |_, _, app| {
        let _ = root.update(app, |this, cx| this.remove_replication_cluster_member(&cluster, &connection, &database, cx));
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine_driver_api::replication::checks::Identity;
    use engine_driver_api::replication::Level;
    use crate::app::replication_group::model::Pair;

    fn member(connection: &str) -> ClusterMember {
        ClusterMember { connection_id: connection.to_owned(), database: "shop".to_owned() }
    }

    fn node_id(connection: &str) -> NodeId {
        NodeId { connection_id: connection.to_owned(), database: "shop".to_owned() }
    }

    fn node_ref(connection: &str) -> NodeRef {
        NodeRef { connection_id: connection.to_owned(), database: "shop".to_owned() }
    }

    fn target(connection: &str) -> Target {
        Target {
            connection_id: connection.to_owned(),
            name: format!("{connection} admin"),
            user: "postgres".to_owned(),
            database: "shop".to_owned(),
            host: Some(format!("{connection}.internal")),
            port: Some(5432),
        }
    }

    fn publication(name: &str) -> PublicationHealth {
        PublicationHealth { name: name.to_owned(), all_tables: true, tables: None }
    }

    fn health(publications: &[&str], subscriptions: Vec<SubscriptionHealth>) -> NodeHealth {
        NodeHealth {
            identity: Identity { user: "postgres".to_owned(), ..Default::default() },
            publications: publications.iter().map(|name| publication(name)).collect(),
            subscriptions,
            ..Default::default()
        }
    }

    fn subscription(name: &str, publications: &[&str]) -> SubscriptionHealth {
        SubscriptionHealth {
            name: name.to_owned(),
            enabled: true,
            origin: "none".to_owned(),
            origin_reported: true,
            slot: Some(name.to_owned()),
            disable_on_error: false,
            publications: publications.iter().map(|name| (*name).to_owned()).collect(),
            worker: None,
            apply_errors: None,
            sync_errors: None,
            level: Level::Normal,
            warnings: Vec::new(),
        }
    }

    fn name(publisher: &str, subscriber: &str, subscription: &str) -> LinkName {
        LinkName {
            publisher: node_id(publisher),
            subscriber: node_id(subscriber),
            subscription: subscription.to_owned(),
        }
    }

    fn pair(publisher: &str, subscriber: &str) -> Pair {
        Pair { publisher: node_id(publisher), subscriber: node_id(subscriber) }
    }

    fn body(pairs: Vec<Pair>) -> GroupBody {
        GroupBody {
            nodes: vec![node_ref("pg1"), node_ref("pg2"), node_ref("pg3")],
            topology: Topology::Custom,
            pairs,
        }
    }

    #[test]
    fn flow_uses_only_stored_pairs_and_never_promotes_health_subscriptions() {
        let members = vec![member("pg1"), member("pg2"), member("pg3")];
        let targets = vec![target("pg1"), target("pg2"), target("pg3")];
        let body = body(vec![pair("pg1", "pg2")]);
        let names = vec![name("pg1", "pg2", "sub_a")];
        let reads = vec![
            FlowRead { node: node_id("pg1"), health: Some(health(&["cx_pub"], Vec::new())) },
            FlowRead {
                node: node_id("pg2"),
                health: Some(health(&["cx_pub"], vec![subscription("sub_a", &["cx_pub"])])),
            },
            FlowRead {
                node: node_id("pg3"),
                health: Some(health(&["cx_pub"], vec![subscription("undeclared", &["cx_pub"])])),
            },
        ];
        let flow = replication_flow(&members, &targets, &body, &names, &[], reads, Vec::new());
        let publisher = &flow[&member_key(&members[0])];
        assert_eq!(publisher.publications.len(), 1);
        assert_eq!(publisher.publications[0].peers.len(), 1);
        assert_eq!(publisher.publications[0].peers[0].link_id, "sub_a");
        assert!(publisher.peers.is_empty());
        for member in &members[1..] {
            let objects = &flow[&member_key(member)];
            assert!(objects.peers.is_empty(), "no reverse or undeclared edge is inferred");
            assert!(objects.publications.iter().all(|publication| publication.peers.is_empty()));
        }
        assert!(flow.values().all(|objects| {
            objects
                .peers
                .iter()
                .chain(objects.publications.iter().flat_map(|publication| publication.peers.iter()))
                .all(|peer| peer.link_id != "undeclared")
        }));
    }

    #[test]
    fn an_unknown_publication_relation_stays_grey_with_a_suggestion() {
        let members = vec![member("pg1"), member("pg2"), member("pg3")];
        let targets = vec![target("pg1"), target("pg2"), target("pg3")];
        let body = body(vec![pair("pg1", "pg2")]);
        let names = vec![name("pg1", "pg2", "sub_a")];
        let reads = vec![
            FlowRead { node: node_id("pg1"), health: Some(health(&["cx_pub"], Vec::new())) },
            FlowRead {
                node: node_id("pg2"),
                health: Some(health(&[], vec![subscription("sub_a", &[])])),
            },
        ];
        let flow = replication_flow(&members, &targets, &body, &names, &[], reads, Vec::new());
        let objects = &flow[&member_key(&members[0])];
        assert_eq!(objects.peers.len(), 1);
        assert!(objects.peers[0].unknown_relation);
        assert_eq!(objects.peers[0].suggested_publication.as_deref(), Some("cx_pub"));
        assert!(objects.publications[0].peers.is_empty());
    }

    #[test]
    fn discovery_flow_projects_explicit_pairs_without_any_health_read() {
        let targets = vec![target("pg1"), target("pg2"), target("pg3")];
        let body = body(vec![pair("pg1", "pg2")]);
        let names = vec![name("pg1", "pg2", "sub_a")];
        let flow = discovery_replication_flow(&body, &names, &targets);
        let objects = &flow[&member_key(&member("pg1"))];
        assert_eq!(objects.peers.len(), 1);
        assert!(objects.peers[0].unknown_relation);
        assert_eq!(objects.peers[0].link_id, "sub_a");
        assert!(objects.publications.is_empty(), "no publication is invented without a read or assignment");
    }

    #[test]
    fn manual_writes_preserve_unknown_json_and_prune_stale_sidebar_links() {
        let dir = std::env::temp_dir().join(format!("tablex-manual-metadata-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("app.db");
        let id = create_cluster_record(&db, "shop", vec![node_ref("pg1"), node_ref("pg2")]).unwrap();
        let (record, mut body) = cluster_record(&db, &id).unwrap();
        body.topology = Topology::Custom;
        body.pairs = vec![pair("pg1", "pg2")];
        write_cluster_body(&db, record, &body).unwrap();
        let assignment = |publisher: &str, subscriber: &str, subscription: &str| ClusterLinkOverride {
            publisher: member(publisher),
            subscriber: member(subscriber),
            subscription: subscription.to_owned(),
            publication: "cx_pub".to_owned(),
        };
        assign_link_publication_record(&db, &id, assignment("pg1", "pg2", "sub_a")).unwrap();
        assign_link_publication_record(&db, &id, assignment("pg2", "pg1", "stale")).unwrap();
        let mut record = engine_storage::replication::get(&db, &id).unwrap().unwrap();
        let mut object = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&record.body_json).unwrap();
        object.insert("future".into(), serde_json::json!({"keep": true}));
        object["x-tablex-sidebar"]["future_nested"] = serde_json::json!({"keep": true});
        record.body_json = serde_json::Value::Object(object).to_string();

        let encoded = body_json_with_link_names(
            Some(&record.body_json),
            &body,
            vec![name("pg1", "pg2", "sub_a")],
        )
        .unwrap();
        let written: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(written["future"], serde_json::json!({"keep": true}));
        assert_eq!(written["x-tablex-sidebar"]["future_nested"], serde_json::json!({"keep": true}));
        assert_eq!(written["x-tablex-sidebar"]["link_publications"].as_array().unwrap().len(), 1);
        assert_eq!(sidebar_link_names(&GroupRecord { body_json: encoded, ..record })[0].subscription, "sub_a");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn removing_a_member_prunes_its_pairs_names_and_assignments() {
        let dir = std::env::temp_dir().join(format!("tablex-manual-member-remove-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("app.db");
        let id = create_cluster_record(&db, "shop", vec![node_ref("pg1"), node_ref("pg2")]).unwrap();
        let (record, mut body) = cluster_record(&db, &id).unwrap();
        body.topology = Topology::Custom;
        body.pairs = vec![pair("pg1", "pg2")];
        write_cluster_body(&db, record, &body).unwrap();
        record_link_names(&db, &id, vec![name("pg1", "pg2", "sub_a")]).unwrap();
        assign_link_publication_record(
            &db,
            &id,
            ClusterLinkOverride {
                publisher: member("pg1"),
                subscriber: member("pg2"),
                subscription: "sub_a".to_owned(),
                publication: "cx_pub".to_owned(),
            },
        )
        .unwrap();
        remove_cluster_member_record(&db, &id, "pg2", "shop").unwrap();
        let (record, body) = cluster_record(&db, &id).unwrap();
        assert_eq!(body.nodes, vec![node_ref("pg1")]);
        assert!(body.pairs.is_empty());
        assert!(sidebar_link_names(&record).is_empty());
        assert!(sidebar_metadata(&record).link_publications.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
