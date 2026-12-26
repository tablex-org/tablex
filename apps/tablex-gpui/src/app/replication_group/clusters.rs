//! Sidebar clusters project the existing `engine_storage::replication` records into a
//! fixed-depth outgoing adjacency view. Member roots are unique; publication and peer
//! rows below them are references, not additional memberships. Discovery supplies the
//! directed links and health supplies each subscription's publications. Uncertain
//! relations stay grey and can be assigned explicitly without changing a server.

use std::path::Path;

use engine_storage::replication::GroupRecord;
use gpui::{Context, WeakEntity};
use gpui_component::input::{Input, InputState};
use gpui_component::menu::{PopupMenu, PopupMenuItem};

use super::checks::{node_health_of, read_error_text, subscription_ongoing, NodeHealth, PublicationHealth, SubscriptionHealth};
use super::discover::{detect, same_host, snapshot_of, Conninfo, Detection, NodeSnapshot, SubSnapshot};
use super::groups::now;
use super::model::{body_json, ConflictPolicy, GroupBody, NodeId, NodeRef, Target, Topology};
use super::super::dashboard::{release, with_session, Cancel, Slot};
use super::super::navigator_ui::SidebarDrag;
use super::super::*;
use crate::navigator::{
    ClusterLinkOverride, ClusterMember, LoadRequest, NavigatorNodeId, ReplicationFlow, ReplicationObjects,
    ReplicationPublication, ReplicationPeer, SidebarCluster,
};
use crate::sql_account::catalog::ReadError;

/// Optional app-owned presentation metadata. `body_json` preserves this unknown key
/// on later membership writes, and the engine ignores it when reading `GroupBody`.
const SIDEBAR_METADATA_KEY: &str = "x-tablex-sidebar";

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct SidebarMetadata {
    #[serde(default)]
    link_publications: Vec<ClusterLinkOverride>,
}

fn sidebar_metadata(record: &GroupRecord) -> SidebarMetadata {
    serde_json::from_str::<serde_json::Value>(&record.body_json)
        .ok()
        .and_then(|value| value.get(SIDEBAR_METADATA_KEY).cloned())
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default()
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

fn has_node(members: &[ClusterMember], wanted: &NodeId) -> bool {
    members.iter().any(|member| member.connection_id == wanted.connection_id && member.database == wanted.database)
}

#[derive(Debug, Clone)]
struct FlowRead {
    node: NodeId,
    snapshot: Option<NodeSnapshot>,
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

    /// Projects the in-memory discovery draft beside the saved clusters. The optional
    /// selection is applied after the row exists, so a new draft can become the
    /// sidebar's current cluster without a second click.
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
        cx.notify();
    }

    pub(in crate::app) fn clear_temporary_replication_cluster(&mut self, cx: &mut Context<Self>) {
        self.set_temporary_replication_cluster(None, None, cx);
    }

    /// Opens the unsaved discovery draft without starting a saved-cluster health run.
    pub(in crate::app) fn open_replication_discovery_draft(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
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
                admin_connection_id: None,
                advertised: None,
                initialize: false,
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
        match &result {
            Ok(()) => self.after_cluster_write(cx),
            Err(error) => self.cluster_write_failed(error.clone(), cx),
        }
        result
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
                        admin_connection_id: None,
                        advertised: None,
                        initialize: false,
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

    /// Scans every readable member once and applies the resulting outgoing rows to
    /// every root. Other roots then expand from the navigator cache without another
    /// server read. A closed or unreadable peer is a note, never a guessed link.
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
        let targets = self.replication_targets();
        let mut sources = Vec::new();
        let mut notes = Vec::new();
        for member in &projected.members {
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
        let members = projected.members.clone();
        let overrides = projected.link_publications.clone();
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
                    let mut discovery_notes = Vec::new();
                    let result = with_session(&slot, source, &Cancel::default(), |live| {
                        let (session, _) = live.session();
                        let snapshot = snapshot_of(
                            session,
                            node.clone(),
                            target.host.clone(),
                            target.port,
                            &mut discovery_notes,
                        );
                        let health = node_health_of(session);
                        Ok::<(Result<NodeSnapshot, ReadError>, Result<NodeHealth, ReadError>), ReadError>((snapshot, health))
                    });
                    release(&mut slot);
                    match result {
                        Ok((snapshot, health)) => {
                            let mut read = FlowRead {
                                node: node.clone(),
                                snapshot: None,
                                health: None,
                            };
                            match snapshot {
                                Ok(snapshot) => read.snapshot = Some(snapshot),
                                Err(error) => notes.push((node.clone(), read_error_text(error))),
                            }
                            match health {
                                Ok(health) => {
                                    for note in &health.notes {
                                        notes.push((node.clone(), note.clone()));
                                    }
                                    read.health = Some(health);
                                }
                                Err(error) => notes.push((node.clone(), read_error_text(error))),
                            }
                            for note in discovery_notes {
                                notes.push((node.clone(), note));
                            }
                            reads.push(read);
                        }
                        Err(error) => notes.push((node.clone(), read_error_text(error))),
                    }
                }
                replication_flow(&members, &targets, &overrides, reads, notes)
            })
            .await
        });
        cx.spawn(async move |this, cx| {
            let flow = task.await;
            let _ = this.update(cx, |this, cx| {
                this.apply_navigator_load(&request, generation, Ok(Vec::new()), cx);
                this.navigator.apply_replication_flow(&request, generation, flow);
                this.navigator_ui.generation = this.navigator.generation();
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

fn variants(detection: &Detection, logical: &NodeId, members: &[ClusterMember]) -> Vec<ClusterMember> {
    detection
        .nodes
        .iter()
        .find(|node| node.node == *logical)
        .map(|node| {
            node.members
                .iter()
                .filter(|node| has_node(members, node))
                .map(member_of)
                .collect::<Vec<_>>()
        })
        .filter(|variants| !variants.is_empty())
        .unwrap_or_else(|| {
            let member = member_of(logical);
            has_member(members, &member).then_some(member).into_iter().collect()
        })
}

fn connection_score(
    member: &ClusterMember,
    upstream: Option<&Conninfo>,
    subscription: &str,
    publisher: bool,
    targets: &[Target],
    reads: &[FlowRead],
) -> i32 {
    let node = node_of(member);
    let target = targets
        .iter()
        .find(|target| target.connection_id == member.connection_id && target.database == member.database);
    let read = reads.iter().find(|read| read.node == node);
    let health_user = read
        .and_then(|read| read.health.as_ref())
        .map(|health| health.identity.user.as_str())
        .unwrap_or_default();
    let saved_user = target.map(|target| target.user.as_str()).unwrap_or_default();
    let actual_user = if health_user.is_empty() { saved_user } else { health_user };
    let mut score = 0;
    if !publisher && read.is_some_and(|read| {
        read.snapshot.as_ref().is_some_and(|snapshot| {
            snapshot.subscriptions.iter().any(|candidate| candidate.name == subscription)
        })
    }) {
        score += 4;
    }
    if !saved_user.is_empty() && saved_user == actual_user {
        score += 1;
    }
    let Some(upstream) = upstream else {
        return score;
    };
    if let Some(user) = upstream.user.as_deref() {
        if user == actual_user {
            score += 16;
        } else {
            score -= 8;
        }
    }
    if let (Some(host), Some(saved)) = (upstream.host.as_deref(), target.and_then(|target| target.host.as_deref())) {
        if same_host(host, saved) {
            score += 4;
        }
    }
    if let (Some(port), Some(saved)) = (upstream.port, target.and_then(|target| target.port)) {
        if port == saved {
            score += 2;
        }
    }
    if upstream.dbname.as_deref().is_some_and(|database| database == member.database) {
        score += 1;
    }
    score
}

fn best_connection(
    variants: &[ClusterMember],
    upstream: Option<&Conninfo>,
    subscription: &str,
    publisher: bool,
    targets: &[Target],
    reads: &[FlowRead],
) -> ClusterMember {
    variants
        .iter()
        .max_by_key(|member| connection_score(member, upstream, subscription, publisher, targets, reads))
        .cloned()
        .unwrap_or_else(|| variants[0].clone())
}

fn subscription_parts(
    discovery: Option<&SubSnapshot>,
    health: Option<&SubscriptionHealth>,
    assigned: bool,
    unknown: bool,
) -> String {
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
    } else if let Some(discovery) = discovery {
        parts.push(if discovery.enabled {
            t!("replication.enabled").into_owned()
        } else {
            t!("replication.disabled").into_owned()
        });
        parts.push(t!("replication.origin", origin = discovery.origin.as_str()).into_owned());
        if let Some(slot) = &discovery.slot_name {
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

#[allow(clippy::too_many_arguments)]
fn make_peer(
    subscriber: &ClusterMember,
    subscription: &str,
    discovery: Option<&SubSnapshot>,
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
    ReplicationPeer {
        connection_id: subscriber.connection_id.clone(),
        database: subscriber.database.clone(),
        link_id: subscription.to_owned(),
        label: format!("{name} · {subscription}"),
        detail: subscription_parts(discovery, health, assigned, unknown),
        suggested_publication,
        unknown_relation: unknown,
    }
}

/// Builds every root's outgoing adjacency from one cluster scan. Actual health
/// relations win; a matching user assignment is the explicit fallback/override.
fn replication_flow(
    members: &[ClusterMember],
    targets: &[Target],
    overrides: &[ClusterLinkOverride],
    reads: Vec<FlowRead>,
    notes: Vec<(NodeId, String)>,
) -> ReplicationFlow {
    let snapshots: Vec<NodeSnapshot> = reads.iter().filter_map(|read| read.snapshot.clone()).collect();
    let detection = detect(&snapshots);
    let mut flow: ReplicationFlow = members
        .iter()
        .map(|member| (member_key(member), ReplicationObjects::default()))
        .collect();
    for (node, note) in notes {
        if let Some(objects) = flow.get_mut(&node_key(&node)) {
            objects.notes.push(note);
        }
    }
    // Publications remain visible even when nobody currently subscribes to them.
    for read in &reads {
        let publications = read
            .health
            .as_ref()
            .map(|health| health.publications.clone())
            .or_else(|| read.snapshot.as_ref().map(|snapshot| snapshot.publications.clone()))
            .unwrap_or_default();
        for logical in detection
            .nodes
            .iter()
            .find(|node| node.members.contains(&read.node))
            .map(|node| node.members.clone())
            .unwrap_or_else(|| vec![read.node.clone()])
        {
            let member = member_of(&logical);
            if !has_member(members, &member) {
                continue;
            }
            if let Some(objects) = flow.get_mut(&member_key(&member)) {
                for publication in &publications {
                    ensure_publication(objects, &publication.name, publication_detail(publication));
                }
            }
        }
    }
    for edge in &detection.edges {
        let publishers = variants(&detection, &edge.publisher, members);
        let subscribers = variants(&detection, &edge.subscriber, members);
        if publishers.is_empty() || subscribers.is_empty() {
            continue;
        }
        let assignment = overrides.iter().rev().find(|assignment| {
            assignment.subscription == edge.subscription
                && has_member(&publishers, &assignment.publisher)
                && has_member(&subscribers, &assignment.subscriber)
        });
        // Pick the credential that actually saw the subscription before reading its
        // health or upstream. Another variant of the same server can have different
        // privileges and a different publication list.
        let subscriber = assignment
            .map(|assignment| assignment.subscriber.clone())
            .unwrap_or_else(|| best_connection(&subscribers, None, &edge.subscription, false, targets, &reads));
        let subscriber_node = node_of(&subscriber);
        let mut discovery_subscription: Option<(ClusterMember, SubSnapshot)> = None;
        let mut health_subscription: Option<(ClusterMember, SubscriptionHealth)> = None;
        for read in reads.iter().filter(|read| read.node == subscriber_node) {
            if let Some(subscription) = read
                .snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.subscriptions.iter().find(|subscription| subscription.name == edge.subscription))
            {
                discovery_subscription = Some((subscriber.clone(), subscription.clone()));
            }
            if let Some(subscription) = read
                .health
                .as_ref()
                .and_then(|health| health.subscriptions.iter().find(|subscription| subscription.name == edge.subscription))
            {
                health_subscription = Some((subscriber.clone(), subscription.clone()));
            }
        }
        let upstream = discovery_subscription
            .as_ref()
            .and_then(|(_, subscription)| subscription.upstream.as_ref());
        let (publisher, publication_names, assigned) = if let Some(assignment) = assignment {
            (
                assignment.publisher.clone(),
                vec![assignment.publication.clone()],
                true,
            )
        } else {
            let publisher = best_connection(&publishers, upstream, &edge.subscription, true, targets, &reads);
            let reported = health_subscription
                .as_ref()
                .map(|(_, subscription)| subscription.publications.clone())
                .unwrap_or_default();
            let publisher_publications: Vec<String> = reads
                .iter()
                .filter(|read| read.node.connection_id == publisher.connection_id && read.node.database == publisher.database)
                .flat_map(|read| {
                    read.health
                        .as_ref()
                        .map(|health| health.publications.clone())
                        .or_else(|| read.snapshot.as_ref().map(|snapshot| snapshot.publications.clone()))
                        .unwrap_or_default()
                })
                .map(|publication| publication.name)
                .collect();
            let confirmed: Vec<String> = reported
                .iter()
                .filter(|name| publisher_publications.contains(name))
                .cloned()
                .collect();
            (publisher, confirmed, false)
        };
        let discovery = discovery_subscription.as_ref().map(|(_, subscription)| subscription);
        let health = health_subscription.as_ref().map(|(_, subscription)| subscription);
        if publication_names.is_empty() {
            let reported = health.map(|subscription| subscription.publications.clone()).unwrap_or_default();
            let suggestion = reported.first().cloned().or_else(|| {
                let publications: Vec<String> = reads
                    .iter()
                    .filter(|read| read.node.connection_id == publisher.connection_id && read.node.database == publisher.database)
                    .flat_map(|read| {
                        read.health
                            .as_ref()
                            .map(|health| health.publications.clone())
                            .or_else(|| read.snapshot.as_ref().map(|snapshot| snapshot.publications.clone()))
                            .unwrap_or_default()
                    })
                    .map(|publication| publication.name)
                    .collect();
                (publications.len() == 1).then(|| publications[0].clone())
            });
            if let Some(objects) = flow.get_mut(&member_key(&publisher)) {
                objects.peers.push(make_peer(
                    &subscriber,
                    &edge.subscription,
                    discovery,
                    health,
                    targets,
                    false,
                    true,
                    suggestion,
                ));
            }
            continue;
        }
        for publication in publication_names {
            let detail = reads
                .iter()
                .filter(|read| read.node.connection_id == publisher.connection_id && read.node.database == publisher.database)
                .flat_map(|read| {
                    read.health
                        .as_ref()
                        .map(|health| health.publications.clone())
                        .or_else(|| read.snapshot.as_ref().map(|snapshot| snapshot.publications.clone()))
                        .unwrap_or_default()
                })
                .find(|candidate| candidate.name == publication)
                .map(|publication| publication_detail(&publication))
                .unwrap_or_default();
            if let Some(objects) = flow.get_mut(&member_key(&publisher)) {
                ensure_publication(objects, &publication, detail);
                let publication = objects
                    .publications
                    .iter_mut()
                    .find(|candidate| candidate.name == publication)
                    .expect("the publication was inserted");
                publication.peers.push(make_peer(
                    &subscriber,
                    &edge.subscription,
                    discovery,
                    health,
                    targets,
                    assigned,
                    false,
                    None,
                ));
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

/// Projects a discovery draft without requiring a health run. Publication and
/// subscription rows come from the same snapshots as the topology; relations the
/// snapshots cannot prove stay grey with their suggested publication until a saved
/// cluster health refresh confirms them.
pub(in crate::app) fn discovery_replication_flow(
    members: &[ClusterMember],
    targets: &[Target],
    snapshots: Vec<NodeSnapshot>,
) -> ReplicationFlow {
    let reads = snapshots
        .into_iter()
        .map(|snapshot| FlowRead {
            node: snapshot.node.clone(),
            snapshot: Some(snapshot),
            health: None,
        })
        .collect();
    replication_flow(members, targets, &[], reads, Vec::new())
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
    let mut body = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&record.body_json)
        .map_err(|error| error.to_string())?;
    body.insert(
        SIDEBAR_METADATA_KEY.to_owned(),
        serde_json::to_value(metadata).map_err(|error| error.to_string())?,
    );
    record.body_json = serde_json::Value::Object(body).to_string();
    record.updated_at = now();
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
        conflict_policy: ConflictPolicy::Unspecified,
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
    let (record, mut body) = cluster_record(db, id)?;
    let removed = NodeId {
        connection_id: connection.to_owned(),
        database: database.to_owned(),
    };
    body.nodes.retain(|node| node.id() != removed);
    body.pairs
        .retain(|pair| pair.publisher != removed && pair.subscriber != removed);
    write_cluster_body(db, record, &body)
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

/// The sidebar toolbar's cluster menu: create a manual cluster or open live discovery.
pub(in crate::app) fn build_cluster_toolbar_menu(menu: PopupMenu, root: WeakEntity<AppRoot>) -> PopupMenu {
    let (create_root, discover_root) = (root.clone(), root);
    menu.item(cluster_menu_item(t!("replication.new_cluster"), "cluster-toolbar-new").on_click(move |_, window, app| {
        let _ = create_root.update(app, |this, cx| this.open_create_replication_cluster_dialog(window, cx));
    }))
    .item(cluster_menu_item(t!("replication.discover"), "cluster-toolbar-discover").on_click(move |_, window, app| {
        let seed = discover_root
            .read_with(app, |this, _| this.replication_discovery_seed())
            .ok()
            .flatten();
        let _ = discover_root.update(app, |this, cx| match &seed {
            Some(seed) => this.open_replication_selected(seed, window, cx),
            None => this.open_replication_groups(window, cx),
        });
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
                let _ = open_root.update(app, |this, cx| this.open_replication_discovery_draft(&open_id, window, cx));
            }))
            .item(cluster_menu_item(t!("replication.live_dismiss"), "cluster-menu-dismiss").on_click(move |_, _, app| {
                let _ = dismiss_root.update(app, |this, cx| {
                    let view = this.replication_groups.view.clone();
                    cx.defer(move |cx| {
                        if let Some(view) = view {
                            let _ = view.update(cx, |view, cx| view.dismiss_live(cx));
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

    fn member(connection: &str) -> ClusterMember {
        ClusterMember { connection_id: connection.to_owned(), database: "shop".to_owned() }
    }

    fn node_id(connection: &str) -> NodeId {
        NodeId { connection_id: connection.to_owned(), database: "shop".to_owned() }
    }

    fn node_ref(connection: &str) -> NodeRef {
        NodeRef {
            connection_id: connection.to_owned(),
            database: "shop".to_owned(),
            admin_connection_id: None,
            advertised: None,
            initialize: false,
        }
    }

    fn target(connection: &str, name: &str, user: &str, host: &str) -> Target {
        Target {
            connection_id: connection.to_owned(),
            name: name.to_owned(),
            user: user.to_owned(),
            database: "shop".to_owned(),
            host: Some(host.to_owned()),
            port: Some(5432),
        }
    }

    fn publication(name: &str) -> PublicationHealth {
        PublicationHealth { name: name.to_owned(), all_tables: true, tables: None }
    }

    fn snapshot(connection: &str, host: &str, cluster: &str) -> NodeSnapshot {
        NodeSnapshot {
            node: node_id(connection),
            configured_host: Some(host.to_owned()),
            configured_port: Some(5432),
            server_addr: Some(host.to_owned()),
            server_port: Some(5432),
            cluster: Some(cluster.to_owned()),
            ..Default::default()
        }
    }

    fn health(user: &str) -> NodeHealth {
        NodeHealth {
            identity: Identity { user: user.to_owned(), ..Default::default() },
            publications: vec![publication("cx_pub")],
            ..Default::default()
        }
    }

    fn discovery_subscription(name: &str, publisher_host: &str, user: &str) -> SubSnapshot {
        SubSnapshot {
            name: name.to_owned(),
            enabled: true,
            origin: "none".to_owned(),
            slot_name: Some(name.to_owned()),
            upstream: Some(Conninfo {
                host: Some(publisher_host.to_owned()),
                port: Some(5432),
                dbname: Some("shop".to_owned()),
                user: Some(user.to_owned()),
            }),
            sender_host: None,
            sender_port: None,
        }
    }

    fn health_subscription(name: &str, publications: &[&str]) -> SubscriptionHealth {
        SubscriptionHealth {
            name: name.to_owned(),
            enabled: true,
            origin: "none".to_owned(),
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

    fn key(member: &ClusterMember) -> (String, String) {
        member_key(member)
    }

    fn full_mesh() -> (Vec<ClusterMember>, Vec<Target>, Vec<FlowRead>) {
        let members: Vec<_> = (1..=3).map(|index| member(&format!("pg{index}"))).collect();
        let targets: Vec<_> = (1..=3)
            .map(|index| target(&format!("pg{index}"), &format!("pg{index} admin"), "postgres", &format!("pg{index}.internal")))
            .collect();
        let mut reads = Vec::new();
        for subscriber in 0..3 {
            let connection = format!("pg{}", subscriber + 1);
            let host = format!("pg{}.internal", subscriber + 1);
            let mut snapshot = snapshot(&connection, &host, &format!("cluster-{}", subscriber + 1));
            let mut health = health("postgres");
            for publisher in 0..3 {
                if publisher == subscriber {
                    continue;
                }
                let name = format!("cx_from_shop_{publisher}_to_shop_{subscriber}");
                snapshot.subscriptions.push(discovery_subscription(
                    &name,
                    &format!("pg{}.internal", publisher + 1),
                    "postgres",
                ));
                health.subscriptions.push(health_subscription(&name, &["cx_pub"]));
            }
            reads.push(FlowRead {
                node: node_id(&connection),
                snapshot: Some(snapshot),
                health: Some(health),
            });
        }
        (members, targets, reads)
    }

    #[test]
    fn the_outgoing_flow_is_the_six_link_adjacency_of_a_three_node_full_mesh() {
        let (members, targets, reads) = full_mesh();
        let flow = replication_flow(&members, &targets, &[], reads, Vec::new());
        let mut links = 0;
        for publisher in 0..3 {
            let objects = &flow[&key(&members[publisher])];
            assert!(objects.peers.is_empty());
            assert_eq!(objects.publications.len(), 1);
            let publication = &objects.publications[0];
            assert_eq!(publication.name, "cx_pub");
            assert_eq!(publication.peers.len(), 2);
            links += publication.peers.len();
            for subscriber in 0..3 {
                if subscriber == publisher {
                    continue;
                }
                let subscription = format!("cx_from_shop_{publisher}_to_shop_{subscriber}");
                let peer = publication.peers.iter().find(|peer| peer.link_id == subscription).expect("the directed peer exists");
                assert_eq!(peer.connection_id, format!("pg{}", subscriber + 1));
                assert_eq!(peer.label, format!("pg{} admin · {subscription}", subscriber + 1));
                assert!(!peer.unknown_relation);
            }
        }
        assert_eq!(links, 6, "each root lists its two outgoing links, not a recursive ownership tree");
    }

    fn one_link_reads(upstream_user: &str, reported_publications: &[&str]) -> (Vec<ClusterMember>, Vec<Target>, Vec<FlowRead>) {
        let members = vec![member("pg1"), member("pg2")];
        let targets = vec![
            target("pg1", "pg1 admin", "postgres", "pg1.internal"),
            target("pg2", "pg2 admin", "postgres", "pg2.internal"),
        ];
        let publisher = FlowRead {
            node: node_id("pg1"),
            snapshot: Some(snapshot("pg1", "pg1.internal", "cluster-1")),
            health: Some(health("postgres")),
        };
        let mut subscriber_snapshot = snapshot("pg2", "pg2.internal", "cluster-2");
        subscriber_snapshot.subscriptions.push(discovery_subscription("sub_a", "pg1.internal", upstream_user));
        let mut subscriber_health = health("postgres");
        subscriber_health.subscriptions.push(health_subscription("sub_a", reported_publications));
        let subscriber = FlowRead {
            node: node_id("pg2"),
            snapshot: Some(subscriber_snapshot),
            health: Some(subscriber_health),
        };
        (members, targets, vec![publisher, subscriber])
    }

    #[test]
    fn an_unknown_publication_relation_stays_a_grey_direct_peer_with_an_editable_suggestion() {
        let (members, targets, reads) = one_link_reads("postgres", &[]);
        let flow = replication_flow(&members, &targets, &[], reads, Vec::new());
        let objects = &flow[&key(&members[0])];
        assert_eq!(objects.publications.len(), 1, "the known publication remains visible");
        assert!(objects.publications[0].peers.is_empty());
        assert_eq!(objects.peers.len(), 1);
        let peer = &objects.peers[0];
        assert!(peer.unknown_relation);
        assert_eq!(peer.suggested_publication.as_deref(), Some("cx_pub"));
        assert_eq!(peer.link_id, "sub_a");
    }

    fn variant_reads() -> (Vec<ClusterMember>, Vec<Target>, Vec<FlowRead>) {
        let members = vec![member("pg1"), member("pg1-admin"), member("pg2")];
        let targets = vec![
            target("pg1", "pg1", "db_owner", "10.0.0.1"),
            target("pg1-admin", "pg1 admin", "postgres", "10.0.0.1"),
            target("pg2", "pg2 admin", "postgres", "10.0.0.2"),
        ];
        let first = FlowRead {
            node: node_id("pg1"),
            snapshot: Some(snapshot("pg1", "10.0.0.1", "cluster-1")),
            health: Some(health("db_owner")),
        };
        let admin = FlowRead {
            node: node_id("pg1-admin"),
            snapshot: Some(snapshot("pg1-admin", "10.0.0.1", "cluster-1")),
            health: Some(health("postgres")),
        };
        let mut subscriber_snapshot = snapshot("pg2", "10.0.0.2", "cluster-2");
        subscriber_snapshot.subscriptions.push(discovery_subscription("sub_a", "10.0.0.1", "postgres"));
        let mut subscriber_health = health("postgres");
        subscriber_health.subscriptions.push(health_subscription("sub_a", &["cx_pub"]));
        let subscriber = FlowRead {
            node: node_id("pg2"),
            snapshot: Some(subscriber_snapshot),
            health: Some(subscriber_health),
        };
        (members, targets, vec![first, admin, subscriber])
    }

    fn assignment(publisher: &str) -> ClusterLinkOverride {
        ClusterLinkOverride {
            publisher: member(publisher),
            subscriber: member("pg2"),
            subscription: "sub_a".to_owned(),
            publication: "cx_pub".to_owned(),
        }
    }

    #[test]
    fn the_exact_conninfo_user_outranks_saved_order_and_the_latest_assignment_wins() {
        let (members, targets, reads) = variant_reads();
        let automatic = replication_flow(&members, &targets, &[], reads.clone(), Vec::new());
        assert!(automatic[&key(&members[0])].publications[0].peers.is_empty());
        assert_eq!(automatic[&key(&members[1])].publications[0].peers[0].label, "pg2 admin · sub_a");

        // Both credentials belong to the detected publisher. The later explicit choice
        // must beat both the older assignment and the automatic exact-user prefill.
        let overrides = vec![assignment("pg1-admin"), assignment("pg1")];
        let assigned = replication_flow(&members, &targets, &overrides, reads, Vec::new());
        assert_eq!(assigned[&key(&members[0])].publications[0].peers[0].label, "pg2 admin · sub_a");
        assert!(assigned[&key(&members[1])].publications[0].peers.is_empty());
    }

    #[test]
    fn sidebar_assignments_survive_group_writes_without_changing_the_replication_body() {
        let dir = std::env::temp_dir().join(format!("tablex-sidebar-assignment-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("app.db");
        let id = create_cluster_record(&db, "shop", vec![node_ref("pg1"), node_ref("pg1-admin"), node_ref("pg2")]).unwrap();
        let before = cluster_record(&db, &id).unwrap().1;
        assign_link_publication_record(&db, &id, assignment("pg1-admin")).unwrap();
        assign_link_publication_record(&db, &id, assignment("pg1")).unwrap();
        let (record, after) = cluster_record(&db, &id).unwrap();
        assert_eq!(after, before, "presentation metadata is not server replication configuration");
        let metadata = sidebar_metadata(&record);
        assert_eq!(metadata.link_publications.len(), 2);
        assert_eq!(metadata.link_publications.last().unwrap().publisher.connection_id, "pg1");
        let encoded = serde_json::to_string(&metadata).unwrap();
        assert!(!encoded.contains("password") && !encoded.contains("secret"));

        let projected = sidebar_clusters(vec![record.clone()]);
        let (members, targets, reads) = variant_reads();
        let flow = replication_flow(&members, &targets, &projected[0].link_publications, reads, Vec::new());
        assert_eq!(flow[&key(&members[0])].publications[0].peers.len(), 1, "the latest saved assignment wins after reload");

        add_cluster_member_record(&db, &id, node_ref("pg3")).unwrap();
        let (record, body) = cluster_record(&db, &id).unwrap();
        assert_eq!(body.nodes.len(), 4);
        assert_eq!(sidebar_metadata(&record).link_publications.len(), 2, "body_json preserves the extension key");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
