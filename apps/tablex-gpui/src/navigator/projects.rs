//! The open team projects in the tree: a header per project, its connections (ordinary connection rows, so
//! they connect, expand and query like any other) and its `queries/` folder. The app hands the model the
//! rows' data ([`ProjectNode`]); nothing here reads a disk.

use super::*;

/// One folder or `.sql` file below a project's `queries/`, `path` relative to the project folder and
/// `/`-separated. The list is in tree order: a folder, then what is in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectEntry {
    pub path: String,
    pub dir: bool,
}

/// An open project as the tree lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectNode {
    /// The project's folder: what the rows' ids carry.
    pub id: String,
    /// The header's text (name, and its Git state when it has one).
    pub label: String,
    /// The ids of its connections, in the order they are listed.
    pub connections: Vec<String>,
    pub entries: Vec<ProjectEntry>,
}

/// The folder every project's saved queries live in.
const QUERIES: &str = "queries";

impl NavigatorState {
    /// Replaces the open projects. The rows follow.
    pub fn set_projects(&mut self, projects: Vec<ProjectNode>) {
        if self.projects == projects {
            return;
        }
        self.projects = projects;
        self.generation += 1;
        self.rebuild_visible();
    }

    /// The ids of the connections the tree lists under a project rather than among the others.
    pub(super) fn project_connection_ids(&self) -> HashSet<&str> {
        self.projects.iter().flat_map(|project| project.connections.iter().map(String::as_str)).collect()
    }

    /// A header or a folder of a project opens and closes.
    pub(super) fn toggle_project_node(&mut self, id: &NavigatorNodeId) {
        if !self.collapsed_projects.insert(id.clone()) {
            self.collapsed_projects.remove(id);
        }
        self.rebuild_visible();
    }

    /// The projects' rows: before the connections, hidden while a search narrows the tree (as Bookmarks are).
    pub(super) fn append_projects(&self, rows: &mut Vec<NavigatorRow>, visited: &mut HashSet<NavigatorNodeId>) {
        if self.search_active() {
            return;
        }
        for project in &self.projects {
            let id = NavigatorNodeId::ProjectSection { project: project.id.clone() };
            let open = !self.collapsed_projects.contains(&id);
            rows.push(NavigatorRow {
                id,
                label: project.label.clone(),
                depth: 0,
                expandable: true,
                expanded: open,
                load: None,
                disabled: false,
            });
            if !open {
                continue;
            }
            for connection in project.connections.iter().filter_map(|id| self.connection_lookup.get(id)).filter_map(|at| self.connections.get(*at)) {
                self.append_connection(connection, 1, rows, visited);
            }
            let root = NavigatorNodeId::ProjectEntry { project: project.id.clone(), path: QUERIES.into(), dir: true };
            let queries_open = !self.collapsed_projects.contains(&root);
            rows.push(NavigatorRow {
                id: root,
                label: QUERIES.into(),
                depth: 1,
                expandable: true,
                expanded: queries_open,
                load: None,
                disabled: false,
            });
            if !queries_open {
                continue;
            }
            // Under a folder that is closed nothing is listed: `hidden_under` is that folder's path.
            let mut hidden_under: Option<&str> = None;
            for entry in &project.entries {
                if let Some(closed) = hidden_under {
                    if entry.path.len() > closed.len() && entry.path.starts_with(closed) && entry.path.as_bytes()[closed.len()] == b'/' {
                        continue;
                    }
                    hidden_under = None;
                }
                let id = NavigatorNodeId::ProjectEntry { project: project.id.clone(), path: entry.path.clone(), dir: entry.dir };
                let expanded = entry.dir && !self.collapsed_projects.contains(&id);
                if entry.dir && !expanded {
                    hidden_under = Some(entry.path.as_str());
                }
                let relative = entry.path.strip_prefix(QUERIES).unwrap_or(&entry.path).trim_start_matches('/');
                let depth = 1 + relative.split('/').count();
                rows.push(NavigatorRow {
                    label: relative.rsplit('/').next().unwrap_or(relative).to_owned(),
                    id,
                    depth,
                    expandable: entry.dir,
                    expanded,
                    load: None,
                    disabled: false,
                });
            }
        }
    }
}
