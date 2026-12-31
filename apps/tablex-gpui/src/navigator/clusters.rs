//! Sidebar replication clusters are adjacency views over named, non-exclusive
//! `(connection, database)` references. Top-level member rows are the only membership
//! rows. Publications and peer rows below them are outgoing-link references: a peer may
//! appear under several roots without becoming another cluster member.

use std::collections::{HashMap, HashSet};

use super::{LoadRequest, NavigatorNodeId, NavigatorRow, NavigatorState, NodeLoadState, TableItemInfo};

/// One connection reference in a sidebar cluster.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ClusterMember {
    pub connection_id: String,
    pub database: String,
}

/// One map arrow to reveal in the sidebar. An empty subscription list matches a link
/// between the endpoints, which covers engines without named subscriptions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplicationLinkTarget {
    pub cluster: String,
    pub publisher: ClusterMember,
    pub subscriber: ClusterMember,
    pub subscriptions: Vec<String>,
}

/// A user-confirmed publication for a link whose server reads could not establish the
/// relationship. This is presentation metadata, never replication configuration.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ClusterLinkOverride {
    pub publisher: ClusterMember,
    pub subscriber: ClusterMember,
    pub subscription: String,
    pub publication: String,
}

/// The sidebar projection of a saved replication group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarCluster {
    pub id: String,
    pub name: String,
    pub members: Vec<ClusterMember>,
    pub link_publications: Vec<ClusterLinkOverride>,
    /// An in-memory discovery result. It is shown like a saved cluster but must not
    /// be edited, checked, or monitored as though a store record already existed.
    pub temporary: bool,
}

/// One outgoing peer reference. `link_id` is the subscription name for PostgreSQL and
/// can be an address or another stable engine identifier for other engines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplicationPeer {
    pub connection_id: String,
    pub database: String,
    pub link_id: String,
    pub label: String,
    pub detail: String,
    /// Best publication to prefill in the assignment menu when the relation is not
    /// certain. This is a suggestion, never an automatic assignment.
    pub suggested_publication: Option<String>,
    /// The endpoints and subscription are known, but its publication is not. The row
    /// stays visible and grey until the user assigns a publication in the sidebar.
    pub unknown_relation: bool,
}

/// One named publication and the outgoing peer references grouped beneath it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplicationPublication {
    pub name: String,
    pub detail: String,
    pub peers: Vec<ReplicationPeer>,
}

/// The outgoing rows of one member root. `peers` holds direct references for engines
/// without publications and for links whose publication relation is still unknown.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReplicationObjects {
    pub publications: Vec<ReplicationPublication>,
    pub peers: Vec<ReplicationPeer>,
    pub notes: Vec<String>,
}

/// Outgoing rows keyed by `(connection_id, database)` for every root in one cluster.
pub type ReplicationFlow = HashMap<(String, String), ReplicationObjects>;

impl NavigatorNodeId {
    pub fn cluster(id: &str) -> Self {
        Self::Cluster { id: id.to_owned() }
    }

    pub fn cluster_member(cluster: &str, connection: &str, database: &str) -> Self {
        Self::ClusterConnection {
            cluster: cluster.to_owned(),
            connection: connection.to_owned(),
            database: database.to_owned(),
        }
    }

    pub fn cluster_publication(cluster: &str, root_connection: &str, root_database: &str, publication: &str) -> Self {
        Self::ClusterPublication {
            cluster: cluster.to_owned(),
            root_connection: root_connection.to_owned(),
            root_database: root_database.to_owned(),
            publication: publication.to_owned(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn cluster_link(
        cluster: &str,
        root_connection: &str,
        root_database: &str,
        publication: Option<&str>,
        connection: &str,
        database: &str,
        link_id: &str,
    ) -> Self {
        Self::ClusterLink {
            cluster: cluster.to_owned(),
            root_connection: root_connection.to_owned(),
            root_database: root_database.to_owned(),
            publication: publication.map(str::to_owned),
            connection: connection.to_owned(),
            database: database.to_owned(),
            link_id: link_id.to_owned(),
        }
    }
}

impl NavigatorState {
    pub fn cluster(&self, id: &str) -> Option<&SidebarCluster> {
        self.clusters
            .iter()
            .chain(self.temporary_cluster.iter())
            .find(|cluster| cluster.id == id)
    }

    /// Finds the loaded sidebar path of a map arrow. Named subscriptions are tried in
    /// their reported order; without a name, the first matching direct or nested link is
    /// used. The full IDs keep credential variants and repeated peers distinct.
    pub fn replication_link_path(&self, target: &ReplicationLinkTarget) -> Option<Vec<NavigatorNodeId>> {
        fn matches(target: &ReplicationLinkTarget, id: &NavigatorNodeId, subscription: Option<&str>) -> bool {
            let NavigatorNodeId::ClusterLink {
                cluster,
                root_connection,
                root_database,
                connection,
                database,
                link_id,
                ..
            } = id
            else {
                return false;
            };
            cluster == &target.cluster
                && root_connection == &target.publisher.connection_id
                && root_database == &target.publisher.database
                && connection == &target.subscriber.connection_id
                && database == &target.subscriber.database
                && subscription.is_none_or(|subscription| link_id == subscription)
        }

        let cluster = NavigatorNodeId::cluster(&target.cluster);
        let root = NavigatorNodeId::cluster_member(
            &target.cluster,
            &target.publisher.connection_id,
            &target.publisher.database,
        );
        let Some(Some(children)) = self.children.get(&root) else {
            return None;
        };
        let subscriptions: Vec<Option<&str>> = if target.subscriptions.is_empty() {
            vec![None]
        } else {
            target.subscriptions.iter().map(|name| Some(name.as_str())).collect()
        };
        for subscription in subscriptions {
            for child in children {
                if matches(target, child, subscription) {
                    return Some(vec![cluster.clone(), root.clone(), child.clone()]);
                }
                if matches!(child, NavigatorNodeId::ClusterPublication { .. }) {
                    if let Some(Some(links)) = self.children.get(child) {
                        for link in links {
                            if matches(target, link, subscription) {
                                return Some(vec![cluster.clone(), root.clone(), child.clone(), link.clone()]);
                            }
                        }
                    }
                }
            }
        }
        None
    }

    /// Expands one in-memory cluster branch without toggling it closed on a repeat.
    pub fn expand_cluster_branch(&mut self, id: &NavigatorNodeId) {
        debug_assert!(matches!(
            id,
            NavigatorNodeId::Cluster { .. } | NavigatorNodeId::ClusterConnection { .. } | NavigatorNodeId::ClusterPublication { .. }
        ));
        self.expanded.insert(id.clone());
        self.rebuild_visible();
    }

    /// Expands every ancestor of a loaded cluster path and selects its target.
    pub fn reveal_cluster_path(&mut self, path: &[NavigatorNodeId]) -> bool {
        let Some((target, ancestors)) = path.split_last() else {
            return false;
        };
        for id in ancestors {
            self.expanded.insert(id.clone());
        }
        self.rebuild_visible();
        self.select_visible(target, false, false)
    }

    /// Projects or removes the single unsaved discovery result without touching the
    /// saved records. Replacing a draft forgets only its own loaded subtree.
    pub fn set_temporary_cluster(&mut self, cluster: Option<SidebarCluster>) {
        let previous = self.temporary_cluster.take();
        if let Some(previous) = previous {
            let unchanged = cluster.as_ref().is_some_and(|current| {
                current.id == previous.id && current.members == previous.members
            });
            if !unchanged {
                for member in &previous.members {
                    self.forget_subtree(&NavigatorNodeId::cluster_member(
                        &previous.id,
                        &member.connection_id,
                        &member.database,
                    ));
                }
                self.forget_subtree(&NavigatorNodeId::cluster(&previous.id));
            }
        }
        self.temporary_cluster = cluster;
        self.rebuild_visible();
    }

    /// Toggles a cluster or member without starting its ordinary lazy load. The app
    /// coordinates those rows through a health run, whose completion refreshes every
    /// member's publications and subscriptions in one scan.
    pub fn toggle_cluster_branch(&mut self, id: &NavigatorNodeId) -> bool {
        debug_assert!(matches!(id, NavigatorNodeId::Cluster { .. } | NavigatorNodeId::ClusterConnection { .. }));
        let expanded = !self.expanded.contains(id);
        if expanded {
            self.expanded.insert(id.clone());
        } else {
            self.expanded.remove(id);
        }
        self.rebuild_visible();
        expanded
    }

    /// Starts one background scan for a cluster without expanding its sidebar rows.
    /// The dispatcher reads every member and applies the resulting flow to every root.
    pub fn refresh_replication_cluster(&mut self, id: &str) -> Option<LoadRequest> {
        let member = self.cluster(id).filter(|cluster| !cluster.temporary)?.members.first()?.clone();
        let root = NavigatorNodeId::cluster_member(id, &member.connection_id, &member.database);
        match self.load_states.get(&root) {
            Some(NodeLoadState::Loaded | NodeLoadState::Loading) => self.reload_children(&root),
            Some(NodeLoadState::Failed(_)) => {
                self.load_states.remove(&root);
                self.begin_background_load(&root)
            }
            None => self.begin_background_load(&root),
        }
    }

    /// Replaces the projection after the replication store changes. Membership edits
    /// invalidate the old roots' outgoing rows; renames and sidebar-only link
    /// assignments keep them. Removed members never leave cached rows behind.
    pub fn set_clusters(&mut self, clusters: Vec<SidebarCluster>) {
        let old = std::mem::take(&mut self.clusters);
        for previous in &old {
            let current = clusters.iter().find(|cluster| cluster.id == previous.id);
            if current.map(|cluster| &cluster.members) != Some(&previous.members) {
                for member in &previous.members {
                    self.forget_subtree(&NavigatorNodeId::cluster_member(
                        &previous.id,
                        &member.connection_id,
                        &member.database,
                    ));
                }
            }
            if current.is_none() {
                self.expanded.remove(&NavigatorNodeId::cluster(&previous.id));
            }
        }
        self.clusters = clusters;
        self.rebuild_visible();
    }

    /// Saved clusters as top-level rows, after Bookmarks and before projects and directories.
    pub(super) fn append_clusters(&self, rows: &mut Vec<NavigatorRow>, visited: &mut HashSet<NavigatorNodeId>) {
        if self.search_active() || (self.clusters.is_empty() && self.temporary_cluster.is_none()) {
            return;
        }
        for cluster in self.clusters.iter().chain(self.temporary_cluster.iter()) {
            let id = NavigatorNodeId::cluster(&cluster.id);
            let expanded = self.expanded.contains(&id);
            rows.push(NavigatorRow {
                id: id.clone(),
                label: cluster.name.clone(),
                depth: 0,
                expandable: true,
                expanded,
                load: None,
                disabled: false,
            });
            if !expanded {
                continue;
            }
            for member in &cluster.members {
                let id = NavigatorNodeId::cluster_member(&cluster.id, &member.connection_id, &member.database);
                let saved = self.connection(&member.connection_id);
                let name = saved.map(|saved| saved.name.as_str()).unwrap_or(&member.connection_id);
                let loaded = matches!(self.load_states.get(&id), Some(NodeLoadState::Loaded));
                let has_children = self.children.get(&id).is_some_and(|children| {
                    children.as_ref().is_some_and(|children| !children.is_empty())
                });
                let expandable = saved.is_some_and(|saved| {
                    saved.kind == crate::connections::ConnectionKind::Postgres && !saved.disabled
                }) && (!loaded || has_children);
                let member_expanded = expandable && self.expanded.contains(&id);
                rows.push(NavigatorRow {
                    id: id.clone(),
                    label: format!("{name} · {}", member.database),
                    depth: 1,
                    expandable,
                    expanded: member_expanded,
                    load: self.load_states.get(&id).cloned(),
                    disabled: saved.is_none_or(|saved| saved.disabled),
                });
                if member_expanded {
                    self.append_cluster_children(&id, 2, rows, visited);
                }
            }
        }
    }

    /// Loaded publication and peer references. Links are leaves by construction, so a
    /// cyclic graph cannot recursively expand forever.
    fn append_cluster_children(
        &self,
        parent: &NavigatorNodeId,
        depth: usize,
        rows: &mut Vec<NavigatorRow>,
        visited: &mut HashSet<NavigatorNodeId>,
    ) {
        if !visited.insert(parent.clone()) {
            return;
        }
        if let Some(Some(children)) = self.children.get(parent) {
            for child in children {
                let label = self.labels.get(child).cloned().unwrap_or_else(|| super::default_label(child));
                let expandable = matches!(child, NavigatorNodeId::ClusterPublication { .. })
                    && self.children.get(child).is_some_and(|children| {
                        children.as_ref().is_some_and(|children| !children.is_empty())
                    });
                let expanded = expandable && self.expanded.contains(child);
                rows.push(NavigatorRow {
                    id: child.clone(),
                    label,
                    depth,
                    expandable,
                    expanded,
                    load: self.load_states.get(child).cloned(),
                    disabled: self.replication_unknown_relations.contains(child),
                });
                if expanded {
                    self.append_cluster_children(child, depth + 1, rows, visited);
                }
            }
        }
        visited.remove(parent);
    }

    /// Applies discovery objects directly to the temporary cluster, without a load
    /// request or a saved-cluster health generation.
    pub fn apply_temporary_replication_flow(&mut self, cluster: &str, flow: ReplicationFlow) {
        let Some(members) = self
            .cluster(cluster)
            .filter(|cluster| cluster.temporary)
            .map(|cluster| cluster.members.clone())
        else {
            return;
        };
        for member in members {
            let key = (member.connection_id.clone(), member.database.clone());
            let objects = flow.get(&key).cloned().unwrap_or_default();
            self.replace_flow_root(cluster, &member, objects);
        }
        self.rebuild_visible();
    }

    /// Applies one cluster scan to every root. Surviving publication/link IDs keep
    /// their expansion and selection; stale rows are forgotten recursively.
    pub fn apply_replication_flow(&mut self, request: &LoadRequest, generation: u64, flow: ReplicationFlow) {
        let LoadRequest::Replication { cluster, .. } = request else {
            return;
        };
        let parent = request.parent_id();
        if self.load_generations.get(&parent).copied() != Some(generation) {
            return;
        }
        let Some(members) = self.cluster(cluster).map(|cluster| cluster.members.clone()) else {
            return;
        };
        // The app completes the common load bookkeeping with an empty placeholder so
        // the old rows stay alive until this flow replaces them. Finish the reload
        // bookkeeping here without running the generic empty-child deletion.
        self.reloading.remove(&parent);
        self.pending_filters.remove(&parent);
        self.search_filters.remove(&parent);
        self.truncated_groups.remove(&parent);
        self.catalog_revision += 1;
        for member in members {
            let key = (member.connection_id.clone(), member.database.clone());
            let objects = flow.get(&key).cloned().unwrap_or_default();
            self.replace_flow_root(cluster, &member, objects);
        }
        self.rebuild_visible();
    }

    fn replace_flow_root(&mut self, cluster: &str, member: &ClusterMember, objects: ReplicationObjects) {
        let root = NavigatorNodeId::cluster_member(cluster, &member.connection_id, &member.database);
        let mut root_children = Vec::new();
        for publication in &objects.publications {
            let id = NavigatorNodeId::cluster_publication(
                cluster,
                &member.connection_id,
                &member.database,
                &publication.name,
            );
            root_children.push(id.clone());
            self.labels.insert(id.clone(), publication.name.clone());
            self.table_items.insert(
                id.clone(),
                TableItemInfo {
                    detail: publication.detail.clone(),
                    definition: None,
                },
            );
            let peer_ids = publication
                .peers
                .iter()
                .map(|peer| self.insert_peer(cluster, member, Some(&publication.name), peer))
                .collect::<Vec<_>>();
            self.sync_flow_children(&id, peer_ids);
        }
        for peer in &objects.peers {
            root_children.push(self.insert_peer(cluster, member, None, peer));
        }
        self.sync_flow_children(&root, root_children);
        self.load_states.insert(root.clone(), NodeLoadState::Loaded);
        if objects.notes.is_empty() {
            self.table_items.remove(&root);
        } else {
            self.table_items.insert(
                root,
                TableItemInfo {
                    detail: objects.notes.join(" · "),
                    definition: None,
                },
            );
        }
    }

    fn insert_peer(
        &mut self,
        cluster: &str,
        root: &ClusterMember,
        publication: Option<&str>,
        peer: &ReplicationPeer,
    ) -> NavigatorNodeId {
        let id = NavigatorNodeId::cluster_link(
            cluster,
            &root.connection_id,
            &root.database,
            publication,
            &peer.connection_id,
            &peer.database,
            &peer.link_id,
        );
        self.labels.insert(id.clone(), peer.label.clone());
        self.table_items.insert(
            id.clone(),
            TableItemInfo {
                detail: peer.detail.clone(),
                definition: None,
            },
        );
        if peer.unknown_relation {
            self.replication_unknown_relations.insert(id.clone());
        } else {
            self.replication_unknown_relations.remove(&id);
        }
        if let Some(suggestion) = &peer.suggested_publication {
            self.replication_link_suggestions.insert(id.clone(), suggestion.clone());
        } else {
            self.replication_link_suggestions.remove(&id);
        }
        id
    }

    fn sync_flow_children(&mut self, parent: &NavigatorNodeId, children: Vec<NavigatorNodeId>) {
        let old = self.children.get(parent).cloned().flatten().unwrap_or_default();
        let kept: HashSet<_> = children.iter().collect();
        for id in old.into_iter().filter(|id| !kept.contains(id)) {
            self.forget_subtree(&id);
        }
        self.children.insert(parent.clone(), Some(children));
    }

    /// Best publication to prefill for one uncertain link.
    pub fn replication_link_suggestion(&self, id: &NavigatorNodeId) -> Option<&str> {
        self.replication_link_suggestions.get(id).map(String::as_str)
    }

    /// Publication names available for the assignment menu of one root.
    pub fn cluster_publication_names(&self, cluster: &str, root_connection: &str, root_database: &str) -> Vec<String> {
        let root = NavigatorNodeId::cluster_member(cluster, root_connection, root_database);
        self.children
            .get(&root)
            .cloned()
            .flatten()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|id| match id {
                NavigatorNodeId::ClusterPublication { publication, .. } => Some(publication),
                _ => None,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(connection: &str) -> ClusterMember {
        ClusterMember { connection_id: connection.to_owned(), database: "shop".to_owned() }
    }

    fn peer(connection: &str, link_id: &str, unknown_relation: bool) -> ReplicationPeer {
        ReplicationPeer {
            connection_id: connection.to_owned(),
            database: "shop".to_owned(),
            link_id: link_id.to_owned(),
            label: format!("{connection} admin · {link_id}"),
            detail: String::new(),
            suggested_publication: unknown_relation.then(|| "cx_pub".to_owned()),
            unknown_relation,
        }
    }

    fn publication(name: &str, peers: Vec<ReplicationPeer>) -> ReplicationPublication {
        ReplicationPublication { name: name.to_owned(), detail: String::new(), peers }
    }

    #[test]
    fn publication_and_link_ids_are_path_aware_and_links_never_recurse() {
        let mut state = NavigatorState::default();
        let first = member("pg1");
        let second = member("pg2");
        state.replace_flow_root(
            "cluster",
            &first,
            ReplicationObjects {
                publications: vec![publication("cx_pub", vec![peer("pg2", "sub_a", false)])],
                ..Default::default()
            },
        );
        state.replace_flow_root(
            "cluster",
            &second,
            ReplicationObjects {
                publications: vec![publication("cx_pub", vec![peer("pg1", "sub_b", false)])],
                ..Default::default()
            },
        );
        let first_publication = NavigatorNodeId::cluster_publication("cluster", "pg1", "shop", "cx_pub");
        let second_publication = NavigatorNodeId::cluster_publication("cluster", "pg2", "shop", "cx_pub");
        let first_link = NavigatorNodeId::cluster_link("cluster", "pg1", "shop", Some("cx_pub"), "pg2", "shop", "sub_a");
        let second_link = NavigatorNodeId::cluster_link("cluster", "pg2", "shop", Some("cx_pub"), "pg1", "shop", "sub_b");
        assert_ne!(first_publication, second_publication, "the same publication name on two roots cannot collide");
        assert_ne!(first_link, second_link, "a peer repeated under another root keeps its full path");
        assert_eq!(state.children.get(&first_publication).unwrap().as_ref().unwrap(), &vec![first_link.clone()]);
        assert_eq!(state.children.get(&second_publication).unwrap().as_ref().unwrap(), &vec![second_link.clone()]);

        let mut rows = Vec::new();
        state.append_cluster_children(&first_link, 5, &mut rows, &mut HashSet::new());
        assert!(rows.is_empty(), "a bidirectional peer is a leaf, not another expandable owner");
        state.append_cluster_children(&first_publication, 3, &mut rows, &mut HashSet::new());
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].expandable);
        assert!(!rows[0].disabled);
    }

    #[test]
    fn unknown_and_direct_peers_are_visible_without_a_publication_folder() {
        let mut state = NavigatorState::default();
        let root = member("pg1");
        let root_id = NavigatorNodeId::cluster_member("cluster", "pg1", "shop");
        state.replace_flow_root(
            "cluster",
            &root,
            ReplicationObjects {
                peers: vec![peer("pg2", "sub_unknown", true), peer("pg3", "replica-address", false)],
                ..Default::default()
            },
        );
        let unknown = NavigatorNodeId::cluster_link("cluster", "pg1", "shop", None, "pg2", "shop", "sub_unknown");
        let direct = NavigatorNodeId::cluster_link("cluster", "pg1", "shop", None, "pg3", "shop", "replica-address");
        assert_eq!(state.children.get(&root_id).unwrap().as_ref().unwrap(), &vec![unknown.clone(), direct.clone()]);
        assert!(state.replication_unknown_relations.contains(&unknown));
        assert_eq!(state.replication_link_suggestion(&unknown), Some("cx_pub"));
        let mut rows = Vec::new();
        state.append_cluster_children(&root_id, 3, &mut rows, &mut HashSet::new());
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().find(|row| row.id == unknown).unwrap().disabled);
        let direct_row = rows.iter().find(|row| row.id == direct).unwrap();
        assert!(!direct_row.disabled);
        assert!(!direct_row.expandable);
    }

    #[test]
    fn map_arrow_paths_resolve_named_direct_and_reverse_links() {
        let mut state = NavigatorState::default();
        let first = member("pg1");
        let second = member("pg2");
        state.replace_flow_root(
            "cluster",
            &first,
            ReplicationObjects {
                publications: vec![publication("cx_pub", vec![peer("pg2", "sub_a", false)])],
                peers: vec![peer("pg3", "replica-address", false)],
                notes: Vec::new(),
            },
        );
        state.replace_flow_root(
            "cluster",
            &second,
            ReplicationObjects {
                publications: vec![publication("cx_pub", vec![peer("pg1", "sub_b", false)])],
                ..Default::default()
            },
        );
        let target = |publisher: &str, subscriber: &str, subscriptions: &[&str]| ReplicationLinkTarget {
            cluster: "cluster".into(),
            publisher: member(publisher),
            subscriber: member(subscriber),
            subscriptions: subscriptions.iter().map(|name| (*name).to_owned()).collect(),
        };
        let cluster = NavigatorNodeId::cluster("cluster");
        let first_root = NavigatorNodeId::cluster_member("cluster", "pg1", "shop");
        let publication = NavigatorNodeId::cluster_publication("cluster", "pg1", "shop", "cx_pub");
        let named = NavigatorNodeId::cluster_link("cluster", "pg1", "shop", Some("cx_pub"), "pg2", "shop", "sub_a");
        assert_eq!(
            state.replication_link_path(&target("pg1", "pg2", &["sub_a"])),
            Some(vec![cluster.clone(), first_root.clone(), publication.clone(), named.clone()])
        );
        assert_eq!(
            state.replication_link_path(&target("pg1", "pg2", &[])),
            Some(vec![cluster.clone(), first_root.clone(), publication, named]),
            "an older map without names still resolves its unique endpoint pair"
        );
        let direct = NavigatorNodeId::cluster_link("cluster", "pg1", "shop", None, "pg3", "shop", "replica-address");
        assert_eq!(
            state.replication_link_path(&target("pg1", "pg3", &[])),
            Some(vec![cluster.clone(), first_root, direct]),
            "an engine without publications uses the direct peer row"
        );
        let second_root = NavigatorNodeId::cluster_member("cluster", "pg2", "shop");
        let second_publication = NavigatorNodeId::cluster_publication("cluster", "pg2", "shop", "cx_pub");
        let reverse = NavigatorNodeId::cluster_link("cluster", "pg2", "shop", Some("cx_pub"), "pg1", "shop", "sub_b");
        assert_eq!(
            state.replication_link_path(&target("pg2", "pg1", &["sub_b"])),
            Some(vec![cluster, second_root, second_publication, reverse]),
            "the reverse arc keeps its own publisher root"
        );
    }

    #[test]
    fn a_soft_flow_refresh_preserves_surviving_state_and_forgets_stale_rows() {
        let mut state = NavigatorState::default();
        let root = member("pg1");
        let root_id = NavigatorNodeId::cluster_member("cluster", "pg1", "shop");
        let publication_id = NavigatorNodeId::cluster_publication("cluster", "pg1", "shop", "cx_pub");
        let link_id = NavigatorNodeId::cluster_link("cluster", "pg1", "shop", Some("cx_pub"), "pg2", "shop", "sub_a");
        let objects = ReplicationObjects {
            publications: vec![publication("cx_pub", vec![peer("pg2", "sub_a", false)])],
            ..Default::default()
        };
        state.replace_flow_root("cluster", &root, objects.clone());
        state.expanded.insert(publication_id.clone());
        state.selected = Some(link_id.clone());
        state.replace_flow_root("cluster", &root, objects);
        assert!(state.expanded.contains(&publication_id));
        assert_eq!(state.selected, Some(link_id.clone()));

        state.replace_flow_root("cluster", &root, ReplicationObjects::default());
        assert!(state.children.get(&root_id).unwrap().as_ref().unwrap().is_empty());
        assert!(!state.table_items.contains_key(&publication_id));
        assert!(!state.table_items.contains_key(&link_id));
        assert!(!state.expanded.contains(&publication_id));
        assert_eq!(state.selected, None);
    }
}
