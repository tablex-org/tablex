//! The folders of the sidebar a connection is in, read from the app's `sidebar-preferences.json`
//! (the same file the app writes), for `list_connections`: only the group names and how they nest.
//! Anything unreadable is "no folders": the list is a convenience, never a gate. (A folder's own
//! "Ask before agent changes" level, [`agent_changes_by_connection`], is read from the same file; a
//! file that cannot be read has none, so the connection's type and the global level apply.)

use serde::Deserialize;
use std::collections::HashMap;

#[derive(Deserialize)]
struct Group {
    id: String,
    name: String,
    /// The folder's "Ask before agent changes" level (`agent.changes` of the connection, as the file
    /// has it); absent is "Default".
    #[serde(default, deserialize_with = "crate::profile::lenient_level_text")]
    agent_changes: Option<String>,
    #[serde(default)]
    parent: Option<String>,
}

#[derive(Deserialize)]
struct Placement {
    id: String,
    #[serde(default)]
    group: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Preferences {
    groups: Vec<Group>,
    connections: Vec<Placement>,
}

/// The most levels of folders followed (the app forbids cycles; a hand-edited file is not trusted).
const MAX_DEPTH: usize = 16;

/// Connection id (lower case) to its folders, outermost first, from the app's sidebar file.
pub fn folders_by_connection() -> HashMap<String, Vec<String>> {
    let Some(path) = crate::platform::app_data_dir().map(|dir| dir.join("sidebar-preferences.json")) else {
        return HashMap::new();
    };
    let Ok(bytes) = std::fs::read(path) else {
        return HashMap::new();
    };
    folders_in(&bytes)
}

/// [`folders_by_connection`] for the text of the file.
pub fn folders_in(bytes: &[u8]) -> HashMap<String, Vec<String>> {
    let preferences: Preferences = serde_json::from_slice(bytes).unwrap_or_default();
    let groups: HashMap<&str, &Group> = preferences.groups.iter().map(|group| (group.id.as_str(), group)).collect();
    let mut folders = HashMap::new();
    for placement in &preferences.connections {
        let mut path = Vec::new();
        let mut next = placement.group.as_deref();
        while let Some(group) = next.and_then(|id| groups.get(id)) {
            if path.len() >= MAX_DEPTH {
                break;
            }
            path.push(group.name.trim().chars().take(100).collect::<String>());
            next = group.parent.as_deref();
        }
        path.reverse();
        if !path.is_empty() {
            folders.insert(placement.id.to_ascii_lowercase(), path);
        }
    }
    folders
}

/// A folder of the sidebar as the agent settings see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    pub id: String,
    pub name: String,
    pub parent: Option<String>,
    /// The folder's own "Ask before agent changes" level, as the file has it (`None`: Default).
    pub level: Option<String>,
}

/// The folders and where each connection sits (connection id in lower case to folder id).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Layout {
    pub folders: Vec<Folder>,
    pub placements: HashMap<String, String>,
}

/// [`Layout`] of the app's sidebar file; unreadable is empty.
pub fn layout() -> Layout {
    let Some(path) = crate::platform::app_data_dir().map(|dir| dir.join("sidebar-preferences.json")) else {
        return Layout::default();
    };
    std::fs::read(path).map(|bytes| layout_in(&bytes)).unwrap_or_default()
}

/// [`layout`] for the text of the file.
pub fn layout_in(bytes: &[u8]) -> Layout {
    let preferences: Preferences = serde_json::from_slice(bytes).unwrap_or_default();
    Layout {
        folders: preferences
            .groups
            .iter()
            .map(|group| Folder {
                id: group.id.clone(),
                name: group.name.clone(),
                parent: group.parent.clone(),
                level: group.agent_changes.clone(),
            })
            .collect(),
        placements: preferences
            .connections
            .iter()
            .filter_map(|placement| Some((placement.id.to_ascii_lowercase(), placement.group.clone()?)))
            .collect(),
    }
}

/// Connection id (lower case) to the "Ask before agent changes" level of the nearest folder around it
/// that sets one, as the file has it, from the app's sidebar file.
pub fn agent_changes_by_connection() -> HashMap<String, String> {
    let Some(path) = crate::platform::app_data_dir().map(|dir| dir.join("sidebar-preferences.json")) else {
        return HashMap::new();
    };
    let Ok(bytes) = std::fs::read(path) else {
        return HashMap::new();
    };
    agent_changes_in(&bytes)
}

/// [`agent_changes_by_connection`] for the text of the file.
pub fn agent_changes_in(bytes: &[u8]) -> HashMap<String, String> {
    let preferences: Preferences = serde_json::from_slice(bytes).unwrap_or_default();
    let groups: HashMap<&str, &Group> = preferences.groups.iter().map(|group| (group.id.as_str(), group)).collect();
    let mut levels = HashMap::new();
    for placement in &preferences.connections {
        let mut next = placement.group.as_deref();
        for _ in 0..MAX_DEPTH {
            let Some(group) = next.and_then(|id| groups.get(id)) else { break };
            if let Some(level) = &group.agent_changes {
                levels.insert(placement.id.to_ascii_lowercase(), level.clone());
                break;
            }
            next = group.parent.as_deref();
        }
    }
    levels
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_nearest_folder_that_sets_a_level_wins() {
        let file = br#"{"groups":[{"id":"g1","name":"Work","parent":null,"order":0,"agent_changes":"every"},
            {"id":"g2","name":"Shop","parent":"g1","order":0},
            {"id":"g3","name":"Lab","parent":"g1","order":1,"agent_changes":"never"},
            {"id":"g4","name":"Odd","parent":null,"order":2,"agent_changes":7}],
            "connections":[{"id":"A","group":"g2"},{"id":"b","group":"g3"},{"id":"c","group":null},{"id":"d","group":"g4"},{"id":"e","group":"g1"}]}"#;
        let levels = agent_changes_in(file);
        assert_eq!(levels.get("a").map(String::as_str), Some("every"), "inherited from the parent");
        assert_eq!(levels.get("b").map(String::as_str), Some("never"), "the nearest one");
        assert_eq!(levels.get("c"), None, "no folder");
        assert_eq!(levels.get("d").map(String::as_str), Some(""), "a value that is not text reads as an unknown id");
        assert_eq!(levels.get("e").map(String::as_str), Some("every"));
        assert!(agent_changes_in(b"not json").is_empty());
    }

    #[test]
    fn a_connection_gets_the_names_of_its_folders_outermost_first() {
        let file = br#"{"groups":[{"id":"g1","name":"Work","parent":null,"order":0},{"id":"g2","name":"Shop","parent":"g1","order":0}],
            "connections":[{"id":"ABC","group":"g2","order":0},{"id":"def","group":null,"order":1},{"id":"ghi","group":"missing","order":2}],"sort":"name"}"#;
        let folders = folders_in(file);
        assert_eq!(folders.get("abc"), Some(&vec!["Work".to_owned(), "Shop".to_owned()]));
        assert!(!folders.contains_key("def") && !folders.contains_key("ghi"));
    }

    #[test]
    fn a_cycle_or_garbage_gives_a_short_path_or_none() {
        let cycle = br#"{"groups":[{"id":"a","name":"A","parent":"b"},{"id":"b","name":"B","parent":"a"}],"connections":[{"id":"x","group":"a"}]}"#;
        assert!(folders_in(cycle)["x"].len() <= MAX_DEPTH);
        assert!(folders_in(b"not json").is_empty());
        assert!(folders_in(b"[]").is_empty());
    }
}
