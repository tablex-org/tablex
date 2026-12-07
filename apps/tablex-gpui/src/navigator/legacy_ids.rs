//! Ids saved before 0.1.18, when a driver's node id was the tree's id as it came (a MongoDB
//! collection was `orders`, whatever its database). A row below the top level is now scoped by its
//! parent ([`provider_child_id`]); a pin or a remembered open node of the old form finds its row
//! again when a row whose driver id it names loads, and takes that row's id. Top-level rows kept
//! their ids and need nothing.
//!
//! The old id did not say which database it meant, so the first row that claims it gets it (the
//! old build showed it on every row of that name). Only ids of the old form are noted: one already
//! in the scoped form (a pin made by this version) is skipped, so a user whose pins are all new
//! has nothing waiting, and no row load looks anything up. Only connections with old ids look rows
//! up, by string, without allocating.

use super::*;

impl NavigatorState {
    /// Notes the provider ids of the pins and the remembered tree, which may be old ones.
    pub(super) fn note_legacy_ids(&mut self) {
        self.legacy_ids.clear();
        let remembered = self.remembered_tree.values().flatten();
        for id in self.node_pins.keys().chain(remembered) {
            if let NavigatorNodeId::Provider { connection, node } = id {
                // An id in the scoped form is already a new one: no row would ever claim it.
                if !is_scoped_provider_id(node) {
                    self.legacy_ids.entry(connection.clone()).or_default().insert(node.clone());
                }
            }
        }
    }

    /// `id`, a row just loaded with the driver id `driver_id`, takes what was saved under the old
    /// form of its id.
    pub(super) fn adopt_legacy_id(&mut self, id: &NavigatorNodeId, driver_id: &str) {
        let NavigatorNodeId::Provider { connection, node } = id else {
            return;
        };
        let Some(waiting) = self.legacy_ids.get_mut(connection) else {
            return;
        };
        if !waiting.remove(driver_id) {
            return;
        }
        if waiting.is_empty() {
            self.legacy_ids.remove(connection);
        }
        // A top-level row has the id it always had: what was saved under it is its own.
        if node == driver_id {
            return;
        }
        let legacy = NavigatorNodeId::Provider { connection: connection.clone(), node: driver_id.to_owned() };
        // A loaded row with that id is a top-level one: the id is its own, not an old one.
        if self.labels.contains_key(&legacy) {
            return;
        }
        if let Some(slot) = self.node_pins.remove(&legacy) {
            self.node_pins.entry(id.clone()).or_insert(slot);
            self.migrated_pins.push((legacy.clone(), id.clone()));
        }
        if let Some(nodes) = self.remembered_tree.get_mut(connection) {
            for node in nodes.iter_mut().filter(|node| **node == legacy) {
                *node = id.clone();
            }
        }
    }

    /// The pins moved to a new id since the last call, (old, new), for the app to store.
    pub fn take_migrated_pins(&mut self) -> Vec<(NavigatorNodeId, NavigatorNodeId)> {
        std::mem::take(&mut self.migrated_pins)
    }
}
