//! The app side of "Generate Test Data": opening the tab, describing the table, reading the parent keys, the gates, and the
//! worker thread of the load (the import's own `run`, fed by the generated rows).

use crate::app::run_notice::RunEnd;
use std::sync::Arc;

use engine_driver_api::Capability;
use gpui::{Context, Window};

use super::super::data_import::run::{self, ColumnPlan, Load, LoadSettings, Outcome, Progress, Report};
use super::super::data_import::{DriverWriter, Gate};
use super::super::structure_edit::apply::{ApplyControl, TableOrigin};
use super::super::*;
use super::infer::ColumnInfo;
use super::mongo::{shape_of, MongoShape, MongoWriter};
use super::source::{self, KeyQuery, Lookups, MockSource};
use super::view::MockView;
use crate::catalog::TableProperties;
use crate::import::infer::Hints;
use crate::mock_data::rows::{RowMaker, TableSpec};

/// Everything a run needs, captured when it is started.
pub(super) struct MockRequest {
    pub(super) tab_id: u64,
    pub(super) origin: TableOrigin,
    pub(super) spec: TableSpec,
    pub(super) plans: Vec<ColumnPlan>,
    pub(super) rows: u64,
    pub(super) settings: LoadSettings,
    /// A MongoDB collection: the fields and their kinds.
    pub(super) mongo: Option<MongoShape>,
}

/// The wizard's entity of a test data tab.
pub(in crate::app) type MockViews = std::collections::HashMap<u64, gpui::Entity<MockView>>;

impl AppRoot {
    /// What the connection allows.
    pub(in crate::app) fn mock_data_gate(&self, connection: &str) -> Result<Gate, String> {
        let activity = tstatic!("mock_data.activity");
        let Some(saved) = self.saved_connections.iter().find(|saved| saved.matches_id(connection)).filter(|saved| saved.kind == ConnectionKind::Mongodb) else {
            return self.write_gate(connection, activity);
        };
        // A collection: no SQL dialect, and the driver inserts through its command or a mutation per document.
        if let Some(message) = self.read_only_connection_message(connection, &t!("data_import.data_is", activity = activity).into_owned()) {
            return Err(message);
        }
        if self.scenario_ui.service.is_none() {
            let capabilities = self.driver_capabilities(connection, saved.kind.driver_id()).ok_or_else(|| t!("data_import.the_connection_is_not_open").into_owned())?;
            if !capabilities.has(Capability::MongoCommand) && !capabilities.has(Capability::MutationInsert) {
                return Err(tstatic!("data_import.this_driver_cannot_insert_rows").to_owned());
            }
        }
        let effective = self.effective_for(connection);
        let confirm = effective.confirm_execute || effective.connection_type.as_ref().is_some_and(|ty| ty.is_production());
        Ok(Gate { kind: saved.kind, confirm, subject: self.connection_subject(connection, &effective) })
    }

    /// Whether "Generate Test Data…" is offered on `collection` of a MongoDB connection: a writable one.
    pub(in crate::app) fn mock_data_collection_of(&self, connection: &str, database: &str, collection: Option<&str>) -> Option<TableOrigin> {
        let collection = collection.filter(|name| !name.is_empty() && !database.is_empty())?;
        if !self.saved_connections.iter().any(|saved| saved.matches_id(connection) && saved.kind == ConnectionKind::Mongodb) || self.effective_for(connection).read_only {
            return None;
        }
        Some(TableOrigin { connection: connection.to_owned(), database: database.to_owned(), schema: String::new(), object: collection.to_owned() })
    }

    /// Whether "Generate Test Data…" is offered on the table row `id`: a table of a SQL connection that is not read-only.
    pub(in crate::app) fn mock_data_table_of(&self, id: &NavigatorNodeId) -> Option<TableOrigin> {
        let NavigatorNodeId::Object { connection, database, schema, object } = id else { return None };
        if !matches!(self.navigator.object_kind(id), Some(crate::navigator::KindOfObject::Table) | None) {
            return None;
        }
        let saved = self.saved_connections.iter().find(|saved| saved.matches_id(connection))?;
        crate::sql_ddl::dialect_for(saved.kind)?;
        // N/A on Spanner for now: the generated rows are written as literals of a kind's one dialect. BigQuery has one.
        if saved.kind == crate::connections::ConnectionKind::Spanner {
            return None;
        }
        if self.effective_for(connection).read_only {
            return None;
        }
        Some(TableOrigin { connection: connection.clone(), database: database.clone(), schema: schema.clone(), object: object.clone() })
    }

    /// The table the Test Data tab `tab_id` was opened on ("Reopen Closed Tab").
    pub(in crate::app) fn mock_data_origin_of_tab(&self, tab_id: u64, cx: &gpui::App) -> Option<TableOrigin> {
        Some(self.mock_datas.get(&tab_id)?.read(cx).origin.clone())
    }

    /// "Generate Test Data…" on `origin` (a table).
    pub(in crate::app) fn open_mock_data(&mut self, origin: TableOrigin, window: &mut Window, cx: &mut Context<Self>) {
        let gate = match self.mock_data_gate(&origin.connection) {
            Ok(gate) => gate,
            Err(message) => {
                self.sidebar.notice = Some(message);
                return cx.notify();
            }
        };
        let production = self.effective_for(&origin.connection).connection_type.as_ref().is_some_and(|ty| ty.is_production());
        let title = t!("mock_data.tab_title", table = origin.object).into_owned();
        let schema = Some(origin.schema.as_str()).filter(|schema| !schema.is_empty());
        let tab_id = self.workspace.open_mock_data_tab(&origin.connection, &origin.database, schema, &title);
        let root = cx.entity().downgrade();
        let view = cx.new(|cx| MockView::new(root, tab_id, origin, gate.kind, production, window, cx));
        self.mock_datas.insert(tab_id, view.clone());
        self.activate_tab_ui(tab_id, cx);
        // After this update ends: the wizard asks the app for the table's columns.
        window.defer(cx, move |window, cx| view.update(cx, |view, cx| view.start(window, cx)));
        cx.notify();
    }

    /// The command palette's: the table selected in the navigator, else the one of the active data tab.
    pub(in crate::app) fn open_mock_data_from_context(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let from_tree = self.navigator.selected().and_then(|id| self.mock_data_table_of(id).or_else(|| self.mongo_node_target(id).and_then(|target| self.mock_data_collection_of(&target.connection, &target.database, target.collection.as_deref()))));
        let from_tab = || {
            let tab = self.workspace.active_tab().filter(|tab| !tab.connection_id.is_empty() && !tab.collection.is_empty())?;
            if let Some(origin) = self.mock_data_collection_of(&tab.connection_id, &tab.database, Some(&tab.collection)) {
                return Some(origin);
            }
            if !tab.query_mode.is_table_data() {
                return None;
            }
            let schema = tab.schema.clone().unwrap_or_else(|| self.default_schema_of_database(&tab.connection_id, &tab.database));
            let id = NavigatorNodeId::Object { connection: tab.connection_id.clone(), database: tab.database.clone(), schema, object: tab.collection.clone() };
            self.mock_data_table_of(&id)
        };
        match from_tree.or_else(from_tab) {
            Some(origin) => self.open_mock_data(origin, window, cx),
            None => {
                self.sidebar.notice = Some(t!("mock_data.pick_table").into_owned());
                cx.notify();
            }
        }
    }

    /// The fields of a MongoDB collection, from a sample of its documents, off the UI thread.
    pub(super) fn sample_mock_collection(&mut self, origin: &TableOrigin, cx: &mut Context<Self>) -> gpui::Task<Result<(Vec<ColumnInfo>, MongoShape), String>> {
        let command = self.driver_capabilities(&origin.connection, ConnectionKind::Mongodb.driver_id()).is_none_or(|capabilities| capabilities.has(Capability::MongoCommand));
        let source = self.data_dictionary_mongo_source(&origin.connection, &origin.database, None);
        let collection = origin.object.clone();
        cx.background_executor().spawn(async move {
            smol::unblock(move || {
                let sample = source?.sample(&collection, crate::mongo_sample::DEFAULT_SIZE, &std::sync::atomic::AtomicBool::new(false))?;
                shape_of(&sample, command).ok_or_else(|| t!("mock_data.collection_is_empty", collection = collection).into_owned())
            })
            .await
        })
    }

    /// Whether the test data run on `tab_id` is writing right now.
    pub(in crate::app) fn mock_data_running(&self, tab_id: u64, cx: &gpui::App) -> bool {
        self.mock_datas.get(&tab_id).is_some_and(|view| view.read(cx).running())
    }

    /// The table's description, off the UI thread.
    pub(super) fn describe_mock_target(&mut self, origin: &TableOrigin, cx: &mut Context<Self>) -> gpui::Task<Result<TableProperties, String>> {
        if let Some(service) = self.scenario_ui.service.as_ref() {
            let result = crate::ui_fixture_properties::table_properties(service.scenario().fixture, &origin.connection, &origin.schema, &origin.object);
            return cx.spawn(async move |_, _| result.map_err(|error| error.to_string()));
        }
        let key = crate::properties_model::PropertiesKey {
            connection: origin.connection.clone(),
            database: origin.database.clone(),
            schema: origin.schema.clone(),
            object: origin.object.clone(),
            session: self.driver_runtime.connection_ids.get(&origin.connection).copied().unwrap_or(0),
        };
        match self.spawn_describe(&key, cx) {
            Ok(work) => cx.spawn(async move |_, _| work.await.map_err(|error| crate::sessions::redact_secrets(&error.to_string()))),
            Err(error) => cx.spawn(async move |_, _| Err(error.to_string())),
        }
    }

    /// The parent keys of the table's foreign keys and (PostgreSQL) the labels of the enum types, read on a session of their own.
    pub(super) fn read_mock_lookups(&mut self, origin: &TableOrigin, kind: ConnectionKind, queries: Vec<KeyQuery>, enums: bool, cx: &mut Context<Self>) -> gpui::Task<Result<Lookups, String>> {
        if self.scenario_ui.service.is_some() {
            return cx.spawn(async move |_, _| Ok(Lookups { keys: queries.iter().map(|_| None).collect(), ..Lookups::default() }));
        }
        let Some(saved) = self.saved_connections.iter().find(|saved| saved.matches_id(&origin.connection)).cloned() else {
            return cx.spawn(async move |_, _| Err(t!("data_import.this_connection_no_longer_exists").into_owned()));
        };
        let spec = match self.secondary_session_spec(&saved, &origin.connection) {
            Ok(spec) => spec,
            Err(message) => return cx.spawn(async move |_, _| Err(message)),
        };
        let table = source::target_of(origin);
        let own_schema = origin.schema.clone();
        cx.background_executor().spawn(async move {
            smol::unblock(move || {
                let mut writer = DriverWriter::open(spec, table, kind, Arc::new(ApplyControl::default()))?;
                Ok(source::read_lookups(&mut writer, kind, &own_schema, &queries, enums))
            })
            .await
        })
    }

    /// The second session a run writes on: a collection needs the driver's `insert` command (or, on an older driver, its insert mutation).
    fn mock_session_spec(&self, saved: &SavedConnection, connection: &str) -> Result<super::super::structure_edit::apply::SessionSpec, String> {
        if saved.kind != ConnectionKind::Mongodb {
            return self.secondary_session_spec(saved, connection);
        }
        let command = self.driver_capabilities(connection, saved.kind.driver_id()).is_some_and(|capabilities| capabilities.has(Capability::MongoCommand));
        let capability = if command { Capability::MongoCommand } else { Capability::MutationInsert };
        self.secondary_session_spec_needing(saved, connection, capability, tstatic!("data_import.this_driver_cannot_insert_rows"))
    }

    /// Said to the wizard once the update that asked for the run is over.
    fn mock_refused(&mut self, tab_id: u64, message: String, cx: &mut Context<Self>) {
        if let Some(view) = self.mock_datas.get(&tab_id).cloned() {
            cx.defer(move |cx| view.update(cx, |view, cx| view.refused(message, cx)));
        }
    }

    /// Opens the session and runs the load on a worker thread. The gates are looked at again here, the moment the run starts: the
    /// connection may have become read-only while the review was open.
    pub(super) fn start_mock(&mut self, request: MockRequest, cx: &mut Context<Self>) {
        let MockRequest { tab_id, origin, spec, plans, rows, settings, mongo } = request;
        let Some(view) = self.mock_datas.get(&tab_id).cloned() else { return };
        if let Err(message) = self.mock_data_gate(&origin.connection) {
            return self.mock_refused(tab_id, message, cx);
        }
        let Some(saved) = self.saved_connections.iter().find(|saved| saved.matches_id(&origin.connection)).cloned() else {
            return self.mock_refused(tab_id, t!("data_import.this_connection_no_longer_exists").into_owned(), cx);
        };
        let session = match self.mock_session_spec(&saved, &origin.connection) {
            Ok(session) => session,
            Err(message) => return self.mock_refused(tab_id, message, cx),
        };
        let progress = Arc::new(Progress::default());
        let control = Arc::new(ApplyControl::default());
        let started = view.clone();
        let (started_progress, started_control) = (progress.clone(), control.clone());
        cx.defer(move |cx| started.update(cx, |view, cx| view.run_started(started_progress, started_control, cx)));
        let (tick, ticks) = smol::channel::bounded::<()>(1);
        let table = source::target_of(&origin);
        let (worker_progress, worker_control) = (progress.clone(), control.clone());
        let kind = saved.kind;
        let work = cx.background_executor().spawn(async move {
            smol::unblock(move || {
                let started = std::time::Instant::now();
                let failed = |message: String| Report {
                    outcome: Outcome::Failed(message),
                    inserted: 0,
                    rolled_back: 0,
                    skipped: 0,
                    rows_read: 0,
                    errors: Vec::new(),
                    errors_total: 0,
                    uncertain: 0,
                    bytes: 0,
                    elapsed: started.elapsed(),
                };
                let maker = match RowMaker::new(spec) {
                    Ok(maker) => maker,
                    Err(error) => return failed(source::problem_text(&error)),
                };
                let mut source = MockSource::new(maker, rows);
                let cancelled = || worker_control.is_cancelled();
                let notify = || {
                    let _ = tick.try_send(());
                };
                let hints = Hints::default();
                let load = Load { columns: &plans, extras: &[], hints: &hints, settings, progress: &worker_progress, cancelled: &cancelled, notify: &notify };
                let not_opened = |message: String| failed(t!("data_import.could_not_open_a_session_for_the", message = message).into_owned());
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match mongo {
                    Some(shape) => match MongoWriter::open(session, table.database.clone(), table.object.clone(), shape, worker_control.clone()) {
                        Ok(mut writer) => run::run(&load, &mut source, &mut writer),
                        Err(message) => not_opened(message),
                    },
                    None => match DriverWriter::open(session, table, kind, worker_control.clone()) {
                        Ok(mut writer) => {
                            writer.learn_packet_limit();
                            run::run(&load, &mut source, &mut writer)
                        }
                        Err(message) => not_opened(message),
                    },
                }))
                .unwrap_or_else(|_| failed(t!("mock_data.stopped_unexpectedly").into_owned()))
            })
            .await
        });
        let ticking = view.downgrade();
        cx.spawn(async move |_, cx| {
            while ticks.recv().await.is_ok() {
                if ticking.update(cx, |view, cx| view.tick(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            let started = std::time::Instant::now();
            let report = work.await;
            let _ = this.update(cx, |this, cx| {
                let end = match &report.outcome {
                    Outcome::Failed(_) | Outcome::Stopped(_) => RunEnd::Failed,
                    Outcome::Cancelled => RunEnd::Cancelled,
                    Outcome::Completed => RunEnd::of(false),
                };
                this.note_run_ended(tab_id, started.elapsed(), end, cx);
                this.finish_mock(tab_id, origin, report, cx);
            });
        })
        .detach();
        cx.notify();
    }

    /// The run ended: tell the wizard, the Error Log, and bring the open tabs of the table in line.
    fn finish_mock(&mut self, tab_id: u64, origin: TableOrigin, report: Report, cx: &mut Context<Self>) {
        let table = origin.object.clone();
        match &report.outcome {
            Outcome::Failed(message) => self.report_error(Area::Mutation, Some(&origin.connection), format!("Test data for {table} failed: {message}")),
            Outcome::Stopped(reason) => self.report_warning(Area::Mutation, Some(&origin.connection), format!("Test data for {table} stopped: {reason}")),
            Outcome::Cancelled if report.inserted > 0 => self.report_warning(Area::Mutation, Some(&origin.connection), format!("Test data for {table} was cancelled: {} rows stay", report.inserted)),
            Outcome::Completed | Outcome::Cancelled => {}
        }
        if report.inserted > 0 && !self.saved_connections.iter().any(|saved| saved.matches_id(&origin.connection) && saved.kind == ConnectionKind::Mongodb) {
            self.refresh_table_tabs_after_apply(&origin, cx);
        }
        if let Some(view) = self.mock_datas.get(&tab_id).cloned() {
            view.update(cx, |view, cx| view.finished(report, cx));
        }
        cx.notify();
    }

    pub(super) fn close_mock_tab(&mut self, tab_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.confirm_close_tab(tab_id, window, cx);
    }
}
