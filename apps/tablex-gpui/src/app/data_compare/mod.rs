//! Data Compare: the rows of a table on one connection set against the rows of a table on another (or the same), the differences
//! listed by key and a script that makes the target like the source.
//!
//! * `core`: how values compare, the merge and partition walks over pages, the script (no GPUI, tested with pages in memory);
//! * `read`: the catalog of a side and the statement its rows are read with;
//! * `pair`: one compare (two tables, or two queries) made of what a worker is given; `multi`: many tables in one run and their script;
//! * `run`: the sessions of a run (dedicated, read-only) and the choice between the walks;
//! * `view`: the tab: the two tables, the options, the differences in a virtualised grid, the script and its actions.
//!
//! Both sides are only ever read. Nothing is written by the compare: Execute hands the checked rows, as statements, to the structure
//! editor's review dialog (a dedicated session, a transaction, the connection's read-only and Production gates, a confirmation of
//! deletes); Open in editor, Copy and Save to file only hand the text over.

pub(in crate::app) mod core;
#[cfg(test)]
mod live;
mod read;
mod multi;
mod pair;
pub(in crate::app) mod run;
mod view;

use std::collections::HashMap;

use gpui::{Context, Entity, Window};

use super::data_transfer::{Namespace, TargetConnection};
use super::*;
pub(in crate::app) use read::Access;
#[cfg(test)]
pub(in crate::app) use read::{Catalog, TableInfo};
pub(in crate::app) use view::DataCompareView;
#[cfg(test)]
pub(in crate::app) use view::{Scope, Snapshot};

/// The entity of each Data Compare tab.
pub(in crate::app) type DataCompareViews = HashMap<u64, Entity<DataCompareView>>;

/// What a compare tab remembers for the next one.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(in crate::app) struct RememberedOptions {
    pub(in crate::app) mode: run::Mode,
    pub(in crate::app) guard_updates: bool,
}

/// Test double: where Data Compare tabs get their catalogs and their pages from.
#[cfg(test)]
pub(in crate::app) struct InjectedFeeds {
    pub(in crate::app) catalog: Box<CatalogOf>,
    pub(in crate::app) feed: Box<FeedOf>,
}

#[cfg(test)]
type CatalogOf = dyn Fn(&Namespace) -> Box<dyn read::Catalog> + Send + Sync;
#[cfg(test)]
type FeedOf = dyn Fn(&Namespace, &str) -> Box<dyn super::data_transfer::reader::PageFeed + Send> + Send + Sync;

/// What a connection's settings say about comparing it.
pub(super) struct CompareGate {
    /// The compare is confirmed first (Production, or a connection that confirms executions).
    pub(super) confirm: bool,
    /// "Production · shop": the connection as the question names it.
    pub(super) subject: String,
}

impl AppRoot {
    /// A SQL connection whose driver describes tables. ClickHouse is one: its key is a sorting key, so several rows can share it, and a
    /// key that does that is reported by the walk (a repeated key) instead of compared wrongly.
    pub(in crate::app) fn data_compare_supported(&self, connection: &str) -> bool {
        // N/A on Spanner for now: the rows' literals and keys are written from a kind's one dialect.
        // N/A on BigQuery for now: each row of the sync script would be a job of its own, billed for the whole table, and its
        // primary keys are not enforced.
        self.schema_compare_supported(connection) && self.compares_structure(connection)
    }

    fn data_compare_connected(&self, connection: &str) -> bool {
        self.scenario_ui.service.is_some() || self.driver_runtime.sessions.contains_key(connection)
    }

    /// The open connections that can be compared.
    pub(in crate::app) fn data_compare_connections(&self) -> Vec<TargetConnection> {
        self.transfer_connections().into_iter().filter(|connection| self.data_compare_supported(&connection.id)).collect()
    }

    /// The schemas of `connection` the navigator has loaded, `current` included.
    pub(in crate::app) fn data_compare_namespaces(&self, connection: &str, current: &Namespace) -> Vec<Namespace> {
        self.transfer_namespaces(connection, current)
    }

    pub(super) fn data_compare_gate(&self, connection: &str) -> CompareGate {
        let effective = self.effective_for(connection);
        let production = effective.connection_type.as_ref().is_some_and(|ty| ty.is_production());
        CompareGate { confirm: effective.confirm_execute || production, subject: self.connection_subject(connection, &effective) }
    }

    /// Where the sessions of `connection` come from: a second session of it (never a SQL tab's), set to read only where the driver can.
    pub(super) fn data_compare_access(&self, connection: &str) -> Result<Access, String> {
        if !self.data_compare_connected(connection) {
            return Err(t!("data_compare.closed").into_owned());
        }
        #[cfg(test)]
        if let Some(injected) = &self.data_compare_injected {
            return Ok(Access::Injected(std::sync::Arc::clone(injected)));
        }
        let saved = self.saved_connections.iter().find(|saved| saved.matches_id(connection)).cloned().ok_or_else(|| t!("data_compare.gone").into_owned())?;
        let read_only = self.driver_capabilities(connection, saved.kind.driver_id()).is_some_and(|capabilities| capabilities.has(engine_driver_api::Capability::QueryReadOnly));
        let virtual_keys = self.virtual_keys.of(&crate::connections::storage_connection_id(connection)).to_vec();
        self.secondary_session_spec(&saved, connection).map(|spec| Access::Driver { spec: Box::new(spec), read_only, kind: saved.kind, virtual_keys })
    }

    /// The table a navigator row stands for, when it can be compared.
    pub(in crate::app) fn data_compare_table_of(&self, id: &NavigatorNodeId) -> Option<(Namespace, String)> {
        let NavigatorNodeId::Object { connection, database, schema, object } = id else { return None };
        if !matches!(self.navigator.object_kind(id), Some(crate::navigator::KindOfObject::Table) | None) || !self.data_compare_supported(connection) {
            return None;
        }
        Some((Namespace { connection: connection.clone(), database: database.clone(), schema: schema.clone() }, object.clone()))
    }

    /// "Compare Data…": a tab for `table` of `source`, its target chosen from the open connections.
    pub(in crate::app) fn open_data_compare(&mut self, source: Namespace, table: String, window: &mut Window, cx: &mut Context<Self>) {
        if !self.data_compare_supported(&source.connection) {
            self.sidebar.notice = Some(t!("data_compare.not_supported").into_owned());
            return cx.notify();
        }
        if !self.data_compare_connected(&source.connection) {
            self.sidebar.notice = Some(t!("data_compare.open_first").into_owned());
            return cx.notify();
        }
        let Some(source_kind) = self.saved_connections.iter().find(|saved| saved.matches_id(&source.connection)).map(|saved| saved.kind) else { return };
        let connections = self.data_compare_connections();
        let connection_name = connections.iter().find(|connection| connection.id == source.connection).map(|connection| connection.name.to_string()).unwrap_or_default();
        let title = if table.is_empty() { t!("data_compare.tab_title_scoped").into_owned() } else { t!("data_compare.tab_title", name = table.clone()).into_owned() };
        let tab_id = self.workspace.open_data_compare_tab(&source.connection, &title);
        let options = self.data_compare_options;
        let (source_connection, source_namespace) = (source.connection.clone(), source.clone());
        let root = cx.entity().downgrade();
        let view = cx.new(|cx| view::DataCompareView::new(root, tab_id, source, table, source_kind, connection_name, connections, options, window, cx));
        self.data_compares.insert(tab_id, view.clone());
        self.activate_tab_ui(tab_id, cx);
        let (source_access, target_access) = (self.data_compare_access(&source_connection), self.data_compare_access(&source_connection));
        let namespaces = self.data_compare_namespaces(&source_connection, &source_namespace);
        view.update(cx, |view, cx| view.start(source_access, target_access, namespaces, window, cx));
        self.notify_chrome(cx);
        cx.notify();
    }

    /// The command palette's: the table selected in the navigator, else the table of the active table tab.
    pub(in crate::app) fn open_data_compare_from_context(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let from_tree = self.navigator.selected().and_then(|id| self.data_compare_table_of(id));
        let from_tab = || {
            let tab = self.workspace.active_tab().filter(|tab| tab.query_mode.is_table_data() && !tab.connection_id.is_empty() && !tab.collection.is_empty())?;
            let schema = tab.schema.clone().unwrap_or_else(|| self.default_schema_of_database(&tab.connection_id, &tab.database));
            let namespace = Namespace { connection: tab.connection_id.clone(), database: tab.database.clone(), schema };
            self.data_compare_supported(&namespace.connection).then(|| (namespace, tab.collection.clone()))
        };
        match from_tree.or_else(from_tab) {
            Some((namespace, table)) => self.open_data_compare(namespace, table, window, cx),
            None => {
                self.sidebar.notice = Some(t!("data_compare.pick_table").into_owned());
                cx.notify();
            }
        }
    }

    /// A tab's own options, remembered for the next one.
    pub(in crate::app) fn remember_data_compare_options(&mut self, options: RememberedOptions) {
        self.data_compare_options = options;
    }
}

/// What a tab being restored from a task reads of the app, taken before the tab is updated (the app is mid-update then).
pub(in crate::app) struct Restore {
    target_namespaces: Vec<Namespace>,
    source_namespaces: Vec<Namespace>,
    target_access: Result<Access, String>,
    source_access: Result<Access, String>,
}

impl AppRoot {
    pub(in crate::app) fn data_compare_restore(&self, source: &Namespace, target: &Namespace) -> Restore {
        Restore {
            target_namespaces: self.data_compare_namespaces(&target.connection, target),
            source_namespaces: self.data_compare_namespaces(&source.connection, source),
            target_access: self.data_compare_access(&target.connection),
            source_access: self.data_compare_access(&source.connection),
        }
    }
}

/// The sides and options of a compare a task runs.
pub(in crate::app) struct TaskCompare {
    pub(in crate::app) source: Namespace,
    pub(in crate::app) target: Namespace,
    pub(in crate::app) what: TaskWhat,
    pub(in crate::app) key: Vec<String>,
    pub(in crate::app) excluded: Vec<String>,
    pub(in crate::app) tolerance: f64,
}

/// What a task compares.
pub(in crate::app) enum TaskWhat {
    /// One table of each side.
    Table { source: String, target: String },
    /// Pairs of tables (source name, target name).
    Tables(Vec<(String, String)>),
    /// A query on each side.
    Queries { source: String, target: String },
}

/// What a Data Compare a task ran found: the counts, and the report to write (the differing rows by key; never applied).
pub(in crate::app) struct DataReport {
    pub(in crate::app) tally: core::Tally,
    pub(in crate::app) text: String,
    /// What the run says of itself when the counts alone do not (many tables: how many were identical, how many failed).
    pub(in crate::app) message: Option<String>,
}

/// The most differing rows a report lists.
const REPORT_ROWS: usize = 10_000;

/// The report of one compare: the key of each differing row (never a value), and how many differences were counted and not listed.
fn report_section(done: &run::Done, prepared: &pair::Prepared) -> String {
    let plan = &prepared.mapping.plan;
    let names: Vec<String> = plan.key.iter().map(|at| plan.columns[*at].source_name.clone()).collect();
    let tally = done.tally;
    let mut text = format!("# Key: {}\n# {} same, {} different, {} only in the source, {} only in the target\n", names.join(", "), tally.same, tally.different, tally.only_source, tally.only_target);
    let key_of = |row: &core::DiffRow| {
        let cells = row.source.as_ref().or(row.target.as_ref());
        plan.key.iter().map(|at| cells.and_then(|cells| cells.get(*at)).and_then(|cell| cell.as_deref()).unwrap_or("NULL").replace(['\n', '\r'], " ")).collect::<Vec<_>>().join(", ")
    };
    for row in &done.store.rows {
        let status = match row.status {
            core::Status::Different => "different",
            core::Status::OnlySource => "only in the source",
            core::Status::OnlyTarget => "only in the target",
        };
        text.push_str(&format!("{status}: {}\n", key_of(row)));
    }
    if done.store.truncated || tally.differences() > done.store.rows.len() as u64 {
        text.push_str(&format!("# {} more differences are counted and not listed\n", tally.differences().saturating_sub(done.store.rows.len() as u64)));
    }
    text
}

impl AppRoot {
    /// One side of a compare as a worker gets it: where it is, and how to open sessions on it.
    pub(in crate::app) fn data_compare_end(&self, namespace: &Namespace) -> Result<pair::End, String> {
        let saved = self.saved_connections.iter().find(|saved| saved.matches_id(&namespace.connection)).ok_or_else(|| t!("data_compare.gone").into_owned())?;
        if !self.data_compare_supported(&namespace.connection) {
            return Err(t!("data_compare.not_supported").into_owned());
        }
        let kind = saved.kind;
        let dialect = self.sql_dialect_for_connection(&namespace.connection).unwrap_or_else(|| crate::sql_table::SqlDialect::for_kind(kind));
        Ok(pair::End { namespace: namespace.clone(), kind, dialect, connection_name: saved.name.clone(), access: self.data_compare_access(&namespace.connection)? })
    }

    /// A Data Compare a task runs: the sides are read (read only, on sessions of their own) and walked; nothing is written to either.
    pub(in crate::app) fn start_data_compare_for_task(
        &mut self,
        spec: TaskCompare,
        control: std::sync::Arc<super::structure_edit::apply::ApplyControl>,
        progress: impl Fn(&core::Tally) + Send + Sync + 'static,
        cx: &mut Context<Self>,
    ) -> Result<gpui::Task<Result<DataReport, String>>, String> {
        let (source, target) = (self.data_compare_end(&spec.source)?, self.data_compare_end(&spec.target)?);
        if let TaskWhat::Table { source: from, target: to } = &spec.what {
            if spec.source == spec.target && from == to {
                return Err(t!("data_compare.err_same_table").into_owned());
            }
        }
        let options = pair::Options { key: spec.key, excluded: spec.excluded.into_iter().collect(), tolerance: spec.tolerance };
        let what = spec.what;
        Ok(cx.background_executor().spawn(async move {
            smol::unblock(move || {
                let header = format!("# tablex data compare report (nothing was applied)\n# Source: {}\n# Target: {}\n", source.namespace.label(), target.namespace.label());
                let failed = |error: core::CompareError| error.to_string();
                match what {
                    TaskWhat::Table { source: from, target: to } => {
                        let (prepared, done) = pair::compare_tables(&source, &from, &target, &to, &options, run::Mode::Auto, &control, REPORT_ROWS, &progress).map_err(failed)?;
                        let text = format!("# tablex data compare report (nothing was applied)\n# Source: {} {from}\n# Target: {} {to}\n{}", source.namespace.label(), target.namespace.label(), report_section(&done, &prepared));
                        Ok(DataReport { tally: done.tally, text, message: None })
                    }
                    TaskWhat::Queries { source: from, target: to } => {
                        let (prepared, done) = pair::compare_queries(&source, &from, &target, &to, &options, run::Mode::Auto, &control, REPORT_ROWS, &progress).map_err(failed)?;
                        let text = format!("{header}# Compared: the result of a query on each side\n{}", report_section(&done, &prepared));
                        Ok(DataReport { tally: done.tally, text, message: None })
                    }
                    TaskWhat::Tables(pairs) => {
                        let mut text = header;
                        let (mut total, mut summary) = (core::Tally::default(), core::pairing::Summary::default());
                        let mut left = REPORT_ROWS;
                        for (from, to) in &pairs {
                            if control.is_cancelled() {
                                return Err(core::CompareError::Cancelled.to_string());
                            }
                            text.push_str(&format!("\n## {from} -> {to}\n"));
                            match pair::compare_tables(&source, from, &target, to, &options, run::Mode::Auto, &control, left.min(1_000), &progress) {
                                Ok((prepared, done)) => {
                                    left = left.saturating_sub(done.store.rows.len());
                                    if done.tally.differences() == 0 {
                                        summary.identical += 1;
                                    } else {
                                        summary.differs += 1;
                                    }
                                    text.push_str(&report_section(&done, &prepared));
                                    total.same += done.tally.same;
                                    total.different += done.tally.different;
                                    total.only_source += done.tally.only_source;
                                    total.only_target += done.tally.only_target;
                                }
                                Err(core::CompareError::Cancelled) => return Err(core::CompareError::Cancelled.to_string()),
                                Err(error) => {
                                    summary.errors += 1;
                                    text.push_str(&format!("error: {}\n", error.to_string().replace(['\n', '\r'], " ")));
                                }
                            }
                        }
                        let message = t!("tasks.data_compare_tables_done", tables = pairs.len(), identical = summary.identical, differs = summary.differs, errors = summary.errors, rows = total.differences()).into_owned();
                        Ok(DataReport { tally: total, text, message: Some(message) })
                    }
                }
            })
            .await
        }))
    }
}
