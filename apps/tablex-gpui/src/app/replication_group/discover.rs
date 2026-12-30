//! Explicit, read-only discovery from one selected database.
//!
//! The driver returns one node's snapshot. This module turns that snapshot into a
//! temporary display model: reported peers are grey and unbound, and no address,
//! slot, conninfo, or login is matched to a saved connection. Explicit node reads
//! rebuild the display from the union of read snapshots; Save writes only the
//! currently resolved topology.

pub(in crate::app) use engine_replication::discover::*;

use std::collections::BTreeSet;

use super::model::{GroupBody, LinkName, NodeId, NodeRef, Pair, Target, Topology};
use crate::app::dashboard::DashSession;
use crate::sql_account::catalog::ReadError;

/// Reads the one explicitly selected node through `replication.discovery`. Blocking:
/// call off the UI thread. There is no linked SQL fallback and no peer connection open.
pub(in crate::app) fn snapshot_of(
    session: &mut dyn DashSession,
    node: NodeId,
    notes: &mut Vec<String>,
) -> Result<NodeSnapshot, ReadError> {
    let request = serde_json::to_value(DiscoverRequest { node })
        .map_err(|error| ReadError::Malformed(format!("the discovery request did not serialize: {error}")))?;
    let reply = session
        .driver_replication_discover(&request)
        .ok_or_else(|| ReadError::Malformed("the session's driver does not serve replication.discovery".into()))?;
    reply.and_then(|value| snapshot_from_driver(value, notes))
}

/// Parses the driver's reply and rejects an essential partial read. Optional notes
/// remain available to the caller even when the snapshot is rejected.
pub(in crate::app) fn snapshot_from_driver(value: serde_json::Value, notes: &mut Vec<String>) -> Result<NodeSnapshot, ReadError> {
    let reply: DiscoverReply = serde_json::from_value(value)
        .map_err(|error| ReadError::Malformed(format!("the driver's discovery reply did not parse: {error}")))?;
    notes.extend(reply.notes);
    if reply.snapshot.read_failed {
        return Err(ReadError::Failed("one or more essential discovery reads failed; see the scan notes".to_string()));
    }
    Ok(reply.snapshot)
}

pub(in crate::app) const SEED_KEY: &str = "seed";

/// One displayed node. `key` is temporary scan state, never a saved connection id.
/// `binding` exists only after the user explicitly chose a saved connection.
#[derive(Debug, Clone)]
pub(in crate::app) struct ScanNode {
    pub(in crate::app) key: String,
    pub(in crate::app) name: String,
    pub(in crate::app) database: String,
    /// Sanitized non-secret endpoint fields reported by the seed, for display only.
    pub(in crate::app) reported: Option<Conninfo>,
    /// Earlier display hints retained so an explicit join survives later rebuilds.
    reported_aliases: Vec<Conninfo>,
    /// Complete sender rows preserved when proven display boxes are merged.
    pub(in crate::app) senders: Vec<SenderSnapshot>,
    pub(in crate::app) binding: Option<NodeId>,
    /// Present only after the initial seed read or an explicit read of this box.
    pub(in crate::app) snapshot: Option<NodeSnapshot>,
    pub(in crate::app) read_failed: bool,
    pub(in crate::app) error: Option<String>,
}

impl ScanNode {
    /// The node id used by the diagram. Remote boxes keep their temporary key even
    /// after binding, so changing a Select never changes the map's identity.
    pub(in crate::app) fn diagram_id(&self) -> NodeId {
        NodeId { connection_id: self.key.clone(), database: self.database.clone() }
    }

    pub(in crate::app) fn readable(&self) -> bool {
        self.snapshot.as_ref().is_some_and(|snapshot| !snapshot.read_failed) && !self.read_failed
    }

    fn remember_reported(&mut self, reported: Conninfo) {
        if !self.reported_aliases.contains(&reported) {
            self.reported_aliases.push(reported);
        }
    }
}

fn compatible_optional_field(first: &Option<String>, second: &Option<String>) -> bool {
    match (first, second) {
        (Some(first), Some(second)) => first == second,
        _ => true,
    }
}

/// Ports compare like the other optional fields: two known ports must agree, while an
/// unknown port contradicts nothing. A sender row has no listening port to report (its
/// client port is ephemeral), so host-only sender endpoints stay mergeable.
fn compatible_optional_port(first: Option<u16>, second: Option<u16>) -> bool {
    match (first, second) {
        (Some(first), Some(second)) => first == second,
        _ => true,
    }
}

/// Display-only endpoint compatibility. Unknown fields stay compatible, but explicit
/// conflicts never merge. This does not infer a saved-connection identity.
fn compatible_endpoints(first: &Conninfo, second: &Conninfo) -> bool {
    let (Some(first_host), Some(second_host)) = (first.host.as_deref(), second.host.as_deref()) else {
        return false;
    };
    let first_host = host_addr(first_host);
    let second_host = host_addr(second_host);
    !first_host.is_empty()
        && !second_host.is_empty()
        && first_host == second_host
        && compatible_optional_port(first.port, second.port)
        && compatible_optional_field(&first.dbname, &second.dbname)
        && compatible_optional_field(&first.user, &second.user)
}

fn compatible_reported_nodes(first: &ScanNode, second: &ScanNode) -> bool {
    let (Some(first), Some(second)) = (first.reported.as_ref(), second.reported.as_ref()) else {
        return false;
    };
    compatible_endpoints(first, second)
}

/// An alias proof may overcome a host-name/IP difference, never an explicit
/// port, database, or login conflict.
fn compatible_alias_endpoints(first: &ScanNode, second: &ScanNode) -> bool {
    let (Some(first), Some(second)) = (first.reported.as_ref(), second.reported.as_ref()) else {
        return false;
    };
    let (Some(first_host), Some(second_host)) = (first.host.as_deref(), second.host.as_deref()) else {
        return false;
    };
    !host_addr(first_host).is_empty()
        && !host_addr(second_host).is_empty()
        && compatible_optional_port(first.port, second.port)
        && compatible_optional_field(&first.dbname, &second.dbname)
        && compatible_optional_field(&first.user, &second.user)
}

fn conflicting_port_db_user(first: &Conninfo, second: &Conninfo) -> bool {
    let port_conflict = matches!((first.port, second.port), (Some(first), Some(second)) if first != second);
    port_conflict
        || !compatible_optional_field(&first.dbname, &second.dbname)
        || !compatible_optional_field(&first.user, &second.user)
}

/// Hostname/IP aliases need reciprocal proof; they are not hard conflicts.
fn conflicting_host(node: &ScanNode, reported: &Conninfo) -> bool {
    let Some(actual) = node.reported.as_ref() else {
        return false;
    };
    match (reported.host.as_deref(), actual.host.as_deref()) {
        (Some(reported), Some(actual)) => host_addr(reported) != host_addr(actual),
        _ => false,
    }
}

/// Port, database, and login conflicts are hard vetoes. Missing fields remain
/// unknown rather than being treated as evidence of a match.
fn conflicting_reported_endpoint(node: &ScanNode, reported: &Conninfo) -> bool {
    node.reported.as_ref().is_some_and(|actual| conflicting_port_db_user(reported, actual))
}

fn subscription_report_name(subscription: &SubSnapshot, name: &str) -> bool {
    !name.trim().is_empty()
        && (subscription.name == name || subscription.slot_name.as_deref() == Some(name))
}

fn sender_report_name(sender: &SenderSnapshot, name: &str) -> bool {
    !name.trim().is_empty()
        && (sender.application_name.as_deref() == Some(name) || sender.slot_name.as_deref() == Some(name))
}

/// The peer a sender row points at, for display and endpoint evidence. The client
/// port is the replication connection's ephemeral source port, not the peer's
/// listening port, so it is deliberately not part of the endpoint: comparing it
/// with saved endpoints invents port conflicts and matches.
fn sender_endpoint(sender: &SenderSnapshot) -> Conninfo {
    Conninfo {
        host: sender.client_addr.clone(),
        port: None,
        dbname: None,
        user: None,
    }
}

/// Worker state is health evidence, not identity. Explicitly joined sender aliases
/// therefore keep matching when streaming changes to catchup or another worker state,
/// and when a reconnect gives the same logical sender a new ephemeral client port.
fn same_sender_identity(first: &SenderSnapshot, second: &SenderSnapshot) -> bool {
    first.slot_name == second.slot_name
        && first.application_name == second.application_name
        && first.client_addr == second.client_addr
}

/// A successful read confirms the endpoint of the explicitly selected node. Use it
/// to correct a stale grey-box hint (including a box assigned in the wrong position),
/// without inferring any other saved connection's identity.
fn refresh_reported_after_read(node: &mut ScanNode, snapshot: &NodeSnapshot) {
    let Some(host) = snapshot.server_addr.as_deref().map(host_addr).filter(|host| !host.is_empty()) else {
        return;
    };
    let actual = Conninfo {
        host: Some(host.to_string()),
        port: snapshot.server_port,
        dbname: None,
        user: None,
    };
    let previous = node.reported.clone();
    let compatible = previous.as_ref().map_or(true, |reported| {
        let host_matches = match (&reported.host, &actual.host) {
            (Some(first), Some(second)) => host_addr(first) == host_addr(second),
            _ => true,
        };
        let port_matches = match (reported.port, actual.port) {
            (Some(first), Some(second)) => first == second,
            _ => true,
        };
        host_matches && port_matches
    });
    if !compatible {
        if let Some(previous) = previous {
            node.remember_reported(previous);
        }
        node.reported = Some(actual);
        node.senders.clear();
        return;
    }
    let mut reported = previous.clone().unwrap_or_default();
    let changed = reported.host != actual.host || (actual.port.is_some() && reported.port != actual.port);
    if changed {
        if let Some(previous) = previous {
            node.remember_reported(previous);
        }
    }
    reported.host = actual.host;
    if actual.port.is_some() {
        reported.port = actual.port;
    }
    node.reported = Some(reported);
}

/// One directed relation in the temporary display graph. `resolved` is presentation
/// state and the input to an explicit direct Save; it never writes storage by itself.
#[derive(Debug, Clone)]
pub(in crate::app) struct ScanLink {
    pub(in crate::app) publisher: String,
    pub(in crate::app) subscriber: String,
    pub(in crate::app) subscription: String,
    pub(in crate::app) publications: Vec<String>,
    pub(in crate::app) resolved: bool,
    /// Display deduplication is not proof: ambiguous automatic reports stay
    /// unresolved even when both displayed boxes happen to be readable.
    allow_resolution: bool,
    /// An explicit user join dominates later automatic conflict evidence.
    resolution_explicit: bool,
    /// Rebuild generation that last confirmed this directed report. Older links
    /// remain available as matching evidence until the union pass finishes.
    generation: u64,
}

impl ScanLink {
    fn apply_resolution(&mut self, evidence: ResolutionEvidence) {
        match evidence {
            ResolutionEvidence::Explicit => {
                self.allow_resolution = true;
                self.resolution_explicit = true;
            }
            ResolutionEvidence::Automatic(allow) => {
                if !self.resolution_explicit {
                    self.allow_resolution &= allow;
                }
            }
            ResolutionEvidence::Conflict => {
                if !self.resolution_explicit {
                    self.allow_resolution = false;
                }
            }
        }
    }

    fn merge_resolution(&mut self, other: &ScanLink) {
        if other.resolution_explicit {
            self.allow_resolution = true;
            self.resolution_explicit = true;
        } else if !self.resolution_explicit {
            self.allow_resolution &= other.allow_resolution;
        }
    }
}

fn resolution_conflict_key(first: &str, second: &str, subscription: &str) -> (String, String, String) {
    if first <= second {
        (first.to_string(), second.to_string(), subscription.to_string())
    } else {
        (second.to_string(), first.to_string(), subscription.to_string())
    }
}

#[derive(Debug, Clone, Copy)]
enum ResolutionEvidence {
    Automatic(bool),
    Conflict,
    Explicit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CompletionMatch {
    One(String),
    Conflict(String),
    Ambiguous,
    None,
}

fn completion_match(keys: BTreeSet<String>) -> CompletionMatch {
    match keys.len() {
        0 => CompletionMatch::None,
        1 => CompletionMatch::One(keys.into_iter().next().expect("one key")),
        _ => CompletionMatch::Ambiguous,
    }
}

fn merge_completion_evidence(name: CompletionMatch, endpoint: CompletionMatch) -> CompletionMatch {
    match (name, endpoint) {
        (CompletionMatch::Conflict(_), _) | (_, CompletionMatch::Conflict(_)) => CompletionMatch::Ambiguous,
        (CompletionMatch::Ambiguous, _) | (_, CompletionMatch::Ambiguous) => CompletionMatch::Ambiguous,
        (CompletionMatch::One(name), CompletionMatch::One(endpoint)) if name != endpoint => CompletionMatch::Ambiguous,
        (CompletionMatch::One(key), _) | (_, CompletionMatch::One(key)) => CompletionMatch::One(key),
        (CompletionMatch::None, CompletionMatch::None) => CompletionMatch::None,
    }
}

fn sender_matches(subscription: &SubSnapshot, sender: &SenderSnapshot) -> bool {
    let application = !subscription.name.trim().is_empty()
        && sender.application_name.as_deref() == Some(subscription.name.as_str());
    let slot = match (subscription.slot_name.as_deref(), sender.slot_name.as_deref()) {
        (Some(subscription), Some(sender)) => !subscription.is_empty() && subscription == sender,
        _ => false,
    };
    application || slot
}

fn subscription_matches(subscription: &SubSnapshot, sender: &SenderSnapshot) -> bool {
    let application = sender.application_name.as_deref().is_some_and(|name| {
        !name.trim().is_empty() && name == subscription.name
    });
    let slot = match (subscription.slot_name.as_deref(), sender.slot_name.as_deref()) {
        (Some(subscription), Some(sender)) => !sender.is_empty() && subscription == sender,
        _ => false,
    };
    application || slot
}

/// Alias merging may use the usual name/slot evidence, but two different
/// non-empty slots are conflicting evidence even when their application names agree.
fn reciprocal_sender_matches(subscription: &SubSnapshot, sender: &SenderSnapshot) -> bool {
    if let (Some(subscription_slot), Some(sender_slot)) =
        (subscription.slot_name.as_deref(), sender.slot_name.as_deref())
    {
        if !subscription_slot.is_empty() && !sender_slot.is_empty() && subscription_slot != sender_slot {
            return false;
        }
    }
    sender_matches(subscription, sender)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum DraftError {
    Empty,
    Invalid,
}

#[derive(Debug, Clone)]
pub(in crate::app) struct ScanTopology {
    pub(in crate::app) body: GroupBody,
    pub(in crate::app) link_names: Vec<LinkName>,
}

/// Report evidence that the user explicitly joined to one saved binding. These
/// aliases are temporary scan state, never inferred peer identity or stored metadata.
#[derive(Debug, Clone)]
struct ExplicitBindingAlias {
    binding: NodeId,
    reported: Vec<Conninfo>,
    senders: Vec<SenderSnapshot>,
}

/// The temporary result of scanning one seed. Assigning a box reads only that
/// connection; all readable snapshots then form the display union without opening
/// another saved connection or writing storage.
#[derive(Debug, Clone)]
pub(in crate::app) struct Scan {
    pub(in crate::app) name: String,
    pub(in crate::app) seed: NodeId,
    pub(in crate::app) nodes: Vec<ScanNode>,
    pub(in crate::app) links: Vec<ScanLink>,
    pub(in crate::app) notes: Vec<String>,
    next_remote: usize,
    generation: u64,
    explicit_aliases: Vec<ExplicitBindingAlias>,
    /// Grey box keys whose identity the user confirmed by reading them. This is
    /// deliberately key-based: it must not rewrite other reports to that node.
    confirmed_keys: BTreeSet<String>,
    /// Hard endpoint conflicts by undirected endpoint pair and subscription.
    /// Display candidates remain independent; resolution checks this set too.
    resolution_conflicts: BTreeSet<(String, String, String)>,
}

impl Scan {
    pub(in crate::app) fn new(target: &Target) -> Self {
        let seed = NodeId { connection_id: target.connection_id.clone(), database: target.database.clone() };
        Self {
            name: target.name.clone(),
            seed: seed.clone(),
            nodes: vec![ScanNode {
                key: SEED_KEY.to_string(),
                name: target.name.clone(),
                database: target.database.clone(),
                reported: None,
                reported_aliases: Vec::new(),
                senders: Vec::new(),
                binding: Some(seed),
                snapshot: None,
                read_failed: false,
                error: None,
            }],
            links: Vec::new(),
            notes: Vec::new(),
            next_remote: 0,
            generation: 0,
            explicit_aliases: Vec::new(),
            confirmed_keys: BTreeSet::new(),
            resolution_conflicts: BTreeSet::new(),
        }
    }

    pub(in crate::app) fn node(&self, key: &str) -> Option<&ScanNode> {
        self.nodes.iter().find(|node| node.key == key)
    }

    pub(in crate::app) fn node_mut(&mut self, key: &str) -> Option<&mut ScanNode> {
        self.nodes.iter_mut().find(|node| node.key == key)
    }

    /// Finds the unique current node for report evidence the user explicitly joined.
    /// Multiple current nodes with that binding remain ambiguous and return None.
    fn explicit_alias_key(&self, matches: impl Fn(&ExplicitBindingAlias) -> bool) -> Option<String> {
        let mut keys = self
            .nodes
            .iter()
            .filter(|node| {
                node.binding.as_ref().is_some_and(|binding| {
                    self.explicit_aliases
                        .iter()
                        .any(|alias| &alias.binding == binding && matches(alias))
                })
            })
            .map(|node| node.key.as_str());
        let first = keys.next()?;
        if keys.next().is_some() {
            None
        } else {
            Some(first.to_string())
        }
    }

    fn record_explicit_alias(&mut self, binding: &NodeId, reported: Vec<Conninfo>, senders: Vec<SenderSnapshot>) {
        if reported.is_empty() && senders.is_empty() {
            return;
        }
        let index = self
            .explicit_aliases
            .iter()
            .position(|alias| &alias.binding == binding)
            .unwrap_or_else(|| {
                self.explicit_aliases.push(ExplicitBindingAlias {
                    binding: binding.clone(),
                    reported: Vec::new(),
                    senders: Vec::new(),
                });
                self.explicit_aliases.len() - 1
            });
        let alias = &mut self.explicit_aliases[index];
        for reported in reported {
            if !alias.reported.contains(&reported) {
                alias.reported.push(reported);
            }
        }
        for sender in senders {
            if !alias.senders.iter().any(|existing| same_sender_identity(existing, &sender)) {
                alias.senders.push(sender);
            }
        }
    }

    /// Applies the initial seed reply and creates grey display nodes for its directly
    /// reported subscriptions and active logical senders. This is called once for a
    /// new Scan. Later explicitly assigned reads use `apply_remote_snapshot`.
    pub(in crate::app) fn apply_seed_snapshot(&mut self, snapshot: NodeSnapshot, notes: Vec<String>) {
        self.notes.extend(notes);
        self.nodes.truncate(1);
        self.links.clear();
        self.next_remote = 0;
        self.explicit_aliases.clear();
        self.confirmed_keys.clear();
        self.resolution_conflicts.clear();
        let seed = self.seed_node_mut();
        seed.snapshot = Some(snapshot.clone());
        seed.read_failed = snapshot.read_failed;
        seed.error = None;
        for subscription in &snapshot.subscriptions {
            let reported = subscription.upstream.clone();
            let key = self.upstream_node(reported.clone(), &subscription.name, subscription.upstream_error.clone());
            self.add_link(key, SEED_KEY.to_string(), &subscription.name, subscription.publications.clone(), ResolutionEvidence::Automatic(true));
        }
        for sender in &snapshot.senders {
            let key = self.sender_node(sender.clone());
            let subscription = sender
                .application_name
                .clone()
                .or_else(|| sender.slot_name.clone())
                .unwrap_or_default();
            self.add_link(SEED_KEY.to_string(), key, &subscription, Vec::new(), ResolutionEvidence::Automatic(true));
        }
        self.refresh_resolved();
    }

    pub(in crate::app) fn fail_seed(&mut self, message: String) {
        let seed = self.seed_node_mut();
        seed.snapshot = None;
        seed.read_failed = true;
        seed.error = Some(message);
        self.links.clear();
    }

    fn seed_node_mut(&mut self) -> &mut ScanNode {
        &mut self.nodes[0]
    }

    fn upstream_node(&mut self, reported: Option<Conninfo>, subscription: &str, error: Option<String>) -> String {
        // Only an exact, complete reported conninfo can share a display box. Missing
        // or ambiguous reports stay separate; this is not saved-identity matching.
        if let Some(endpoint) = reported.as_ref().filter(|endpoint| endpoint.host.is_some()) {
            if let Some(node) = self.nodes.iter().find(|node| {
                node.key != SEED_KEY && node.reported.as_ref() == Some(endpoint)
            }) {
                return node.key.clone();
            }
        }
        self.fresh_upstream_node(reported, subscription, error)
    }

    /// Reuses a display candidate only when exactly one exact endpoint exists.
    /// The link's resolution flag separately prevents this display deduplication
    /// from turning ambiguous evidence into saveable topology.
    fn ambiguous_upstream_node(&mut self, reported: Option<Conninfo>, subscription: &str, error: Option<String>) -> String {
        let mut keys = reported
            .as_ref()
            .filter(|endpoint| endpoint.host.is_some())
            .map(|endpoint| {
                self.nodes
                    .iter()
                    .filter(|node| node.key != SEED_KEY && node.reported.as_ref() == Some(endpoint))
                    .map(|node| node.key.clone())
            })
            .into_iter()
            .flatten();
        let first = keys.next();
        if let Some(key) = first.filter(|_| keys.next().is_none()) {
            key
        } else {
            self.fresh_upstream_node(reported, subscription, error)
        }
    }

    fn fresh_upstream_node(&mut self, reported: Option<Conninfo>, subscription: &str, error: Option<String>) -> String {
        let name = endpoint_name(reported.as_ref()).unwrap_or_else(|| format!("? · {subscription}"));
        let database = reported
            .as_ref()
            .and_then(|endpoint| endpoint.dbname.clone())
            .unwrap_or_else(|| "?".to_string());
        let key = self.push_remote(name, database, reported, None);
        if let Some(error) = error {
            self.node_mut(&key).expect("the new remote").error = Some(error);
        }
        key
    }

    fn sender_node(&mut self, sender: SenderSnapshot) -> String {
        // A sender has no database or login report. Even the complete row is used
        // only for display deduplication; different applications or slots stay apart.
        if let Some(node) = self.nodes.iter().find(|node| node.senders.contains(&sender)) {
            return node.key.clone();
        }
        self.fresh_sender_node(sender)
    }

    fn ambiguous_sender_node(&mut self, sender: SenderSnapshot) -> String {
        let mut keys = self
            .nodes
            .iter()
            .filter(|node| node.senders.contains(&sender))
            .map(|node| node.key.clone());
        let first = keys.next();
        if let Some(key) = first.filter(|_| keys.next().is_none()) {
            key
        } else {
            self.fresh_sender_node(sender)
        }
    }

    fn fresh_sender_node(&mut self, sender: SenderSnapshot) -> String {
        let reported = sender_endpoint(&sender);
        let name = endpoint_name(Some(&reported)).unwrap_or_else(|| "?".to_string());
        self.push_remote(name, "?".to_string(), Some(reported), Some(sender))
    }

    fn push_remote(
        &mut self,
        name: String,
        database: String,
        reported: Option<Conninfo>,
        sender: Option<SenderSnapshot>,
    ) -> String {
        let key = format!("remote-{}", self.next_remote);
        self.next_remote += 1;
        self.nodes.push(ScanNode {
            key: key.clone(),
            name,
            database,
            reported,
            reported_aliases: Vec::new(),
            senders: sender.into_iter().collect(),
            binding: None,
            snapshot: None,
            read_failed: false,
            error: None,
        });
        key
    }

    fn add_link(&mut self, publisher: String, subscriber: String, subscription: &str, publications: Vec<String>, resolution: ResolutionEvidence) {
        let (allow_resolution, resolution_explicit) = match resolution {
            ResolutionEvidence::Automatic(allow) => (allow, false),
            ResolutionEvidence::Conflict => (false, false),
            ResolutionEvidence::Explicit => (true, true),
        };
        self.links.push(ScanLink {
            publisher,
            subscriber,
            subscription: subscription.to_string(),
            publications,
            resolved: false,
            allow_resolution,
            resolution_explicit,
            generation: self.generation,
        });
    }

    /// Changes local binding state and recomputes resolved display links. The scan
    /// controller triggers the assigned read separately.
    pub(in crate::app) fn bind(&mut self, key: &str, binding: NodeId, name: String) -> bool {
        let previous_binding = {
            let Some(node) = self.node_mut(key) else {
                return false;
            };
            if node.key == SEED_KEY {
                return false;
            }
            let database = binding.database.clone();
            let previous = node.binding.replace(binding.clone());
            node.name = name;
            node.database = database;
            node.snapshot = None;
            node.read_failed = false;
            node.error = None;
            previous
        };
        if previous_binding.as_ref() != Some(&binding) {
            self.explicit_aliases.retain(|alias| Some(&alias.binding) != previous_binding.as_ref());
            self.confirmed_keys.remove(key);
        }
        self.refresh_resolved();
        true
    }

    /// Removes saved bindings whose connection was deleted, then rebuilds the
    /// temporary graph from the remaining readable snapshots. The seed is handled
    /// by the view, which closes the whole scan when its own connection disappears.
    pub(in crate::app) fn unbind_deleted(&mut self, deleted: &std::collections::HashSet<String>) -> bool {
        let aliases_before = self.explicit_aliases.len();
        self.explicit_aliases
            .retain(|alias| !deleted.contains(&alias.binding.connection_id));
        let mut changed = self.explicit_aliases.len() != aliases_before;
        let confirmed = &mut self.confirmed_keys;
        for node in &mut self.nodes {
            if node.key == SEED_KEY
                || !node
                    .binding
                    .as_ref()
                    .is_some_and(|binding| deleted.contains(&binding.connection_id))
            {
                continue;
            }
            node.binding = None;
            node.snapshot = None;
            node.read_failed = false;
            node.error = None;
            node.name = endpoint_name(node.reported.as_ref()).unwrap_or_else(|| "?".to_string());
            node.database = node
                .reported
                .as_ref()
                .and_then(|reported| reported.dbname.clone())
                .filter(|database| !database.is_empty())
                .unwrap_or_else(|| "?".to_string());
            confirmed.remove(&node.key);
            changed = true;
        }
        if changed {
            self.rebuild_union();
        }
        changed
    }

    /// Joins a grey report box into the existing node when the user explicitly
    /// selects the same full `(connection_id, database)` again. The existing readable
    /// snapshot is reused; no second read is needed. Ambiguous or explicit bindings
    /// are never replaced by this path.
    pub(in crate::app) fn join_bound_box(&mut self, key: &str, binding: &NodeId) -> Option<String> {
        let selected = self.node(key)?;
        if key == SEED_KEY || selected.binding.is_some() || selected.snapshot.is_some() || selected.read_failed {
            return None;
        }
        let mut reported = selected.reported_aliases.clone();
        reported.extend(selected.reported.clone());
        let mut senders = selected.senders.clone();
        let mut existing = self.nodes.iter().filter(|node| {
            node.key != key && node.binding.as_ref() == Some(binding) && node.readable()
        });
        let existing_key = existing.next()?.key.clone();
        if existing.next().is_some() {
            return None;
        }
        let existing_node = self.node(&existing_key)?;
        reported.extend(existing_node.reported_aliases.clone());
        reported.extend(existing_node.reported.clone());
        senders.extend(existing_node.senders.clone());
        self.merge_box(&existing_key, key);
        self.record_explicit_alias(binding, reported, senders);
        self.confirmed_keys.remove(key);
        self.confirmed_keys.insert(existing_key.clone());
        self.rebuild_union();
        Some(existing_key)
    }

    /// Stores a snapshot read after the user explicitly assigned this box, then
    /// rebuilds the display from the union of every readable snapshot. Derived grey
    /// nodes and links from older reads are discarded; explicit bindings remain.
    /// No other saved connection is opened and no storage is written.
    pub(in crate::app) fn apply_remote_snapshot(&mut self, key: &str, snapshot: NodeSnapshot, notes: Vec<String>) -> bool {
        if key == SEED_KEY || self.node(key).is_none() {
            return false;
        }
        self.notes.extend(notes);
        {
            let node = self.node_mut(key).expect("checked above");
            node.read_failed = snapshot.read_failed;
            node.error = None;
            refresh_reported_after_read(node, &snapshot);
            node.snapshot = Some(snapshot.clone());
        }
        // Confirm only this box key. Other reports keep their own candidate
        // selection instead of being rewritten to the assigned connection.
        self.confirmed_keys.insert(key.to_string());
        self.rebuild_union();
        true
    }

    /// Recomputes the display graph from all readable connection snapshots. Old
    /// links stay available as matching evidence while the union is replayed, then
    /// only links confirmed by the current generation and their nodes survive.
    /// Explicit bindings and read nodes remain anchors; stale grey reports are
    /// removed without guessing which ambiguous peer a saved connection represents.
    fn rebuild_union(&mut self) {
        self.resolution_conflicts.clear();
        let sources: Vec<(String, NodeSnapshot)> = self
            .nodes
            .iter()
            .filter(|node| node.readable())
            .map(|node| (node.key.clone(), node.snapshot.clone().expect("readable nodes have snapshots")))
            .collect();
        self.generation += 1;
        // Automatic evidence is recomputed from this generation's reports only: a link
        // may recover when the ambiguity that greyed it goes away, and lose resolution
        // when a new report contradicts it. Explicit user joins keep their dominance.
        for link in &mut self.links {
            if !link.resolution_explicit {
                link.allow_resolution = true;
            }
        }
        for (key, snapshot) in &sources {
            self.merge_remote_reports(key, snapshot);
        }
        let generation = self.generation;
        self.links.retain(|link| link.generation == generation);
        let links = &self.links;
        self.nodes.retain(|node| {
            node.key == SEED_KEY
                || node.binding.is_some()
                || node.snapshot.is_some()
                || links.iter().any(|link| link.publisher == node.key || link.subscriber == node.key)
        });
        self.refresh_resolved();
    }

    /// Combines name and endpoint evidence without turning a known conflict into
    /// a match. In particular, endpoint `None` can mean “no exact candidate” rather
    /// than “no endpoint was reported”, so the candidate is checked explicitly.
    fn completion_with_endpoint(
        &self,
        name: CompletionMatch,
        endpoint: CompletionMatch,
        reported: Option<&Conninfo>,
    ) -> CompletionMatch {
        if endpoint == CompletionMatch::None {
            if let (CompletionMatch::One(key), Some(reported)) = (&name, reported.filter(|endpoint| endpoint.host.is_some())) {
                if self.node(key).is_some_and(|node| conflicting_reported_endpoint(node, reported)) {
                    return CompletionMatch::Conflict(key.clone());
                }
                if self.node(key).is_some_and(|node| conflicting_host(node, reported)) {
                    return CompletionMatch::Ambiguous;
                }
            }
        }
        merge_completion_evidence(name, endpoint)
    }

    fn endpoint_candidates(&self, source: &str, reported: Option<&Conninfo>) -> BTreeSet<String> {
        let Some(endpoint) = reported.filter(|endpoint| endpoint.host.is_some()) else {
            return BTreeSet::new();
        };
        self.nodes
            .iter()
            .filter(|node| node.key != source && node.reported.as_ref() == Some(endpoint))
            .map(|node| node.key.clone())
            .collect()
    }

    /// The box this source's report for `subscription` already points at, when it is
    /// unique. Reusing it keeps a user assignment stable across rebuilds instead of
    /// minting a fresh grey box for an endpoint-less report.
    fn report_box_for(&self, source: &str, subscription: &str) -> Option<String> {
        let mut keys = self
            .links
            .iter()
            .filter(|link| link.subscriber == source && link.subscription == subscription)
            .map(|link| link.publisher.as_str());
        let first = keys.next()?;
        if keys.any(|key| key != first) {
            None
        } else {
            Some(first.to_string())
        }
    }

    /// Whether a reciprocal proof may override the automatic completion for a report:
    /// only when the report's exact endpoint candidates are unambiguous. Several exact
    /// endpoint boxes stay ambiguous even when the proof names one of them — the
    /// override must not pick a winner among them. A single candidate may be a stale
    /// display duplicate of the proven box, so it does not block the override.
    fn reciprocal_override_is_unambiguous(&self, source: &str, reported: Option<&Conninfo>) -> bool {
        self.endpoint_candidates(source, reported).len() <= 1
    }

    fn complete_publisher(&self, source: &str, subscription: &SubSnapshot) -> CompletionMatch {
        let names = self
            .nodes
            .iter()
            .filter(|node| {
                node.key != source
                    && node.readable()
                    && node.snapshot.as_ref().is_some_and(|snapshot| {
                        snapshot.senders.iter().any(|sender| sender_matches(subscription, sender))
                    })
            })
            .map(|node| node.key.clone())
            .collect();
        let endpoints = match subscription.upstream.as_ref().filter(|endpoint| endpoint.host.is_some()) {
            Some(endpoint) => self
                .nodes
                .iter()
                .filter(|node| node.key != source && node.reported.as_ref() == Some(endpoint))
                .map(|node| node.key.clone())
                .collect(),
            None => BTreeSet::new(),
        };
        let name = completion_match(names);
        let endpoint = completion_match(endpoints);
        self.completion_with_endpoint(name, endpoint, subscription.upstream.as_ref())
    }

    /// Whether the subscriber's own report for this sender's subscription names an
    /// upstream endpoint that exactly identifies a different readable publisher. The
    /// two reports then disagree about the same subscription, so the sender report
    /// must not resolve the link by itself.
    fn subscriber_report_contradicts(&self, source: &str, subscriber: &str, sender: &SenderSnapshot) -> bool {
        let subscription = sender
            .application_name
            .clone()
            .or_else(|| sender.slot_name.clone())
            .unwrap_or_default();
        if subscription.trim().is_empty() {
            return false;
        }
        let Some(snapshot) = self.node(subscriber).and_then(|node| node.snapshot.as_ref()) else {
            return false;
        };
        snapshot.subscriptions.iter().any(|row| {
            if !subscription_report_name(row, &subscription) {
                return false;
            }
            let Some(endpoint) = row.upstream.as_ref().filter(|endpoint| endpoint.host.is_some()) else {
                return false;
            };
            self.nodes.iter().any(|candidate| {
                candidate.key != source
                    && candidate.key != subscriber
                    && candidate.readable()
                    && candidate.reported.as_ref() == Some(endpoint)
            })
        })
    }

    /// Whether the subscriber's own report for this sender's subscription carries an
    /// unparseable upstream conninfo. That report is positive ambiguity evidence, so
    /// sender reports must stay grey too — softly, without recording a hard conflict
    /// that would veto a link the user confirmed by assigning the report's own box.
    fn subscriber_report_unparseable(&self, subscriber: &str, sender: &SenderSnapshot) -> bool {
        let subscription = sender
            .application_name
            .clone()
            .or_else(|| sender.slot_name.clone())
            .unwrap_or_default();
        if subscription.trim().is_empty() {
            return false;
        }
        self.node(subscriber)
            .and_then(|node| node.snapshot.as_ref())
            .is_some_and(|snapshot| {
                snapshot.subscriptions.iter().any(|row| {
                    subscription_report_name(row, &subscription) && row.upstream_error.is_some()
                })
            })
    }

    fn complete_subscriber(&self, source: &str, sender: &SenderSnapshot) -> CompletionMatch {
        let names = self
            .nodes
            .iter()
            .filter(|node| {
                node.key != source
                    && node.readable()
                    && node.snapshot.as_ref().is_some_and(|snapshot| {
                        snapshot.subscriptions.iter().any(|subscription| subscription_matches(subscription, sender))
                    })
            })
            .map(|node| node.key.clone())
            .collect();
        let reported = sender_endpoint(sender);
        let endpoints = if reported.host.is_some() {
            self.nodes
                .iter()
                .filter(|node| node.key != source && node.reported.as_ref() == Some(&reported))
                .map(|node| node.key.clone())
                .collect()
        } else {
            BTreeSet::new()
        };
        let name = completion_match(names);
        let endpoint = completion_match(endpoints);
        // A unique name match still loses to the subscriber's own contrary report:
        // leave the link unmatched rather than guess against it. An unparseable
        // upstream on the subscriber's own report is ambiguity evidence too, but a
        // soft one — it greys the report without recording a hard conflict.
        if let CompletionMatch::One(key) = &name {
            if self.subscriber_report_contradicts(source, key, sender) {
                return CompletionMatch::Conflict(key.clone());
            }
            if self.subscriber_report_unparseable(key, sender) {
                return CompletionMatch::Ambiguous;
            }
        }
        self.completion_with_endpoint(name, endpoint, Some(&reported))
    }

    fn merge_remote_reports(&mut self, source: &str, snapshot: &NodeSnapshot) {
        for subscription in snapshot.subscriptions.clone() {
            let explicit = subscription.upstream.as_ref().and_then(|endpoint| {
                self.explicit_alias_key(|alias| alias.reported.contains(endpoint))
            });
            let has_explicit = explicit.is_some();
            let mut resolution = ResolutionEvidence::Automatic(true);
            let publisher = match explicit {
                Some(key) => {
                    resolution = ResolutionEvidence::Explicit;
                    key
                }
                None if subscription.upstream_error.is_some() => {
                    // An unparseable upstream conninfo is positive evidence of
                    // ambiguity (several hosts, no usable endpoint), so name-only
                    // completion would be a guess. Keep the report's own box grey for
                    // the user to assign; a box the user confirmed by reading it may
                    // still resolve on that explicit assignment.
                    match self.report_box_for(source, &subscription.name) {
                        Some(key) if self.confirmed_keys.contains(&key) => key,
                        Some(key) => {
                            resolution = ResolutionEvidence::Automatic(false);
                            key
                        }
                        None => {
                            resolution = ResolutionEvidence::Automatic(false);
                            self.upstream_node(
                                subscription.upstream.clone(),
                                &subscription.name,
                                subscription.upstream_error.clone(),
                            )
                        }
                    }
                }
                None => match self.complete_publisher(source, &subscription) {
                    CompletionMatch::One(key) => key,
                    CompletionMatch::Conflict(key) => {
                        resolution = ResolutionEvidence::Conflict;
                        self.resolution_conflicts.insert(resolution_conflict_key(source, &key, &subscription.name));
                        self.ambiguous_upstream_node(
                            subscription.upstream.clone(),
                            &subscription.name,
                            subscription.upstream_error.clone(),
                        )
                    }
                    CompletionMatch::None => self.upstream_node(
                        subscription.upstream.clone(),
                        &subscription.name,
                        subscription.upstream_error.clone(),
                    ),
                    CompletionMatch::Ambiguous => {
                        // Reciprocal proof can reconcile different report shapes, but
                        // it must not pick a winner among several exact endpoint boxes.
                        let reciprocal = self
                            .reciprocal_completion(
                                source,
                                &subscription.name,
                                false,
                                subscription.upstream.as_ref(),
                            )
                            .filter(|_| {
                                self.reciprocal_override_is_unambiguous(
                                    source,
                                    subscription.upstream.as_ref(),
                                )
                            });
                        if let Some(key) = reciprocal {
                            key
                        } else {
                            resolution = ResolutionEvidence::Automatic(false);
                            self.ambiguous_upstream_node(
                                subscription.upstream.clone(),
                                &subscription.name,
                                subscription.upstream_error.clone(),
                            )
                        }
                    }
                },
            };
            let publisher = if publisher == source {
                if has_explicit {
                    continue;
                }
                resolution = ResolutionEvidence::Automatic(false);
                self.fresh_upstream_node(
                    subscription.upstream.clone(),
                    &subscription.name,
                    subscription.upstream_error.clone(),
                )
            } else {
                publisher
            };
            // A confirmed read never promotes automatic evidence to explicit: the user
            // confirmed the box, not the link, so later contradictory evidence must
            // still be able to leave the link unmatched. Only an explicit user join
            // (the alias path above) marks a link explicit.
            self.add_reported_link(
                source,
                publisher,
                source.to_string(),
                &subscription.name,
                subscription.publications.clone(),
                resolution,
            );
        }
        for sender in snapshot.senders.clone() {
            let subscription = sender
                .application_name
                .clone()
                .or_else(|| sender.slot_name.clone())
                .unwrap_or_default();
            let reported = sender_endpoint(&sender);
            let explicit = self.explicit_alias_key(|alias| {
                alias.senders.iter().any(|candidate| same_sender_identity(candidate, &sender))
            });
            let has_explicit = explicit.is_some();
            let mut resolution = ResolutionEvidence::Automatic(true);
            let subscriber = match explicit {
                Some(key) => {
                    resolution = ResolutionEvidence::Explicit;
                    key
                }
                None if self.sender_name_ambiguous(&sender) => {
                    // A name-ambiguous sender row keeps its own IP-labeled box for
                    // manual assignment: no automatic completion or reciprocal
                    // override may pick a subscriber for it, and replaying the report
                    // must keep re-anchoring the link to that box so the stale-report
                    // cleanup cannot drop it. Only an explicit user join resolves it.
                    resolution = ResolutionEvidence::Automatic(false);
                    self.ambiguous_sender_node(sender.clone())
                }
                None => match self.complete_subscriber(source, &sender) {
                    CompletionMatch::One(key) => key,
                    CompletionMatch::Conflict(key) => {
                        resolution = ResolutionEvidence::Conflict;
                        self.resolution_conflicts.insert(resolution_conflict_key(source, &key, &subscription));
                        self.ambiguous_sender_node(sender.clone())
                    }
                    CompletionMatch::None => self.sender_node(sender.clone()),
                    CompletionMatch::Ambiguous => {
                        let reciprocal = self
                            .reciprocal_completion(source, &subscription, true, Some(&reported))
                            .filter(|key| {
                                self.reciprocal_override_is_unambiguous(source, Some(&reported))
                                    && !self.subscriber_report_unparseable(key, &sender)
                            });
                        if let Some(key) = reciprocal {
                            key
                        } else {
                            resolution = ResolutionEvidence::Automatic(false);
                            self.ambiguous_sender_node(sender.clone())
                        }
                    }
                },
            };
            let subscriber = if subscriber == source {
                if has_explicit {
                    continue;
                }
                resolution = ResolutionEvidence::Automatic(false);
                self.fresh_sender_node(sender.clone())
            } else {
                subscriber
            };
            self.add_reported_link(source, source.to_string(), subscriber, &subscription, Vec::new(), resolution);
        }
    }

    fn publishers_for(&self, subscriptions: &[&SubSnapshot]) -> BTreeSet<String> {
        self.nodes
            .iter()
            .filter(|node| node.readable())
            .filter(|node| {
                node.snapshot.as_ref().is_some_and(|snapshot| {
                    snapshot.senders.iter().any(|sender| {
                        subscriptions.iter().any(|subscription| sender_matches(*subscription, sender))
                    })
                })
            })
            .map(|node| node.key.clone())
            .collect()
    }

    fn subscribers_for(&self, senders: &[&SenderSnapshot]) -> BTreeSet<String> {
        self.nodes
            .iter()
            .filter(|node| node.readable())
            .filter(|node| {
                node.snapshot.as_ref().is_some_and(|snapshot| {
                    snapshot.subscriptions.iter().any(|subscription| {
                        senders.iter().any(|sender| subscription_matches(subscription, *sender))
                    })
                })
            })
            .map(|node| node.key.clone())
            .collect()
    }

    /// Proves that two display endpoints are the same peer only when the readable
    /// snapshots contain one reciprocal, unambiguous report in both directions.
    /// This is deliberately not a host, name, slot, or saved-connection matcher.
    fn reciprocal_alias_proof(&self, source: &str, peer: &str, subscription: &str, source_is_publisher: bool) -> bool {
        if source == peer || subscription.trim().is_empty() {
            return false;
        }
        let (Some(source_node), Some(peer_node)) = (self.node(source), self.node(peer)) else {
            return false;
        };
        if !source_node.readable() || !peer_node.readable() {
            return false;
        }
        let (Some(source_snapshot), Some(peer_snapshot)) = (source_node.snapshot.as_ref(), peer_node.snapshot.as_ref()) else {
            return false;
        };
        if source_is_publisher {
            let peer_subscriptions: Vec<&SubSnapshot> = peer_snapshot
                .subscriptions
                .iter()
                .filter(|row| subscription_report_name(*row, subscription))
                .collect();
            let source_senders: Vec<&SenderSnapshot> = source_snapshot
                .senders
                .iter()
                .filter(|sender| {
                    sender_report_name(*sender, subscription)
                        && peer_subscriptions.iter().any(|row| reciprocal_sender_matches(*row, *sender))
                })
                .collect();
            if peer_subscriptions.is_empty() || source_senders.is_empty() {
                return false;
            }
            let publishers = self.publishers_for(&peer_subscriptions);
            let subscribers = self.subscribers_for(&source_senders);
            publishers.len() == 1
                && publishers.contains(source)
                && subscribers.len() == 1
                && subscribers.contains(peer)
        } else {
            let source_subscriptions: Vec<&SubSnapshot> = source_snapshot
                .subscriptions
                .iter()
                .filter(|row| subscription_report_name(*row, subscription))
                .collect();
            let peer_senders: Vec<&SenderSnapshot> = peer_snapshot
                .senders
                .iter()
                .filter(|sender| {
                    sender_report_name(*sender, subscription)
                        && source_subscriptions.iter().any(|row| reciprocal_sender_matches(*row, *sender))
                })
                .collect();
            if source_subscriptions.is_empty() || peer_senders.is_empty() {
                return false;
            }
            let publishers = self.publishers_for(&source_subscriptions);
            let subscribers = self.subscribers_for(&peer_senders);
            publishers.len() == 1
                && publishers.contains(peer)
                && subscribers.len() == 1
                && subscribers.contains(source)
        }
    }

    /// A reciprocal proof may override ambiguous display evidence only when it
    /// is unique and no known port, database, or login conflicts with it.
    fn reciprocal_completion(
        &self,
        source: &str,
        subscription: &str,
        source_is_publisher: bool,
        reported: Option<&Conninfo>,
    ) -> Option<String> {
        let source_node = self.node(source)?;
        let mut keys = self.nodes.iter().filter(|peer| {
            if peer.key == source
                || !peer.readable()
                || !self.reciprocal_alias_proof(source, &peer.key, subscription, source_is_publisher)
            {
                return false;
            }
            let nodes_conflict = match (source_node.reported.as_ref(), peer.reported.as_ref()) {
                (Some(source), Some(peer)) => conflicting_port_db_user(source, peer),
                _ => false,
            };
            let report_conflict = match (reported, peer.reported.as_ref()) {
                (Some(reported), Some(peer)) => conflicting_port_db_user(reported, peer),
                _ => false,
            };
            !nodes_conflict && !report_conflict
        });
        let first = keys.next()?.key.clone();
        if keys.next().is_some() {
            None
        } else {
            Some(first)
        }
    }

    /// Merges one proven duplicate display box before adding a report from `source`.
    /// Multiple candidates stay ambiguous and therefore remain separate and grey.
    fn merge_duplicate_box(&mut self, source: &str, publisher: &str, subscriber: &str, subscription: &str) {
        let source_is_publisher = publisher == source;
        let source_is_subscriber = subscriber == source;
        if !source_is_publisher && !source_is_subscriber {
            return;
        }
        let peer = if source_is_publisher { subscriber } else { publisher };
        let alias_proof = self.reciprocal_alias_proof(source, peer, subscription, source_is_publisher);
        let mut candidates = BTreeSet::new();
        for link in &self.links {
            let other = if subscriber == source
                && link.publisher == publisher
                && link.subscription == subscription
                && link.subscriber != source
            {
                Some(link.subscriber.as_str())
            } else if publisher == source
                && link.subscriber == subscriber
                && link.subscription == subscription
                && link.publisher != source
            {
                Some(link.publisher.as_str())
            } else {
                None
            };
            if let Some(other) = other {
                if self.mergeable_pair(source, other, alias_proof) {
                    candidates.insert(other.to_string());
                }
            }
        }
        if candidates.len() == 1 {
            let other = candidates.into_iter().next().expect("one candidate");
            self.merge_box(source, &other);
        }
    }

    fn mergeable_pair(&self, source: &str, other: &str, alias_proof: bool) -> bool {
        if source == other || source == SEED_KEY || other == SEED_KEY {
            return false;
        }
        let (Some(source_node), Some(other_node)) = (self.node(source), self.node(other)) else {
            return false;
        };
        if source_node.binding.is_none()
            || !source_node.readable()
            || other_node.binding.is_some()
            || other_node.snapshot.is_some()
            || other_node.read_failed
        {
            return false;
        }
        // A grey box carrying name-ambiguous sender rows keeps its own display box:
        // the IP-labeled sender box with its binding Select is the manual-assignment
        // handle, and auto-merging it would hide the ambiguity behind a grey arrow no
        // per-sender control can reach. User-driven joins (join_bound_box) still merge
        // these boxes explicitly and mark the link explicit.
        if other_node.senders.iter().any(|sender| self.sender_name_ambiguous(sender)) {
            return false;
        }
        compatible_reported_nodes(source_node, other_node)
            || (alias_proof && compatible_alias_endpoints(source_node, other_node))
    }

    /// Whether a sender row's application name cannot identify its subscriber: either
    /// one readable publisher reports two or more senders under that name, or the name
    /// matches subscriptions on several readable nodes. Ambiguous rows must keep their
    /// own display box so the user can assign them manually instead of the display
    /// deduplication or the reciprocal override picking a winner.
    fn sender_name_ambiguous(&self, sender: &SenderSnapshot) -> bool {
        let Some(name) = sender.application_name.as_deref().filter(|name| !name.trim().is_empty()) else {
            return false;
        };
        let duplicated_on_a_publisher = self.nodes.iter().any(|node| {
            node.readable()
                && node.snapshot.as_ref().is_some_and(|snapshot| {
                    snapshot
                        .senders
                        .iter()
                        .filter(|row| row.application_name.as_deref() == Some(name))
                        .count()
                        >= 2
                })
        });
        if duplicated_on_a_publisher {
            return true;
        }
        self.nodes
            .iter()
            .filter(|node| {
                node.readable()
                    && node.snapshot.as_ref().is_some_and(|snapshot| {
                        snapshot.subscriptions.iter().any(|subscription| {
                            !subscription.name.trim().is_empty() && subscription.name == name
                        })
                    })
            })
            .count()
            >= 2
    }

    /// Keeps the explicitly read box, removes the proven grey duplicate, redirects its
    /// links, and preserves all reported sender rows for future deduplication.
    fn merge_box(&mut self, source: &str, other: &str) {
        let Some(other_node) = self.node(other).cloned() else {
            return;
        };
        {
            let survivor = self.node_mut(source).expect("the assigned source exists");
            let mut merged = survivor.reported.take();
            if merged.is_none() {
                merged = other_node.reported.clone();
            } else if let (Some(current), Some(other_reported)) = (merged.as_mut(), other_node.reported.as_ref()) {
                if current.host.is_none() {
                    current.host = other_reported.host.clone();
                }
                if current.port.is_none() {
                    current.port = other_reported.port;
                }
                if current.dbname.is_none() {
                    current.dbname = other_reported.dbname.clone();
                }
                if current.user.is_none() {
                    current.user = other_reported.user.clone();
                }
            }
            survivor.reported = merged;
            for reported in other_node.reported_aliases.iter().cloned().chain(other_node.reported.clone()) {
                survivor.remember_reported(reported);
            }
            for sender in other_node.senders.iter().cloned() {
                if !survivor.senders.contains(&sender) {
                    survivor.senders.push(sender);
                }
            }
            if survivor.database == "?" && other_node.database != "?" {
                survivor.database = other_node.database.clone();
            }
        }
        self.nodes.retain(|node| node.key != other);
        for link in &mut self.links {
            if link.publisher == other {
                link.publisher = source.to_string();
            }
            if link.subscriber == other {
                link.subscriber = source.to_string();
            }
        }

        let mut links: Vec<ScanLink> = Vec::new();
        for link in self.links.drain(..) {
            if link.publisher == link.subscriber {
                continue;
            }
            if let Some(existing) = links.iter_mut().find(|existing| {
                existing.publisher == link.publisher.as_str()
                    && existing.subscriber == link.subscriber.as_str()
                    && existing.subscription == link.subscription.as_str()
            }) {
                existing.merge_resolution(&link);
                for publication in link.publications {
                    if !existing.publications.contains(&publication) {
                        existing.publications.push(publication);
                    }
                }
                existing.resolved |= link.resolved;
                existing.generation = existing.generation.max(link.generation);
            } else {
                links.push(link);
            }
        }
        self.links = links;
    }

    fn add_reported_link(
        &mut self,
        source: &str,
        publisher: String,
        subscriber: String,
        subscription: &str,
        publications: Vec<String>,
        resolution: ResolutionEvidence,
    ) {
        if publisher == subscriber {
            return;
        }
        self.merge_duplicate_box(source, &publisher, &subscriber, subscription);
        if let Some(existing) = self.links.iter_mut().find(|link| {
            link.publisher == publisher && link.subscriber == subscriber && link.subscription == subscription
        }) {
            existing.generation = self.generation;
            existing.apply_resolution(resolution);
            for publication in publications {
                if !existing.publications.contains(&publication) {
                    existing.publications.push(publication);
                }
            }
        } else {
            self.add_link(publisher, subscriber, subscription, publications, resolution);
        }
    }

    fn refresh_resolved(&mut self) {
        let readable: BTreeSet<String> = self
            .nodes
            .iter()
            .filter(|node| node.readable())
            .map(|node| node.key.clone())
            .collect();
        let conflicts = &self.resolution_conflicts;
        for link in &mut self.links {
            let conflicted = !link.resolution_explicit
                && conflicts.contains(&resolution_conflict_key(&link.publisher, &link.subscriber, &link.subscription));
            link.resolved = !conflicted
                && link.allow_resolution
                && readable.contains(&link.publisher)
                && readable.contains(&link.subscriber);
        }
    }

    pub(in crate::app) fn fail_remote(&mut self, key: &str, message: String) -> bool {
        if key == SEED_KEY || self.node(key).is_none() {
            return false;
        }
        let node = self.node_mut(key).expect("checked above");
        node.snapshot = None;
        node.read_failed = true;
        node.error = Some(message);
        self.refresh_resolved();
        true
    }

    /// Builds the topology written by an explicit direct Save. Only resolved links
    /// with two explicit, readable bindings are included; grey reports are omitted.
    pub(in crate::app) fn resolved_topology(&self) -> Result<ScanTopology, DraftError> {
        let mut topology = ScanTopology {
            body: GroupBody { nodes: Vec::new(), topology: Topology::Custom, pairs: Vec::new() },
            link_names: Vec::new(),
        };
        for link in self.links.iter().filter(|link| link.resolved) {
            let (Some(publisher_node), Some(subscriber_node)) = (self.node(&link.publisher), self.node(&link.subscriber)) else {
                return Err(DraftError::Invalid);
            };
            if !publisher_node.readable() || !subscriber_node.readable() {
                continue;
            }
            let (Some(publisher), Some(subscriber)) = (&publisher_node.binding, &subscriber_node.binding) else {
                return Err(DraftError::Invalid);
            };
            if publisher == subscriber || link.subscription.trim().is_empty() {
                return Err(DraftError::Invalid);
            }
            push_node(&mut topology.body, publisher);
            push_node(&mut topology.body, subscriber);
            if !topology.body.pairs.iter().any(|pair| pair.publisher == *publisher && pair.subscriber == *subscriber) {
                topology.body.pairs.push(Pair { publisher: publisher.clone(), subscriber: subscriber.clone() });
            }
            topology.link_names.push(LinkName {
                publisher: publisher.clone(),
                subscriber: subscriber.clone(),
                subscription: link.subscription.clone(),
            });
        }
        if topology.body.pairs.is_empty() {
            return Err(DraftError::Empty);
        }
        topology.link_names = super::model::normalize_link_names(topology.link_names);
        Ok(topology)
    }

    /// Sidebar projection of the automatic display: every explicitly bound node and
    /// resolved pair. Unknown synthetic ids are never inserted as connections.
    pub(in crate::app) fn sidebar_topology(&self) -> ScanTopology {
        let mut topology = ScanTopology {
            body: GroupBody { nodes: Vec::new(), topology: Topology::Custom, pairs: Vec::new() },
            link_names: Vec::new(),
        };
        for node in &self.nodes {
            if let Some(binding) = &node.binding {
                push_node(&mut topology.body, binding);
            }
        }
        for link in self.links.iter().filter(|link| link.resolved) {
            let (Some(publisher), Some(subscriber)) = (
                self.node(&link.publisher).and_then(|node| node.binding.as_ref()),
                self.node(&link.subscriber).and_then(|node| node.binding.as_ref()),
            ) else {
                continue;
            };
            if publisher == subscriber {
                continue;
            }
            if !topology.body.pairs.iter().any(|pair| pair.publisher == *publisher && pair.subscriber == *subscriber) {
                topology.body.pairs.push(Pair { publisher: publisher.clone(), subscriber: subscriber.clone() });
            }
            topology.link_names.push(LinkName {
                publisher: publisher.clone(),
                subscriber: subscriber.clone(),
                subscription: link.subscription.clone(),
            });
        }
        topology.link_names = super::model::normalize_link_names(topology.link_names);
        topology
    }
}

fn push_node(body: &mut GroupBody, id: &NodeId) {
    if !body.nodes.iter().any(|node| node.id() == *id) {
        body.nodes.push(NodeRef { connection_id: id.connection_id.clone(), database: id.database.clone() });
    }
}

/// A short sanitized label for a map box. No raw conninfo or password is accepted.
pub(in crate::app) fn endpoint_name(endpoint: Option<&Conninfo>) -> Option<String> {
    let endpoint = endpoint?;
    let host = endpoint.host.as_deref().map(host_addr).filter(|host| !host.is_empty())?;
    Some(match endpoint.port {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(id: &str, database: &str) -> Target {
        Target {
            connection_id: id.to_string(),
            name: format!("name-{id}"),
            user: "postgres".to_string(),
            database: database.to_string(),
            host: Some("localhost".to_string()),
            port: Some(5432),
        }
    }

    fn upstream(host: &str, port: u16) -> Conninfo {
        Conninfo {
            host: Some(host.to_string()),
            port: Some(port),
            dbname: Some("shop".to_string()),
            user: Some("repl".to_string()),
        }
    }

    fn subscription(name: &str, upstream: Option<Conninfo>) -> SubSnapshot {
        SubSnapshot {
            name: name.to_string(),
            enabled: true,
            slot_name: Some(name.to_string()),
            publications: vec!["cx_pub".to_string()],
            upstream,
            upstream_error: None,
        }
    }

    fn seed_snapshot() -> NodeSnapshot {
        NodeSnapshot {
            node: NodeId { connection_id: "pg1".to_string(), database: "shop".to_string() },
            subscriptions: vec![
                subscription("sub_2", Some(upstream("pg2", 5432))),
                subscription("sub_2_again", Some(upstream("pg2", 5432))),
                subscription("sub_3", Some(upstream("pg3", 5433))),
            ],
            publications: vec![],
            ..Default::default()
        }
    }

    fn scanned() -> Scan {
        let mut scan = Scan::new(&target("pg1", "shop"));
        scan.apply_seed_snapshot(seed_snapshot(), Vec::new());
        scan
    }

    fn read_remote(scan: &mut Scan, key: &str) {
        let id = scan.node(key).unwrap().binding.clone().unwrap();
        scan.apply_remote_snapshot(
            key,
            NodeSnapshot { node: id, ..Default::default() },
            Vec::new(),
        );
    }

    /// Readable evidence without an explicit-alias override, for automatic
    /// completion tests. Production reads use apply_remote_snapshot instead.
    fn readable_without_alias(scan: &mut Scan, key: &str, id: &str, snapshot: NodeSnapshot) {
        let node = scan.node_mut(key).unwrap();
        node.binding = Some(NodeId { connection_id: id.to_string(), database: "shop".to_string() });
        node.read_failed = false;
        refresh_reported_after_read(node, &snapshot);
        node.snapshot = Some(snapshot);
    }

    #[test]
    fn only_exact_full_endpoints_share_a_display_node() {
        let scan = scanned();
        assert_eq!(scan.nodes.len(), 3, "pg2's identical reports share; pg3:5433 stays separate");
        assert_eq!(scan.links.len(), 3);
        assert!(scan.nodes[1..].iter().all(|node| node.binding.is_none() && node.snapshot.is_none()));
        assert!(scan.links.iter().all(|link| !link.resolved));
        assert_eq!(scan.links[0].publisher, scan.links[1].publisher);
        assert_ne!(scan.links[0].publisher, scan.links[2].publisher);
    }

    #[test]
    fn ambiguous_or_missing_upstreams_stay_separate_and_unbound() {
        let mut snapshot = seed_snapshot();
        snapshot.subscriptions = vec![
            subscription("sub_a", None),
            subscription("sub_b", None),
            SubSnapshot {
                upstream_error: Some("multiple hosts".to_string()),
                ..subscription("sub_c", None)
            },
        ];
        let mut scan = Scan::new(&target("pg1", "shop"));
        scan.apply_seed_snapshot(snapshot, Vec::new());
        assert_eq!(scan.nodes.len(), 4);
        assert_eq!(scan.links.len(), 3);
        assert!(scan.nodes[1..].iter().all(|node| node.binding.is_none()));
        assert_eq!(scan.nodes[3].error.as_deref(), Some("multiple hosts"));
    }

    #[test]
    fn different_sender_reports_are_not_merged() {
        let mut snapshot = seed_snapshot();
        snapshot.subscriptions.clear();
        snapshot.senders = vec![
            SenderSnapshot {
                slot_name: Some("slot_a".to_string()),
                application_name: Some("sub_a".to_string()),
                client_addr: Some("10.0.0.2/32".to_string()),
                client_port: Some(5432),
                state: "streaming".to_string(),
            },
            SenderSnapshot {
                slot_name: Some("slot_b".to_string()),
                application_name: Some("sub_b".to_string()),
                client_addr: Some("10.0.0.2/32".to_string()),
                client_port: Some(5432),
                state: "streaming".to_string(),
            },
        ];
        let mut scan = Scan::new(&target("pg1", "shop"));
        scan.apply_seed_snapshot(snapshot, Vec::new());
        assert_eq!(scan.nodes.len(), 3);
        assert_eq!(scan.nodes[1].name, "10.0.0.2", "the ephemeral client port is not a peer endpoint");
        assert_eq!(scan.links[0].subscription, "sub_a");
        assert_eq!(scan.links[1].subscription, "sub_b");
    }

    fn sender(slot: &str, app: &str, client: &str) -> SenderSnapshot {
        SenderSnapshot {
            slot_name: Some(slot.to_string()),
            application_name: Some(app.to_string()),
            client_addr: Some(client.to_string()),
            client_port: Some(5432),
            state: "streaming".to_string(),
        }
    }

    /// One publisher reports two senders; the read subscriber holds a subscription
    /// named `reply_app`. The upstream conninfo names the internal host, so the read
    /// replaces the reported endpoint with the server's actual address.
    fn sender_seed(first: (&str, &str), second: (&str, &str)) -> NodeSnapshot {
        NodeSnapshot {
            node: NodeId { connection_id: "pg1".to_string(), database: "shop".to_string() },
            subscriptions: vec![subscription("sub_to_pg2", Some(upstream("pg2", 5432)))],
            senders: vec![
                sender(first.0, first.1, "10.0.0.2/32"),
                sender(second.0, second.1, "10.0.0.3/32"),
            ],
            ..Default::default()
        }
    }

    fn shared_name_reply(app: &str) -> NodeSnapshot {
        NodeSnapshot {
            node: NodeId { connection_id: "pg2".to_string(), database: "shop".to_string() },
            server_addr: Some("10.0.0.2/32".to_string()),
            server_port: Some(5432),
            subscriptions: vec![subscription(app, Some(upstream("pg1", 5432)))],
            // The sender row for the seed's own subscription, as a real reply carries:
            // without it the seed's subscription report cannot complete by name and
            // the replay mints an extra grey box.
            senders: vec![sender("sub_to_pg2", "sub_to_pg2", "10.0.0.1/32")],
            ..Default::default()
        }
    }

    /// Seed, bind, and read the upstream box; returns the scan and the box keys.
    fn sender_read(seed: NodeSnapshot, reply_app: &str) -> (Scan, String, String, String) {
        let mut scan = Scan::new(&target("pg1", "shop"));
        scan.apply_seed_snapshot(seed, Vec::new());
        assert_eq!(scan.nodes.len(), 4, "seed, upstream box, and one IP box per sender row");
        let upstream = scan.links[0].publisher.clone();
        let first_ip = scan.links[1].subscriber.clone();
        let second_ip = scan.links[2].subscriber.clone();
        assert_eq!(scan.node(&first_ip).unwrap().name, "10.0.0.2");
        assert_eq!(scan.node(&second_ip).unwrap().name, "10.0.0.3");
        let pg2 = NodeId { connection_id: "pg2".to_string(), database: "shop".to_string() };
        scan.bind(&upstream, pg2, "pg2 admin".to_string());
        scan.apply_remote_snapshot(&upstream, shared_name_reply(reply_app), Vec::new());
        (scan, upstream, first_ip, second_ip)
    }

    #[test]
    fn name_ambiguous_sender_boxes_keep_their_manual_assignment_handle() {
        // Two senders under one application name: the name cannot say which
        // subscriber each row belongs to, so both IP boxes must stay assignable.
        let seed = sender_seed(("shop_pub", "shop_pub"), ("shop_pub_pg3", "shop_pub"));
        let (scan, upstream, first_ip, second_ip) = sender_read(seed, "shop_pub");
        assert!(scan.node(&first_ip).is_some(), "the ambiguous IP box keeps its binding Select");
        assert!(scan.node(&second_ip).is_some(), "both same-named sender boxes stay assignable");
        assert_eq!(scan.nodes.len(), 4, "no display dedup swallowed the ambiguous sender boxes");
        assert!(scan.node(&upstream).unwrap().senders.is_empty(), "no sender row moved without a user join");
    }

    #[test]
    fn unambiguous_sender_boxes_still_dedup_into_the_read_box() {
        // Distinct application names: the same read that the guard blocks above must
        // still merge the proven duplicate IP box away.
        let seed = sender_seed(("slot_a", "sub_a"), ("slot_b", "sub_b"));
        let (scan, upstream, first_ip, _) = sender_read(seed, "sub_a");
        assert!(scan.node(&first_ip).is_none(), "the proven duplicate IP box is merged away");
        let survivor = scan.node(&upstream).unwrap();
        assert_eq!(survivor.senders.len(), 1, "the merged sender row is preserved on the survivor");
        assert_eq!(survivor.senders[0].application_name.as_deref(), Some("sub_a"));
    }

    #[test]
    fn kept_ambiguous_sender_box_merges_only_on_an_explicit_user_join() {
        let seed = sender_seed(("shop_pub", "shop_pub"), ("shop_pub_pg3", "shop_pub"));
        let (mut scan, upstream, first_ip, _) = sender_read(seed, "shop_pub");
        let pg2 = NodeId { connection_id: "pg2".to_string(), database: "shop".to_string() };
        let joined = scan.join_bound_box(&first_ip, &pg2);
        assert_eq!(joined.as_deref(), Some(upstream.as_str()), "the user join merges into the read box");
        assert!(scan.node(&first_ip).is_none(), "the explicitly joined IP box is absorbed");
        let survivor = scan.node(&upstream).unwrap();
        assert_eq!(survivor.senders.len(), 1, "the joined sender row is preserved on the survivor");
        assert_eq!(survivor.senders[0].application_name.as_deref(), Some("shop_pub"));
    }

    fn bidirectional_seed() -> NodeSnapshot {
        NodeSnapshot {
            node: NodeId { connection_id: "pg1".to_string(), database: "shop".to_string() },
            subscriptions: vec![subscription("sub_from_pg2", Some(upstream("pg2", 5432)))],
            senders: vec![SenderSnapshot {
                slot_name: Some("sub_to_pg2".to_string()),
                application_name: Some("sub_to_pg2".to_string()),
                client_addr: Some("pg2".to_string()),
                client_port: Some(5432),
                state: "streaming".to_string(),
            }],
            ..Default::default()
        }
    }

    fn bidirectional_scan() -> (Scan, String, String) {
        let mut scan = Scan::new(&target("pg1", "shop"));
        scan.apply_seed_snapshot(bidirectional_seed(), Vec::new());
        assert_eq!(scan.nodes.len(), 3, "the different report shapes start as separate grey boxes");
        let upstream = scan.links[0].publisher.clone();
        let sender = scan.links[1].subscriber.clone();
        assert_ne!(upstream, sender);
        (scan, upstream, sender)
    }

    fn bidirectional_reply() -> NodeSnapshot {
        NodeSnapshot {
            node: NodeId { connection_id: "pg2".to_string(), database: "shop".to_string() },
            subscriptions: vec![subscription("sub_to_pg2", Some(upstream("pg1", 5432)))],
            senders: vec![SenderSnapshot {
                slot_name: Some("sub_from_pg2".to_string()),
                application_name: Some("sub_from_pg2".to_string()),
                client_addr: Some("pg1".to_string()),
                client_port: Some(5432),
                state: "streaming".to_string(),
            }],
            ..Default::default()
        }
    }

    fn assert_bidirectional_merged(scan: &Scan, assigned: &str, duplicate: &str) {
        assert_eq!(scan.nodes.len(), 2, "the proven duplicate peer box is removed");
        assert!(scan.node(duplicate).is_none());
        assert_eq!(scan.links.len(), 2, "only the two true directions remain");
        assert!(scan.links.iter().any(|link| {
            link.publisher == assigned && link.subscriber == SEED_KEY && link.subscription == "sub_from_pg2"
        }));
        assert!(scan.links.iter().any(|link| {
            link.publisher == SEED_KEY && link.subscriber == assigned && link.subscription == "sub_to_pg2"
        }));
        assert!(scan.links.iter().all(|link| link.publisher != duplicate && link.subscriber != duplicate));
        let survivor = scan.node(assigned).unwrap();
        assert_eq!(survivor.senders.len(), 1, "the merged sender evidence is preserved");
        assert_eq!(survivor.senders[0].application_name.as_deref(), Some("sub_to_pg2"));
        assert_eq!(survivor.reported.as_ref().and_then(|endpoint| endpoint.dbname.as_deref()), Some("shop"));
    }

    #[test]
    fn bidirectional_reports_share_one_peer_box_after_assignment() {
        let (mut scan, assigned, duplicate) = bidirectional_scan();
        scan.bind(
            &assigned,
            NodeId { connection_id: "pg2".to_string(), database: "shop".to_string() },
            "pg2 admin".to_string(),
        );
        scan.apply_remote_snapshot(&assigned, bidirectional_reply(), Vec::new());
        assert_bidirectional_merged(&scan, &assigned, &duplicate);
    }

    #[test]
    fn bidirectional_reports_merge_when_the_sender_box_is_assigned() {
        let (mut scan, duplicate, assigned) = bidirectional_scan();
        scan.bind(
            &assigned,
            NodeId { connection_id: "pg2".to_string(), database: "shop".to_string() },
            "pg2 admin".to_string(),
        );
        scan.apply_remote_snapshot(&assigned, bidirectional_reply(), Vec::new());
        assert_bidirectional_merged(&scan, &assigned, &duplicate);
    }

    #[test]
    fn explicit_same_binding_join_reuses_the_readable_node_and_preserves_directions() {
        let (mut scan, assigned, duplicate) = bidirectional_scan();
        let binding = NodeId { connection_id: "pg2".to_string(), database: "shop".to_string() };
        scan.bind(&assigned, binding.clone(), "pg2 admin".to_string());

        assert!(scan.join_bound_box(&duplicate, &binding).is_none(), "an unread existing binding is not reused");
        assert_eq!(scan.nodes.len(), 3);
        {
            let reply = NodeSnapshot {
                node: binding.clone(),
                server_addr: Some("10.0.0.2".to_string()),
                server_port: Some(6432),
                ..Default::default()
            };
            let node = scan.node_mut(&assigned).unwrap();
            node.snapshot = Some(reply.clone());
            refresh_reported_after_read(node, &reply);
        }
        scan.refresh_resolved();

        let other_database = NodeId { connection_id: "pg2".to_string(), database: "other".to_string() };
        assert!(scan.join_bound_box(&duplicate, &other_database).is_none(), "a different database never joins");
        let other_connection = NodeId { connection_id: "pg2-other".to_string(), database: "shop".to_string() };
        assert!(scan.join_bound_box(&duplicate, &other_connection).is_none(), "a different connection id never joins");
        assert_eq!(scan.nodes.len(), 3);

        let survivor = scan.join_bound_box(&duplicate, &binding).expect("the explicit same binding joins");
        assert_eq!(survivor, assigned);
        assert_eq!(scan.nodes.len(), 2);
        assert!(scan.node(&duplicate).is_none());
        assert_eq!(scan.links.len(), 2, "the two true directions remain");
        assert!(scan.links.iter().all(|link| link.resolved));
        assert!(scan.links.iter().any(|link| {
            link.publisher == assigned && link.subscriber == SEED_KEY && link.subscription == "sub_from_pg2"
        }));
        assert!(scan.links.iter().any(|link| {
            link.publisher == SEED_KEY && link.subscriber == assigned && link.subscription == "sub_to_pg2"
        }));

        let topology = scan.resolved_topology().expect("the joined readable nodes can be saved");
        assert_eq!(topology.body.nodes.len(), 2);
        assert_eq!(topology.body.pairs.len(), 2, "reverse directions remain distinct pairs");
        assert_eq!(topology.link_names.len(), 2);

        scan.rebuild_union();
        assert_eq!(scan.nodes.len(), 2, "a later union rebuild does not recreate the joined grey box");
        assert_eq!(scan.links.len(), 2);
        assert!(scan.links.iter().all(|link| link.resolved));
    }

    #[test]
    fn explicit_same_binding_join_rejects_ambiguous_existing_bindings() {
        let (mut scan, assigned, duplicate) = bidirectional_scan();
        let binding = NodeId { connection_id: "pg2".to_string(), database: "shop".to_string() };
        scan.bind(&assigned, binding.clone(), "pg2 admin".to_string());
        scan.node_mut(&assigned).unwrap().snapshot = Some(bidirectional_reply());
        let mut second = scan.node(&assigned).unwrap().clone();
        second.key = "remote-duplicate-binding".to_string();
        scan.nodes.push(second);
        scan.refresh_resolved();

        assert!(scan.join_bound_box(&duplicate, &binding).is_none());
        assert!(scan.node(&duplicate).is_some(), "ambiguous explicit bindings are left untouched");
        assert_eq!(scan.nodes.len(), 4);
    }

    #[test]
    fn ambiguous_duplicate_boxes_are_not_merged() {
        let mut scan = Scan::new(&target("pg1", "shop"));
        let mut seed = bidirectional_seed();
        seed.senders.push(SenderSnapshot {
            slot_name: Some("sub_to_pg2".to_string()),
            application_name: Some("sub_to_pg2".to_string()),
            client_addr: Some("pg2".to_string()),
            client_port: Some(5432),
            state: "catchup".to_string(),
        });
        scan.apply_seed_snapshot(seed, Vec::new());
        assert_eq!(scan.nodes.len(), 4, "the seed reports two distinct sender candidates");
        let assigned = scan.links[0].publisher.clone();
        let duplicate = scan.links[1].subscriber.clone();
        let ambiguous = scan.links[2].subscriber.clone();
        assert_ne!(duplicate, ambiguous);
        scan.bind(
            &assigned,
            NodeId { connection_id: "pg2".to_string(), database: "shop".to_string() },
            "pg2 admin".to_string(),
        );
        scan.apply_remote_snapshot(&assigned, bidirectional_reply(), Vec::new());

        assert_eq!(scan.nodes.len(), 4, "ambiguous candidates all remain visible");
        assert!(scan.node(&duplicate).is_some());
        assert!(scan.node(&ambiguous).is_some());
        assert!(scan.node(&duplicate).unwrap().snapshot.is_none());
        assert!(scan.node(&ambiguous).unwrap().snapshot.is_none());
    }

    #[test]
    fn adding_a_node_rebuilds_the_union_and_removes_stale_position_hints() {
        let mut scan = Scan::new(&target("pg1", "shop"));
        let seed = NodeSnapshot {
            node: NodeId { connection_id: "pg1".to_string(), database: "shop".to_string() },
            server_addr: Some("pg1".to_string()),
            server_port: Some(5432),
            subscriptions: vec![
                subscription("sub_pg2", Some(upstream("pg2", 5432))),
                subscription("sub_pg3", Some(upstream("pg3", 5432))),
            ],
            senders: vec![SenderSnapshot {
                slot_name: Some("sub_from_pg1".to_string()),
                application_name: Some("sub_from_pg1".to_string()),
                client_addr: Some("pg3".to_string()),
                client_port: Some(5432),
                state: "streaming".to_string(),
            }],
            ..Default::default()
        };
        scan.apply_seed_snapshot(seed, Vec::new());
        assert_eq!(scan.nodes.len(), 4, "upstream and sender hints initially occupy different grey boxes");
        let wrong_position = scan.links[0].publisher.clone();
        assert_eq!(scan.node(&wrong_position).unwrap().reported.as_ref().and_then(|endpoint| endpoint.host.as_deref()), Some("pg2"));
        scan.bind(
            &wrong_position,
            NodeId { connection_id: "pg3".to_string(), database: "shop".to_string() },
            "pg3 admin".to_string(),
        );
        let reply = NodeSnapshot {
            node: NodeId { connection_id: "pg3".to_string(), database: "shop".to_string() },
            server_addr: Some("pg3".to_string()),
            server_port: Some(5432),
            subscriptions: vec![subscription("sub_from_pg1", Some(upstream("pg1", 5432)))],
            senders: vec![SenderSnapshot {
                slot_name: Some("sub_pg3".to_string()),
                application_name: Some("sub_pg3".to_string()),
                client_addr: Some("pg1".to_string()),
                client_port: Some(5432),
                state: "streaming".to_string(),
            }],
            ..Default::default()
        };
        scan.apply_remote_snapshot(&wrong_position, reply, Vec::new());

        assert_eq!(scan.nodes.len(), 3, "the stale pg3 position duplicate is removed");
        assert_eq!(scan.links.len(), 3, "the union has pg2 grey and two pg1/pg3 directions");
        assert_eq!(scan.links.iter().filter(|link| link.resolved).count(), 2, "{:?}", scan.links);
        let pg3 = scan
            .nodes
            .iter()
            .find(|node| node.binding.as_ref().is_some_and(|id| id.connection_id == "pg3"))
            .expect("the explicitly read pg3 node");
        assert_eq!(pg3.reported.as_ref().and_then(|endpoint| endpoint.host.as_deref()), Some("pg3"));
        assert!(scan.nodes.iter().any(|node| {
            node.binding.is_none() && node.reported.as_ref().and_then(|endpoint| endpoint.host.as_deref()) == Some("pg2")
        }), "the unrelated pg2 report remains grey");
        assert!(!scan.nodes.iter().any(|node| {
            node.binding.is_none() && node.reported.as_ref().and_then(|endpoint| endpoint.host.as_deref()) == Some("pg3")
        }), "no unknown pg3 box remains beside the explicit pg3 node");
        let topology = scan.resolved_topology().expect("the resolved union can be saved");
        assert_eq!(topology.body.nodes.len(), 2);
        assert_eq!(topology.body.pairs.len(), 2);
        assert_eq!(topology.link_names.len(), 2);
        assert!(topology.link_names.iter().all(|name| name.subscription != "sub_pg2"));
    }

    #[test]
    fn assigned_read_completes_display_and_direct_save_omits_grey_peers() {
        let mut scan = Scan::new(&target("pg1", "shop"));
        let mut seed = seed_snapshot();
        seed.senders = vec![SenderSnapshot {
            slot_name: Some("slot_back".to_string()),
            application_name: Some("sub_back".to_string()),
            client_addr: Some("10.0.0.9".to_string()),
            client_port: Some(5432),
            state: "streaming".to_string(),
        }];
        scan.apply_seed_snapshot(seed, Vec::new());
        let remote = scan.links[0].publisher.clone();
        scan.bind(
            &remote,
            NodeId { connection_id: "pg2".to_string(), database: "shop".to_string() },
            "pg2 admin".to_string(),
        );
        let snapshot = NodeSnapshot {
            node: NodeId { connection_id: "pg2".to_string(), database: "shop".to_string() },
            subscriptions: vec![
                subscription("sub_back", Some(upstream("pg1", 5432))),
                subscription("sub_new", Some(upstream("pg4", 5432))),
            ],
            senders: vec![SenderSnapshot {
                slot_name: Some("sub_2".to_string()),
                application_name: Some("sub_2".to_string()),
                client_addr: Some("10.0.0.2".to_string()),
                client_port: Some(5432),
                state: "streaming".to_string(),
            }],
            ..Default::default()
        };
        scan.apply_remote_snapshot(&remote, snapshot, Vec::new());

        assert!(scan.links.iter().any(|link| {
            link.publisher == SEED_KEY
                && link.subscriber == remote
                && link.subscription == "sub_back"
                && link.resolved
        }), "the reciprocal report completes the display automatically");
        assert!(scan.links.iter().any(|link| {
            link.publisher == remote && link.subscriber == SEED_KEY && link.subscription == "sub_2" && link.resolved
        }));
        let new_link = scan.links.iter().find(|link| link.subscription == "sub_new").expect("the new grey report");
        assert!(!new_link.resolved);
        let new_node = scan.node(&new_link.publisher).expect("the new peer box");
        assert!(new_node.binding.is_none() && new_node.snapshot.is_none());
        let topology = scan.resolved_topology().expect("the readable reports can be saved directly");
        assert_eq!(topology.body.nodes.len(), 2);
        assert_eq!(topology.body.pairs.len(), 2);
        assert!(topology.link_names.iter().all(|name| name.subscription != "sub_new"));
        assert!(scan.sidebar_topology().link_names.iter().all(|name| name.subscription != "sub_new"));
    }

    #[test]
    fn conflicting_completion_evidence_never_picks_a_winner() {
        assert_eq!(
            merge_completion_evidence(
                CompletionMatch::One("name-box".to_string()),
                CompletionMatch::One("endpoint-box".to_string()),
            ),
            CompletionMatch::Ambiguous
        );
        assert_eq!(
            merge_completion_evidence(CompletionMatch::Ambiguous, CompletionMatch::One("endpoint-box".to_string())),
            CompletionMatch::Ambiguous
        );
        assert_eq!(
            merge_completion_evidence(CompletionMatch::None, CompletionMatch::One("endpoint-box".to_string())),
            CompletionMatch::One("endpoint-box".to_string())
        );
    }

    #[test]
    fn a_known_port_conflict_stays_unresolved_end_to_end() {
        let mut scan = Scan::new(&target("pg1", "shop"));
        let mut seed = seed_snapshot();
        seed.subscriptions = vec![subscription("sub_2", Some(upstream("pg2", 5432)))];
        seed.senders.clear();
        scan.apply_seed_snapshot(seed, Vec::new());
        let remote = scan.links[0].publisher.clone();
        scan.bind(
            &remote,
            NodeId { connection_id: "pg2".to_string(), database: "shop".to_string() },
            "pg2 admin".to_string(),
        );
        scan.apply_remote_snapshot(
            &remote,
            NodeSnapshot {
                node: NodeId { connection_id: "pg2".to_string(), database: "shop".to_string() },
                server_addr: Some("pg2".to_string()),
                server_port: Some(6543),
                senders: vec![SenderSnapshot {
                    slot_name: Some("sub_2".to_string()),
                    application_name: Some("sub_2".to_string()),
                    client_addr: Some("pg1".to_string()),
                    client_port: Some(5432),
                    state: "streaming".to_string(),
                }],
                ..Default::default()
            },
            Vec::new(),
        );

        assert!(scan.links.iter().filter(|link| link.subscription == "sub_2").all(|link| !link.resolved), "{:?}", scan.links);
        assert!(matches!(scan.resolved_topology(), Err(DraftError::Empty)));
    }

    #[test]
    fn ambiguous_publishers_do_not_reuse_the_sole_endpoint_candidate() {
        let mut scan = Scan::new(&target("pg1", "shop"));
        let mut seed = seed_snapshot();
        seed.subscriptions = vec![subscription("sub_shared", Some(upstream("pg2", 5432)))];
        seed.senders.clear();
        scan.apply_seed_snapshot(seed, Vec::new());
        // Make the return sender reports conflict too, isolating publisher ambiguity.
        scan.seed_node_mut().reported = Some(upstream("pg1", 9999));
        let first = scan.links[0].publisher.clone();
        let second = scan.fresh_upstream_node(Some(upstream("pg3", 5432)), "other", None);
        for (key, id) in [(first, "pg2"), (second, "pg3")] {
            readable_without_alias(
                &mut scan,
                &key,
                id,
                NodeSnapshot {
                    node: NodeId { connection_id: id.to_string(), database: "shop".to_string() },
                    server_addr: Some(id.to_string()),
                    server_port: Some(5432),
                    senders: vec![SenderSnapshot {
                        slot_name: Some("sub_shared".to_string()),
                        application_name: Some("sub_shared".to_string()),
                        client_addr: Some("pg1".to_string()),
                        client_port: Some(5432),
                        state: "streaming".to_string(),
                    }],
                    ..Default::default()
                },
            );
        }
        scan.rebuild_union();

        assert!(scan.links.iter().all(|link| !link.resolved), "{:?}", scan.links);
        assert!(matches!(scan.resolved_topology(), Err(DraftError::Empty)));
    }

    #[test]
    fn binding_and_reading_control_resolution_and_direct_save() {
        let mut scan = scanned();
        let remote = scan.links[0].publisher.clone();
        assert!(scan.links.iter().all(|link| !link.resolved));
        scan.bind(&remote, NodeId { connection_id: "pg2".to_string(), database: "shop".to_string() }, "pg2 admin".to_string());
        assert!(matches!(scan.resolved_topology(), Err(DraftError::Empty)), "an unread endpoint cannot be saved");
        read_remote(&mut scan, &remote);
        assert!(scan.links[0].resolved);
        let topology = scan.resolved_topology().unwrap();
        assert_eq!(topology.link_names.len(), 2, "both reports between the readable endpoints are included");
        assert_eq!(topology.body.pairs.len(), 1);

        scan.bind(&remote, NodeId { connection_id: "pg2".to_string(), database: "shop".to_string() }, "pg2 other".to_string());
        assert!(scan.node(&remote).unwrap().snapshot.is_none());
        assert!(!scan.links[0].resolved);
        assert!(matches!(scan.resolved_topology(), Err(DraftError::Empty)));
    }

    #[test]
    fn direct_save_omits_unresolved_peers() {
        let mut scan = scanned();
        let first_remote = scan.links[0].publisher.clone();
        let second_remote = scan.links[2].publisher.clone();
        scan.bind(&first_remote, NodeId { connection_id: "pg2".to_string(), database: "shop".to_string() }, "pg2".to_string());
        read_remote(&mut scan, &first_remote);
        assert!(!scan.node(&second_remote).unwrap().readable());

        let topology = scan.resolved_topology().unwrap();
        assert_eq!(topology.body.topology, Topology::Custom);
        assert_eq!(topology.body.nodes.len(), 2);
        assert_eq!(topology.body.pairs.len(), 1);
        assert_eq!(topology.link_names.len(), 2);
        assert!(topology.link_names.iter().all(|name| name.subscription != "sub_3"));
        assert_eq!(topology.body.pairs[0].publisher.connection_id, "pg2");
        assert_eq!(topology.body.pairs[0].subscriber.connection_id, "pg1");
    }

    #[test]
    fn no_resolved_link_means_no_draft() {
        let scan = scanned();
        assert!(matches!(scan.resolved_topology(), Err(DraftError::Empty)));
        assert!(scan.sidebar_topology().body.pairs.is_empty());
        assert_eq!(scan.sidebar_topology().body.nodes.len(), 1, "only the explicit seed is projected");
    }

    fn mesh_snapshot(id: &str, peers: &[&str]) -> NodeSnapshot {
        NodeSnapshot {
            node: NodeId { connection_id: id.to_string(), database: "shop".to_string() },
            server_addr: Some(id.to_string()),
            server_port: Some(5432),
            subscriptions: peers
                .iter()
                .map(|peer| subscription(&format!("sub_from_{peer}_to_{id}"), Some(upstream(peer, 5432))))
                .collect(),
            senders: peers
                .iter()
                .map(|peer| SenderSnapshot {
                    slot_name: Some(format!("sub_from_{id}_to_{peer}")),
                    application_name: Some(format!("sub_from_{id}_to_{peer}")),
                    client_addr: Some((*peer).to_string()),
                    client_port: Some(5432),
                    state: "streaming".to_string(),
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn full_mesh_union_merges_unique_reciprocal_aliases() {
        for select_last in [false, true] {
            let mut scan = Scan::new(&target("pg1", "shop"));
            scan.apply_seed_snapshot(mesh_snapshot("pg1", &["pg2", "pg3"]), Vec::new());
            let pg2 = scan.links.iter().find(|link| link.subscription == "sub_from_pg2_to_pg1").unwrap().publisher.clone();
            scan.bind(&pg2, NodeId { connection_id: "pg2".to_string(), database: "shop".to_string() }, "pg2".to_string());
            scan.apply_remote_snapshot(&pg2, mesh_snapshot("pg2", &["pg1", "pg3"]), Vec::new());
            let candidates: Vec<String> = scan
                .nodes
                .iter()
                .filter(|node| {
                    node.binding.is_none()
                        && node.reported.as_ref().and_then(|endpoint| endpoint.host.as_deref()) == Some("pg3")
                })
                .map(|node| node.key.clone())
                .collect();
            assert_eq!(candidates.len(), 2, "both report shapes start grey");
            let pg3 = if select_last { candidates.last() } else { candidates.first() }.unwrap().clone();
            scan.bind(&pg3, NodeId { connection_id: "pg3".to_string(), database: "shop".to_string() }, "pg3".to_string());
            let mut pg3_snapshot = mesh_snapshot("pg3", &["pg1", "pg2"]);
            pg3_snapshot.server_addr = Some("10.0.0.3".to_string());
            scan.apply_remote_snapshot(&pg3, pg3_snapshot, Vec::new());

            assert_eq!(scan.nodes.len(), 3, "select_last={select_last}");
            assert_eq!(scan.links.len(), 6, "select_last={select_last}");
            assert!(scan.links.iter().all(|link| link.resolved), "select_last={select_last}");
            assert!(!scan.nodes.iter().any(|node| {
                node.binding.is_none()
                    && node.reported.as_ref().and_then(|endpoint| endpoint.host.as_deref()) == Some("pg3")
            }), "no grey pg3 alias remains when select_last={select_last}");
            let mut directed = BTreeSet::new();
            for link in &scan.links {
                assert!(
                    directed.insert((link.publisher.clone(), link.subscriber.clone(), link.subscription.clone())),
                    "duplicate directed report when select_last={select_last}: {link:?}"
                );
            }
        }
    }

    #[test]
    fn reciprocal_alias_merge_rejects_multiple_readable_publishers() {
        let mut scan = Scan::new(&target("pg1", "shop"));
        scan.apply_seed_snapshot(mesh_snapshot("pg1", &["pg3"]), Vec::new());
        let grey = scan
            .links
            .iter()
            .find(|link| link.subscription == "sub_from_pg3_to_pg1")
            .unwrap()
            .publisher
            .clone();
        let source = scan
            .links
            .iter()
            .find(|link| link.subscription == "sub_from_pg1_to_pg3")
            .unwrap()
            .subscriber
            .clone();
        assert_ne!(grey, source);
        scan.bind(
            &source,
            NodeId { connection_id: "pg3".to_string(), database: "shop".to_string() },
            "pg3".to_string(),
        );
        let mut source_snapshot = mesh_snapshot("pg3", &["pg1"]);
        source_snapshot.server_addr = Some("10.0.0.3".to_string());
        {
            let node = scan.node_mut(&source).unwrap();
            node.reported = Some(Conninfo {
                host: Some("10.0.0.3".to_string()),
                port: Some(5432),
                ..Default::default()
            });
            node.snapshot = Some(source_snapshot);
        }
        assert!(scan.reciprocal_alias_proof(&source, SEED_KEY, "sub_from_pg3_to_pg1", true));

        let alternative = scan.push_remote(
            "pg4:5432".to_string(),
            "shop".to_string(),
            Some(upstream("pg4", 5432)),
            None,
        );
        scan.bind(
            &alternative,
            NodeId { connection_id: "pg4".to_string(), database: "shop".to_string() },
            "pg4".to_string(),
        );
        let mut alternative_snapshot = mesh_snapshot("pg4", &[]);
        alternative_snapshot.senders = vec![SenderSnapshot {
            slot_name: Some("sub_from_pg3_to_pg1".to_string()),
            application_name: Some("sub_from_pg3_to_pg1".to_string()),
            client_addr: Some("pg1".to_string()),
            client_port: Some(5432),
            state: "streaming".to_string(),
        }];
        scan.node_mut(&alternative).unwrap().snapshot = Some(alternative_snapshot);

        assert!(!scan.reciprocal_alias_proof(&source, SEED_KEY, "sub_from_pg3_to_pg1", true));
        scan.merge_duplicate_box(&source, &source, SEED_KEY, "sub_from_pg3_to_pg1");
        assert!(scan.node(&grey).is_some(), "conflicting publishers leave the grey box unmatched");
        assert!(scan.node(&source).is_some());
    }

    #[test]
    fn the_driver_discovery_reply_parses_and_rejects_essential_failures() {
        let snapshot = NodeSnapshot {
            node: NodeId { connection_id: "a".to_string(), database: "shop".to_string() },
            ..Default::default()
        };
        let reply = DiscoverReply { snapshot: snapshot.clone(), notes: vec!["a note".to_string()] };
        let mut notes = Vec::new();
        assert_eq!(
            snapshot_from_driver(serde_json::to_value(reply).unwrap(), &mut notes).unwrap(),
            snapshot
        );
        assert_eq!(notes, ["a note"]);
        let mut incomplete = snapshot;
        incomplete.read_failed = true;
        let reply = DiscoverReply { snapshot: incomplete, notes: vec!["read failed".to_string()] };
        let mut notes = Vec::new();
        assert!(snapshot_from_driver(serde_json::to_value(reply).unwrap(), &mut notes).is_err());
        assert_eq!(notes, ["read failed"]);
    }

    fn shared_sender(name: &str) -> SenderSnapshot {
        SenderSnapshot {
            slot_name: Some(name.to_string()),
            application_name: Some(name.to_string()),
            client_addr: Some("pg1".to_string()),
            client_port: Some(5432),
            state: "streaming".to_string(),
        }
    }

    fn read_publisher(scan: &mut Scan, key: &str, id: &str, senders: Vec<SenderSnapshot>) {
        scan.bind(
            key,
            NodeId { connection_id: id.to_string(), database: "shop".to_string() },
            id.to_string(),
        );
        scan.apply_remote_snapshot(
            key,
            NodeSnapshot {
                node: NodeId { connection_id: id.to_string(), database: "shop".to_string() },
                server_addr: Some(id.to_string()),
                server_port: Some(5432),
                senders,
                ..Default::default()
            },
            Vec::new(),
        );
    }

    #[test]
    fn ambiguous_publishers_stay_unresolved_after_confirmed_reads() {
        // The production path (bind + read) confirms the boxes. Reading the first
        // publisher alone may resolve the link on clean evidence, but the second
        // publisher's contradictory report must revoke it: a confirmed box is not a
        // confirmed link, and no automatic evidence may dominate later contradictions.
        let mut scan = Scan::new(&target("pg1", "shop"));
        let mut seed = seed_snapshot();
        seed.subscriptions = vec![subscription("sub_shared", Some(upstream("pg2", 5432)))];
        seed.senders.clear();
        scan.apply_seed_snapshot(seed, Vec::new());
        scan.seed_node_mut().reported = Some(upstream("pg1", 9999));
        let first = scan.links[0].publisher.clone();
        let second = scan.fresh_upstream_node(Some(upstream("pg3", 5432)), "other", None);
        // Both boxes are assigned before either is read, as the picker allows.
        for (key, id) in [(first.as_str(), "pg2"), (second.as_str(), "pg3")] {
            scan.bind(key, NodeId { connection_id: id.to_string(), database: "shop".to_string() }, id.to_string());
        }
        read_publisher(&mut scan, &first, "pg2", vec![shared_sender("sub_shared")]);
        read_publisher(&mut scan, &second, "pg3", vec![shared_sender("sub_shared")]);
        assert!(scan.links.iter().all(|link| !link.resolved), "{:?}", scan.links);
        assert!(matches!(scan.resolved_topology(), Err(DraftError::Empty)));
    }

    #[test]
    fn an_unparseable_upstream_never_auto_completes_on_names() {
        // A conninfo that fails to parse is positive ambiguity evidence: neither the
        // subscription report nor a sender report may auto-complete the link onto a
        // node that was read for another report. The user's own assignment of the
        // report's box may still resolve it.
        let mut scan = Scan::new(&target("pg1", "shop"));
        let mut seed = seed_snapshot();
        seed.subscriptions = vec![
            subscription("sub_known", Some(upstream("pg2", 5432))),
            SubSnapshot {
                upstream_error: Some("multiple hosts".to_string()),
                ..subscription("sub_broken", None)
            },
        ];
        seed.senders.clear();
        scan.apply_seed_snapshot(seed, Vec::new());
        let known = scan.links.iter().find(|link| link.subscription == "sub_known").unwrap().publisher.clone();
        let broken = scan.links.iter().find(|link| link.subscription == "sub_broken").unwrap().publisher.clone();
        // pg2 is read for sub_known's report; its catalog also shows a sender named
        // sub_broken (another subscriber reusing the name).
        read_publisher(&mut scan, &known, "pg2", vec![shared_sender("sub_known"), shared_sender("sub_broken")]);
        let link = scan
            .links
            .iter()
            .find(|link| link.subscription == "sub_broken" && link.subscriber == SEED_KEY)
            .unwrap();
        assert!(!link.resolved, "{:?}", scan.links);
        assert_eq!(link.publisher, broken, "the report keeps its own grey box: {:?}", scan.links);
        // The user assigns the report's own box and reads it: the explicit pick resolves.
        read_publisher(&mut scan, &broken, "pg3", vec![shared_sender("sub_broken")]);
        let link = scan
            .links
            .iter()
            .find(|link| link.subscription == "sub_broken" && link.subscriber == SEED_KEY)
            .unwrap();
        assert!(link.resolved, "{:?}", scan.links);
        assert_eq!(link.publisher, broken);
    }

    #[test]
    fn sender_endpoints_carry_no_ephemeral_port() {
        let sender = SenderSnapshot {
            slot_name: Some("slot_a".to_string()),
            application_name: Some("sub_a".to_string()),
            client_addr: Some("10.0.0.2/32".to_string()),
            client_port: Some(51344),
            state: "streaming".to_string(),
        };
        let endpoint = sender_endpoint(&sender);
        assert_eq!(endpoint.host.as_deref(), Some("10.0.0.2/32"));
        assert_eq!(endpoint.port, None, "the client port is ephemeral, not the peer's listening port");
        // A reconnect changes the ephemeral port but not the logical sender identity.
        let reconnected = SenderSnapshot { client_port: Some(51345), ..sender.clone() };
        assert!(same_sender_identity(&sender, &reconnected));
    }

    #[test]
    fn a_reciprocal_override_never_picks_among_several_endpoint_boxes() {
        let mut scan = Scan::new(&target("pg1", "shop"));
        let endpoint = upstream("pg2", 5432);
        let first = scan.fresh_upstream_node(Some(endpoint.clone()), "sub_a", None);
        let second = scan.fresh_upstream_node(Some(endpoint.clone()), "sub_b", None);
        assert_ne!(first, second);
        assert!(
            !scan.reciprocal_override_is_unambiguous(SEED_KEY, Some(&endpoint)),
            "several exact endpoint boxes stay ambiguous even when a proof names one"
        );
        scan.nodes.retain(|node| node.key != second);
        assert!(
            scan.reciprocal_override_is_unambiguous(SEED_KEY, Some(&endpoint)),
            "a single exact candidate (a stale duplicate included) may pass"
        );
        assert!(
            scan.reciprocal_override_is_unambiguous(SEED_KEY, Some(&upstream("pg9", 5432))),
            "no exact candidate lets the proof reconcile report shapes"
        );
        let _ = first;
    }
}
