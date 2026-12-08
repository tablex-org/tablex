//! The connections of the Git projects open in the app, as the agent tools see them (see
//! [`AgentConnections::with_projects`](crate::connect::AgentConnections::with_projects)).
//!
//! The projects come from the app's `projects.json` (the open ones, and the folders the user
//! trusted), and every connection file is read the way the app reads it ([`project::load`],
//! [`Project::connections`]): `${NAME}` from the environment, never from a variable whose name looks
//! like a credential; the local overrides merged in; the route (SSH tunnel, proxy) switched off in a
//! folder nobody trusted. What the tools get is a [`SavedConnectionRecord`] with no secret in it (the
//! passwords stay in the credential store under the connection's id), and the reason a connection
//! cannot be used: a folder that is not trusted, a variable that is not set, a file that does not
//! read. The reason never holds a path or a value.

use crate::project::{self, ProjectConnection, ProjectError, ProjectsState};
use std::path::{Path, PathBuf};

/// One connection of one open project.
pub(crate) struct Row {
    /// The project's name.
    pub(crate) project: String,
    /// The user said to trust the folder: until then its connections may not connect from here.
    pub(crate) trusted: bool,
    pub(crate) connection: ProjectConnection,
}

impl Row {
    /// Why the connection cannot be used now, in words for the model, or `None` when it can.
    pub(crate) fn unavailable(&self) -> Option<String> {
        if !self.trusted {
            return Some(format!(
                "the project `{}` is not trusted: its connection files came with a Git repository, so tablex asks before they connect. Open the project in tablex and trust the folder, then try again",
                self.project
            ));
        }
        self.connection.error.as_ref().map(|error| match error {
            ProjectError::MissingEnv { name, .. } => format!(
                "the connection file of project `{}` uses the environment variable `{name}`, which is not set where tablex-mcp runs. Set it in the environment of the program that starts the MCP server, then try again",
                self.project
            ),
            ProjectError::SecretEnv { name, .. } => format!(
                "the connection file of project `{}` reads the variable `{name}`, whose name looks like a credential: it is never expanded. Keep the password in tablex's credential store instead",
                self.project
            ),
            ProjectError::Message(_) => format!(
                "the connection file of project `{}` has an error: open the project in tablex to see and fix it",
                self.project
            ),
        })
    }
}

/// The connections of every project `state_path` (the app's `projects.json`) says is open, with
/// `env` for `${NAME}`. A state file that is not there or cannot be read, or a folder that is gone
/// or has no readable manifest, lists nothing.
pub(crate) fn rows(state_path: &Path, env: &dyn Fn(&str) -> Option<String>) -> Vec<Row> {
    let Ok(state) = ProjectsState::load(state_path) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    let mut seen: Vec<PathBuf> = Vec::new();
    for open in &state.open {
        let root = PathBuf::from(open);
        if seen.contains(&root) {
            continue;
        }
        seen.push(root.clone());
        let Ok(loaded) = project::load(&root) else {
            continue;
        };
        // The trust is asked of the folder as the app remembered it, and of the repository around it.
        let trusted = state.is_trusted(&root, project::repo_root(&root).as_deref());
        let name = loaded.name();
        rows.extend(loaded.connections(trusted, env).into_iter().map(|connection| Row {
            project: name.clone(),
            trusted,
            connection,
        }));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| pairs.iter().find(|(key, _)| *key == name).map(|(_, value)| (*value).to_owned())
    }

    struct Rig {
        _dir: tempfile::TempDir,
        root: PathBuf,
        state: PathBuf,
    }

    fn rig(trusted: bool) -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("shop");
        project::create(&root, "Shop").unwrap();
        std::fs::write(
            root.join("connections/main.toml"),
            "name = \"Main\"\ntype = \"postgresql\"\nhost = \"${DB_HOST:-db.internal}\"\nport = 5432\ndatabase = \"orders\"\nuser = \"${DB_USER}\"\n",
        )
        .unwrap();
        std::fs::write(
            root.join("connections/secret.toml"),
            "name = \"Leaky\"\ntype = \"postgresql\"\nhost = \"${AWS_SECRET_ACCESS_KEY}\"\n",
        )
        .unwrap();
        let mut state = ProjectsState::default();
        state.opened(&root);
        if trusted {
            state.trust(&root, project::repo_root(&root).as_deref());
        }
        let path = dir.path().join("projects.json");
        state.save(&path).unwrap();
        Rig { root, state: path, _dir: dir }
    }

    fn row<'a>(rows: &'a [Row], name: &str) -> &'a Row {
        rows.iter().find(|row| row.connection.record.name == name).unwrap_or_else(|| panic!("no {name}"))
    }

    #[test]
    fn a_trusted_projects_connections_are_listed_with_their_variables_resolved() {
        let rig = rig(true);
        let rows = rows(&rig.state, &env_of(&[("DB_USER", "app")]));
        assert_eq!(rows.len(), 2);
        let main = row(&rows, "Main");
        assert_eq!(main.project, "Shop");
        assert_eq!(main.unavailable(), None);
        assert!(main.connection.record.uri.contains("app@db.internal:5432/orders"), "{}", main.connection.record.uri);
        // Never a secret in the record: the password is in the credential store.
        assert!(!main.connection.record.uri.contains("password"));
        let _ = &rig.root;
    }

    #[test]
    fn an_untrusted_project_is_listed_and_not_usable() {
        let rig = rig(false);
        let rows = rows(&rig.state, &env_of(&[("DB_USER", "app")]));
        let main = row(&rows, "Main");
        let reason = main.unavailable().expect("untrusted");
        assert!(reason.contains("not trusted") && reason.contains("Shop"), "{reason}");
        assert!(!reason.contains(rig.root.to_str().unwrap()), "no path in the reason: {reason}");
    }

    #[test]
    fn a_variable_that_is_not_set_is_named_and_a_credential_variable_is_never_read() {
        let rig = rig(true);
        let rows = rows(&rig.state, &env_of(&[("AWS_SECRET_ACCESS_KEY", "hunter2")]));
        let main = row(&rows, "Main");
        let reason = main.unavailable().expect("DB_USER is not set");
        assert!(reason.contains("`DB_USER`"), "{reason}");
        let leaky = row(&rows, "Leaky");
        let reason = leaky.unavailable().expect("a credential variable");
        assert!(reason.contains("AWS_SECRET_ACCESS_KEY") && reason.contains("never expanded"), "{reason}");
        assert!(!format!("{:?}", leaky.connection.record).contains("hunter2"));
    }

    #[test]
    fn no_state_file_or_a_gone_folder_lists_nothing() {
        let rig = rig(true);
        assert!(rows(&rig._dir.path().join("none.json"), &env_of(&[])).is_empty());
        std::fs::remove_dir_all(&rig.root).unwrap();
        assert!(rows(&rig.state, &env_of(&[])).is_empty());
    }
}
