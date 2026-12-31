//! The wizard of a test data tab: which generator each column has (step 1), how many rows, the seed and the transaction (step 2),
//! and the review and the run (step 3). The first rows always show in the tab's grid, made again at every change.

use std::sync::Arc;
use std::time::Instant;

use gpui::{Context, SharedString, Subscription, WeakEntity, Window};
use gpui_component::input::InputEvent;
use gpui_component::select::{SelectEvent, SelectState};
use gpui_component::IndexPath;

use super::super::data_import::mapping;
use super::super::data_import::run::{ColumnPlan, LoadSettings, Progress, ProgressSnapshot, Report, TransactionMode};
use super::super::data_import::view::grouped;
use super::super::data_import::convert::Converter;
use super::super::structure_edit::apply::{ApplyControl, TableOrigin};
use super::super::*;
use super::infer::{self, ColumnInfo};
use super::mongo::MongoShape;
use super::source::{self, KeyQuery, Lookups};
use super::tab::MockRequest;
use crate::catalog::{CatalogConstraintKind, TableProperties};
use crate::mock_data::generators::{default_params, ColumnSpec, Kind};
use crate::mock_data::rng::Rng;
use crate::mock_data::rows::{Reference, RowMaker, TableSpec};

/// `(name, type)` of each generated column.
type Columns = Vec<(String, String)>;
/// Generated rows: a cell is `None` for NULL.
type Cells = Vec<Vec<Option<String>>>;

pub(super) type SelectEntity = gpui::Entity<SelectState<Vec<SharedString>>>;

/// Rows the grid shows.
pub(super) const PREVIEW_ROWS: usize = 20;
/// Rows of the review's INSERT.
const REVIEW_ROWS: u64 = 100;
/// The most rows one run makes.
pub(super) const MAX_ROWS: u64 = 1_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Step {
    Columns,
    Settings,
    Run,
}

pub(super) enum Phase {
    Loading,
    Ready,
    Failed(String),
}

/// One column of the table and its generator.
pub(super) struct ColumnRow {
    pub(super) info: ColumnInfo,
    pub(super) kind: Kind,
    pub(super) kinds: Vec<Kind>,
    pub(super) select: SelectEntity,
    pub(super) params: gpui::Entity<InputState>,
    pub(super) nulls: gpui::Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

/// A foreign key and the keys of its parent.
pub(super) struct RefInfo {
    pub(super) columns: Vec<String>,
    pub(super) parent: String,
    pub(super) keys: Arc<Vec<Vec<String>>>,
    pub(super) nullable: bool,
}

pub(super) struct RunningLoad {
    pub(super) progress: Arc<Progress>,
    pub(super) control: Arc<ApplyControl>,
    pub(super) started: Instant,
    pub(super) last: ProgressSnapshot,
    pub(super) total: u64,
    pub(super) batch: u64,
    pub(super) batches: u64,
    pub(super) cancelling: bool,
}

const TRANSACTIONS: [&str; 2] = ["mock_data.commit_every_batch", "mock_data.one_transaction"];

pub(in crate::app) struct MockView {
    pub(super) root: WeakEntity<AppRoot>,
    pub(super) tab_id: u64,
    pub(super) origin: TableOrigin,
    pub(super) kind: ConnectionKind,
    /// A Production connection: the table's name must be typed too.
    pub(super) production: bool,
    pub(super) step: Step,
    pub(super) phase: Phase,
    pub(super) columns: Vec<ColumnRow>,
    pub(super) references: Vec<RefInfo>,
    /// Unique keys by column name (a primary key, a unique index).
    pub(super) uniques: Vec<Vec<String>>,
    pub(super) engine: Option<String>,
    /// A MongoDB collection: the kinds of its fields.
    pub(super) mongo: Option<MongoShape>,
    pub(super) count: gpui::Entity<InputState>,
    pub(super) batch_size: gpui::Entity<InputState>,
    pub(super) seed: gpui::Entity<InputState>,
    pub(super) transaction_select: SelectEntity,
    pub(super) typed_name: gpui::Entity<InputState>,
    pub(super) run: Option<RunningLoad>,
    pub(super) report: Option<Report>,
    pub(super) message: Option<String>,
    pub(super) notes: Vec<String>,
    pub(super) columns_scroll: gpui::ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

fn input(placeholder: &str, value: &str, window: &mut Window, cx: &mut Context<MockView>) -> gpui::Entity<InputState> {
    let (placeholder, value) = (placeholder.to_owned(), value.to_owned());
    cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(value))
}

/// The label of a generator.
pub(super) fn kind_label(kind: Kind) -> std::borrow::Cow<'static, str> {
    match kind {
        Kind::Skip => t!("mock_data.kind_skip"),
        Kind::ServerDefault => t!("mock_data.kind_server_default"),
        Kind::Null => t!("mock_data.kind_null"),
        Kind::Reference => t!("mock_data.kind_reference"),
        Kind::FirstName => t!("mock_data.kind_first_name"),
        Kind::LastName => t!("mock_data.kind_last_name"),
        Kind::FullName => t!("mock_data.kind_full_name"),
        Kind::Email => t!("mock_data.kind_email"),
        Kind::Phone => t!("mock_data.kind_phone"),
        Kind::City => t!("mock_data.kind_city"),
        Kind::Country => t!("mock_data.kind_country"),
        Kind::Url => t!("mock_data.kind_url"),
        Kind::Lorem => t!("mock_data.kind_lorem"),
        Kind::Integer => t!("mock_data.kind_integer"),
        Kind::Decimal => t!("mock_data.kind_decimal"),
        Kind::Float => t!("mock_data.kind_float"),
        Kind::Boolean => t!("mock_data.kind_boolean"),
        Kind::Date => t!("mock_data.kind_date"),
        Kind::DateTime => t!("mock_data.kind_datetime"),
        Kind::Time => t!("mock_data.kind_time"),
        Kind::Uuid => t!("mock_data.kind_uuid"),
        Kind::Sequence => t!("mock_data.kind_sequence"),
        Kind::Enum => t!("mock_data.kind_enum"),
        Kind::PickList => t!("mock_data.kind_pick_list"),
        Kind::Pattern => t!("mock_data.kind_pattern"),
        Kind::Json => t!("mock_data.kind_json"),
        Kind::Binary => t!("mock_data.kind_binary"),
        Kind::Constant => t!("mock_data.kind_constant"),
    }
}

/// What the parameter box of a generator takes.
pub(super) fn params_hint(kind: Kind) -> std::borrow::Cow<'static, str> {
    match kind {
        Kind::Integer | Kind::Decimal | Kind::Float => t!("mock_data.hint_range"),
        Kind::Boolean => t!("mock_data.hint_percent"),
        Kind::Date | Kind::DateTime => t!("mock_data.hint_dates"),
        Kind::Sequence => t!("mock_data.hint_sequence"),
        Kind::Lorem => t!("mock_data.hint_words"),
        Kind::Enum | Kind::PickList => t!("mock_data.hint_list"),
        Kind::Pattern => t!("mock_data.hint_pattern"),
        Kind::Binary => t!("mock_data.hint_bytes"),
        Kind::Constant => t!("mock_data.hint_text"),
        _ => "".into(),
    }
}

/// Whether the generator reads its parameter box.
pub(super) fn takes_params(kind: Kind) -> bool {
    !params_hint(kind).is_empty()
}

impl MockView {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(root: WeakEntity<AppRoot>, tab_id: u64, origin: TableOrigin, kind: ConnectionKind, production: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let labels = TRANSACTIONS.iter().map(|key| SharedString::from(t!(*key).into_owned())).collect::<Vec<_>>();
        let transaction_select = cx.new(|cx| SelectState::new(labels, Some(IndexPath::default().row(1)), window, cx));
        let seed = Rng::new(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |elapsed| elapsed.as_nanos() as u64)).next_u64() >> 16;
        let mut view = Self {
            root,
            tab_id,
            origin,
            kind,
            production,
            step: Step::Columns,
            phase: Phase::Loading,
            columns: Vec::new(),
            references: Vec::new(),
            uniques: Vec::new(),
            engine: None,
            mongo: None,
            count: input("1000", "1000", window, cx),
            batch_size: input("1000", &LoadSettings::DEFAULT_BATCH.to_string(), window, cx),
            seed: input("seed", &seed.to_string(), window, cx),
            transaction_select,
            typed_name: input(&t!("mock_data.type_the_table_name"), "", window, cx),
            run: None,
            report: None,
            message: None,
            notes: Vec::new(),
            columns_scroll: gpui::ScrollHandle::new(),
            _subscriptions: Vec::new(),
        };
        view.wire(window, cx);
        view
    }

    /// Every setting widget makes the preview again (the typed name only clears the message).
    fn wire(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut subscriptions: Vec<Subscription> = [&self.count, &self.batch_size, &self.seed, &self.typed_name]
            .into_iter()
            .map(|state| {
                cx.subscribe_in(state, window, |this: &mut Self, _, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => this.changed(window, cx),
                    InputEvent::PressEnter { .. } => this.next(window, cx),
                    _ => {}
                })
            })
            .collect();
        subscriptions.push(cx.subscribe_in(&self.transaction_select, window, |this: &mut Self, _, _: &SelectEvent<Vec<SharedString>>, window, cx| this.changed(window, cx)));
        self._subscriptions = subscriptions;
    }

    pub(in crate::app) fn running(&self) -> bool {
        self.run.is_some()
    }

    // ---- the table ------------------------------------------------------------------------------------------

    /// Asks the app for the table's description.
    pub(super) fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let origin = self.origin.clone();
        if self.kind == ConnectionKind::Mongodb {
            let Ok(task) = self.root.update(cx, |root, cx| root.sample_mock_collection(&origin, cx)) else { return };
            return cx.spawn_in(window, async move |this, cx| {
                let sampled = task.await;
                let _ = this.update_in(cx, |this, window, cx| match sampled {
                    Ok((infos, shape)) => {
                        let slow = !shape.command;
                        this.mongo = Some(shape);
                        this.ready(infos, Lookups::default(), window, cx);
                        if slow {
                            this.notes.push(t!("mock_data.mongo_slow_driver").into_owned());
                        }
                    }
                    Err(message) => {
                        this.phase = Phase::Failed(message);
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        let Ok(task) = self.root.update(cx, |root, cx| root.describe_mock_target(&origin, cx)) else { return };
        cx.spawn_in(window, async move |this, cx| {
            let described = task.await;
            let _ = this.update_in(cx, |this, window, cx| this.described(described, window, cx));
        })
        .detach();
    }

    fn described(&mut self, described: Result<TableProperties, String>, window: &mut Window, cx: &mut Context<Self>) {
        let properties = match described {
            Ok(properties) => properties,
            Err(message) => {
                self.phase = Phase::Failed(message);
                return cx.notify();
            }
        };
        self.engine = properties.ddl.as_deref().and_then(mapping::engine_of_ddl);
        let mut infos: Vec<ColumnInfo> = properties.columns.iter().map(infer::column_info).collect();
        // Unique keys: the table's own list, or (a driver that sends none) the primary key flags.
        let mut keys: Vec<Vec<String>> = properties.keys.iter().flatten().filter(|key| matches!(key.kind, CatalogConstraintKind::PrimaryKey | CatalogConstraintKind::Unique)).map(|key| key.columns.clone()).collect();
        keys.extend(properties.indexes.iter().flatten().filter(|index| index.unique || index.primary).map(|index| index.columns.clone()));
        if properties.keys.is_none() {
            let primary: Vec<String> = properties.columns.iter().filter(|column| column.primary_key).map(|column| column.name.clone()).collect();
            keys.push(primary);
        }
        keys.retain(|key| !key.is_empty());
        keys.sort();
        keys.dedup();
        for key in &keys {
            if let [name] = &key[..] {
                if let Some(info) = infos.iter_mut().find(|info| &info.name == name) {
                    info.unique = true;
                }
            }
        }
        self.uniques = keys;
        // Not on BigQuery, which does not enforce a foreign key: reading the parent's keys would be a billed query nobody asked
        // for, so its columns are filled like any other.
        let foreign_keys = match self.kind {
            ConnectionKind::Bigquery => Vec::new(),
            _ => properties.foreign_keys.clone().unwrap_or_default(),
        };
        for (index, key) in foreign_keys.iter().enumerate() {
            for name in &key.columns {
                if let Some(info) = infos.iter_mut().find(|info| &info.name == name).filter(|info| info.reference.is_none()) {
                    info.reference = Some(index);
                }
            }
        }
        self.references = foreign_keys
            .iter()
            .map(|key| RefInfo {
                columns: key.columns.clone(),
                parent: key.referenced_table.clone(),
                keys: Arc::new(Vec::new()),
                nullable: key.columns.iter().all(|name| infos.iter().any(|info| &info.name == name && info.nullable)),
            })
            .collect();
        let queries: Vec<KeyQuery> = foreign_keys.iter().map(|key| KeyQuery { parent: key.referenced_table.clone(), columns: key.referenced_columns.clone() }).collect();
        let enums = self.kind == ConnectionKind::Postgres && infos.iter().any(|info| info.enum_values.is_none());
        if queries.is_empty() && !enums {
            return self.ready(infos, Lookups::default(), window, cx);
        }
        let (origin, kind) = (self.origin.clone(), self.kind);
        let Ok(task) = self.root.update(cx, |root, cx| root.read_mock_lookups(&origin, kind, queries, enums, cx)) else { return };
        cx.spawn_in(window, async move |this, cx| {
            let lookups = task.await;
            let _ = this.update_in(cx, |this, window, cx| match lookups {
                Ok(lookups) => this.ready(infos, lookups, window, cx),
                Err(message) => {
                    this.phase = Phase::Failed(message);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The columns are known: the generators of each, the keys of the parents, then the first preview.
    fn ready(&mut self, mut infos: Vec<ColumnInfo>, lookups: Lookups, window: &mut Window, cx: &mut Context<Self>) {
        for info in &mut infos {
            if info.enum_values.is_none() {
                info.enum_values = lookups.enums.get(source::bare_type_name(&info.data_type)).cloned();
            }
        }
        self.notes.clear();
        for (index, reference) in self.references.iter_mut().enumerate() {
            match lookups.keys.get(index).cloned().flatten() {
                Some(keys) => {
                    if keys.is_empty() && !reference.nullable {
                        self.notes.push(t!("mock_data.problem_no_parent", column = reference.columns.join(", "), parent = reference.parent).into_owned());
                    }
                    reference.keys = keys;
                }
                None => self.notes.push(t!("mock_data.parent_keys_unread", parent = reference.parent).into_owned()),
            }
        }
        self.columns = infos.into_iter().map(|info| self.column_row(info, window, cx)).collect();
        self.phase = Phase::Ready;
        self.regenerate(cx);
        cx.notify();
    }

    fn column_row(&self, info: ColumnInfo, window: &mut Window, cx: &mut Context<Self>) -> ColumnRow {
        let (kind, params) = infer::infer(&info);
        let kinds = infer::offered(&info);
        let labels: Vec<SharedString> = kinds.iter().map(|kind| SharedString::from(kind_label(*kind).into_owned())).collect();
        let selected = kinds.iter().position(|offered| *offered == kind).unwrap_or(0);
        let select = cx.new(|cx| SelectState::new(labels, Some(IndexPath::default().row(selected)), window, cx));
        let params_input = input(&params_hint(kind), &params, window, cx);
        let nulls = input("0", "0", window, cx);
        let tab_id = self.tab_id;
        let name = info.name.clone();
        let mut subscriptions = vec![cx.subscribe_in(&select, window, {
            let name = name.clone();
            move |this: &mut Self, select, event: &SelectEvent<Vec<SharedString>>, window, cx| {
                if !matches!(event, SelectEvent::Confirm(Some(_))) {
                    return;
                }
                let row = select.read(cx).selected_index(cx).map_or(0, |index| index.row);
                this.generator_chosen(&name, row, window, cx);
            }
        })];
        for state in [&params_input, &nulls] {
            subscriptions.push(cx.subscribe_in(state, window, |this: &mut Self, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.changed(window, cx);
                }
            }));
        }
        let _ = tab_id;
        ColumnRow { info, kind, kinds, select, params: params_input, nulls, _subscriptions: subscriptions }
    }

    /// The Select of column `name` chose its `row`-th generator: its parameters start over.
    fn generator_chosen(&mut self, name: &str, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(column) = self.columns.iter_mut().find(|column| column.info.name == name) else { return };
        let Some(&kind) = column.kinds.get(row) else { return };
        if kind == column.kind {
            return;
        }
        column.kind = kind;
        let params = match kind {
            Kind::Enum => column.info.enum_values.clone().unwrap_or_default().join(", "),
            kind => default_params(kind, &column.info.limits),
        };
        let hint = params_hint(kind).into_owned();
        column.params.update(cx, |state, cx| {
            state.set_placeholder(hint, window, cx);
            state.set_value(params, window, cx);
        });
        self.changed(window, cx);
    }

    /// Any setting changed: the message goes, the preview is made again.
    pub(super) fn changed(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.message = None;
        if matches!(self.phase, Phase::Ready) && self.run.is_none() {
            self.regenerate(cx);
        }
        cx.notify();
    }

    // ---- the rows ---------------------------------------------------------------------------------------------

    /// The generators as the table spec of a run with `seed`, the plans that load its cells and the `(name, type)` of each generated column.
    fn table_spec(&self, seed: u64, cx: &gpui::App) -> Result<(TableSpec, Vec<ColumnPlan>, Columns), String> {
        let mut specs = Vec::new();
        let mut generated: Vec<&ColumnRow> = Vec::new();
        for column in &self.columns {
            if column.kind.omitted() {
                continue;
            }
            let nulls = column.nulls.read(cx).value().trim().trim_end_matches('%').to_owned();
            let null_percent = if nulls.is_empty() { 0.0 } else { nulls.parse::<f64>().ok().filter(|percent| (0.0..=100.0).contains(percent)).ok_or_else(|| t!("mock_data.problem_null_percent", column = column.info.name).into_owned())? };
            specs.push(ColumnSpec {
                name: column.info.name.clone(),
                kind: column.kind,
                params: column.params.read(cx).value().to_string(),
                null_percent: if column.info.nullable || column.kind == Kind::Null { null_percent } else { 0.0 },
                limits: column.info.limits.clone(),
                unique: column.info.unique,
            });
            generated.push(column);
        }
        if specs.is_empty() {
            return Err(t!("mock_data.no_columns").into_owned());
        }
        let position = |name: &str| specs.iter().position(|spec| spec.name == name);
        let mut references = Vec::new();
        for reference in &self.references {
            let kinds: Vec<Option<Kind>> = reference.columns.iter().map(|name| position(name).map(|at| specs[at].kind)).collect();
            // A foreign key with no columns has nothing to fill.
            if !kinds.is_empty() && kinds.iter().all(|kind| *kind == Some(Kind::Reference)) {
                references.push(Reference { columns: reference.columns.iter().filter_map(|name| position(name)).collect(), keys: reference.keys.clone(), parent: reference.parent.clone(), nullable: reference.nullable });
            }
        }
        if let Some(spec) = specs.iter().find(|spec| spec.kind == Kind::Reference && !references.iter().any(|reference| reference.columns.contains(&position(&spec.name).unwrap_or(usize::MAX)))) {
            return Err(t!("mock_data.problem_partial_reference", column = spec.name).into_owned());
        }
        let uniques = self.uniques.iter().filter_map(|key| key.iter().map(|name| position(name)).collect::<Option<Vec<usize>>>()).collect();
        let plans = generated.iter().enumerate().map(|(source, column)| ColumnPlan { source, target: column.info.name.clone(), converter: Converter::new(if self.mongo.is_some() { "text" } else { &column.info.data_type }) }).collect();
        let columns = generated.iter().map(|column| (column.info.name.clone(), self.type_label(&column.info))).collect();
        Ok((TableSpec { columns: specs, references, uniques, seed }, plans, columns))
    }

    /// The type of a column as the table shows it: a field's BSON type, a column's SQL one.
    pub(super) fn type_label(&self, info: &ColumnInfo) -> String {
        self.mongo.as_ref().and_then(|shape| shape.type_of(&info.name)).map_or_else(|| info.data_type.clone(), str::to_owned)
    }

    fn seed_value(&self, cx: &gpui::App) -> Result<u64, String> {
        self.seed.read(cx).value().trim().parse::<u64>().map_err(|_| t!("mock_data.the_seed_must_be_a_number").into_owned())
    }

    /// The first `rows` rows of a run with the current settings.
    fn sample_rows(&self, rows: u64, cx: &gpui::App) -> Result<(Cells, Columns), String> {
        let (spec, _, columns) = self.table_spec(self.seed_value(cx)?, cx)?;
        let mut maker = RowMaker::new(spec).map_err(|error| source::problem_text(&error))?;
        let rows = (0..rows).map(|_| maker.next_row().map_err(|error| source::problem_text(&error))).collect::<Result<Vec<_>, _>>()?;
        Ok((rows, columns))
    }

    /// Makes the preview again.
    fn regenerate(&mut self, cx: &mut Context<Self>) {
        let tab_id = self.tab_id;
        let (names, labels, rows) = match self.sample_rows(PREVIEW_ROWS as u64, cx) {
            Ok((rows, columns)) => (columns.iter().map(|(name, _)| name.clone()).collect::<Vec<_>>(), columns.into_iter().map(|(_, data_type)| data_type).collect::<Vec<_>>(), rows),
            Err(message) => {
                self.message = Some(message);
                (Vec::new(), Vec::new(), Vec::new())
            }
        };
        let _ = self.root.update(cx, |root, cx| root.show_text_preview(tab_id, &names, &labels, rows.len(), |row, column| rows[row][column].clone(), cx));
    }

    pub(super) fn roll_seed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let seed = Rng::new(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |elapsed| elapsed.as_nanos() as u64)).next_u64() >> 16;
        self.seed.update(cx, |state, cx| state.set_value(seed.to_string(), window, cx));
    }

    // ---- the steps -------------------------------------------------------------------------------------------

    pub(super) fn ready_to_go_on(&self) -> bool {
        matches!(self.phase, Phase::Ready) && self.run.is_none()
    }

    pub(in crate::app) fn next(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.ready_to_go_on() {
            return;
        }
        match self.step {
            Step::Columns => self.step = Step::Settings,
            Step::Settings => match self.settings(cx) {
                Ok(_) => self.step = Step::Run,
                Err(message) => self.message = Some(message),
            },
            Step::Run => {}
        }
        let _ = window;
        cx.notify();
    }

    pub(in crate::app) fn back(&mut self, cx: &mut Context<Self>) {
        if self.run.is_some() {
            return;
        }
        self.step = match self.step {
            Step::Run => Step::Settings,
            _ => Step::Columns,
        };
        self.message = None;
        self.report = None;
        cx.notify();
    }

    /// Whether "One transaction" can be had: not ClickHouse, and in MySQL and MariaDB not a table of an engine without them.
    pub(super) fn transactions(&self) -> bool {
        match self.kind {
            ConnectionKind::Clickhouse | ConnectionKind::Mongodb => false,
            ConnectionKind::Mysql | ConnectionKind::Mariadb => self.engine.as_deref().is_some_and(mapping::is_transactional_engine),
            _ => true,
        }
    }

    pub(super) fn transactions_note(&self) -> String {
        if self.kind == ConnectionKind::Mongodb {
            t!("mock_data.mongo_note").into_owned()
        } else if self.transactions() {
            t!("mock_data.transaction_note").into_owned()
        } else {
            t!("mock_data.no_transaction_note").into_owned()
        }
    }

    /// The row count, the load settings and the seed, as typed.
    pub(super) fn settings(&self, cx: &gpui::App) -> Result<(u64, LoadSettings, u64), String> {
        let rows: u64 = self.count.read(cx).value().trim().replace(',', "").parse().map_err(|_| t!("mock_data.the_row_count_must_be_a_number").into_owned())?;
        if !(1..=MAX_ROWS).contains(&rows) {
            return Err(t!("mock_data.the_row_count_must_be_between", max = grouped(MAX_ROWS)).into_owned());
        }
        let batch: usize = self.batch_size.read(cx).value().trim().parse().map_err(|_| t!("data_import.the_batch_size_must_be_a_number").into_owned())?;
        if !(1..=LoadSettings::MAX_BATCH).contains(&batch) {
            return Err(t!("data_import.the_batch_size_must_be_between_1_and", p1 = LoadSettings::MAX_BATCH).into_owned());
        }
        let whole = self.transaction_select.read(cx).selected_index(cx).is_some_and(|index| index.row == 1) && self.transactions();
        let transaction = if whole { TransactionMode::Whole } else { TransactionMode::PerBatch };
        let settings = LoadSettings { batch_size: batch, transaction, on_error: super::super::data_import::run::OnError::Stop };
        Ok((rows, settings, self.seed_value(cx)?))
    }

    // ---- the run ----------------------------------------------------------------------------------------------

    /// Whether the table's name was typed, where a Production connection asks for it.
    pub(super) fn name_typed(&self, cx: &gpui::App) -> bool {
        !self.production || crate::mongo_admin::typed_name_matches(&self.origin.object, self.typed_name.read(cx).value().as_ref())
    }

    /// "Review SQL": the INSERT of the first batch; its Generate button starts the run.
    pub(super) fn review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.run.is_some() {
            return;
        }
        // The connection may have been switched to Production since the tab opened.
        let production = self.root.update(cx, |root, _| root.effective_for(&self.origin.connection).connection_type.as_ref().is_some_and(|ty| ty.is_production()));
        if let Ok(production) = production {
            self.production = production;
        }
        let (rows, settings, seed) = match self.settings(cx) {
            Ok(settings) => settings,
            Err(message) => {
                self.message = Some(message);
                return cx.notify();
            }
        };
        if !self.name_typed(cx) {
            self.message = Some(t!("mock_data.type_the_table_name_to_go_on", table = self.origin.object).into_owned());
            return cx.notify();
        }
        let first = rows.min(settings.batch_size as u64).min(REVIEW_ROWS);
        let (spec, plans, columns) = match self.table_spec(seed, cx) {
            Ok(built) => built,
            Err(message) => {
                self.message = Some(message);
                return cx.notify();
            }
        };
        let sql = match self.sample_rows(first, cx).and_then(|(rows, _)| match &self.mongo {
            // The documents the first batch would insert.
            Some(shape) => {
                let rows: Vec<serde_json::Map<String, serde_json::Value>> = rows.into_iter().map(|row| columns.iter().zip(row).map(|((name, _), cell)| (name.clone(), cell.map_or(serde_json::Value::Null, serde_json::Value::String))).collect()).collect();
                shape.review(&self.origin.object, &rows)
            }
            None => source::insert_sql(self.kind, &self.origin.schema, &self.origin.object, &columns, &rows),
        }) {
            Ok(sql) => sql,
            Err(message) => {
                self.message = Some(message);
                return cx.notify();
            }
        };
        let batches = rows.div_ceil(settings.batch_size as u64);
        let note = if rows > first { t!("mock_data.review_more", shown = grouped(first), rows = grouped(rows), batches = grouped(batches)).into_owned() } else { t!("mock_data.review_all", rows = grouped(rows)).into_owned() };
        let request = std::rc::Rc::new(std::cell::RefCell::new(Some(MockRequest { tab_id: self.tab_id, origin: self.origin.clone(), spec, plans, rows, settings, mongo: self.mongo.clone() })));
        let (root, subject) = (self.root.clone(), format!("{}.{}", self.origin.database, self.origin.object));
        let mono = !sql.is_empty();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let (root, request, sql, note) = (root.clone(), request.clone(), sql.clone(), note.clone());
            dialog
                .title(t!("mock_data.review_title", table = subject))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .child(div().id("mock-review-sql").debug_selector(|| "mock-review-sql".into()).max_h(px(320.0)).overflow_y_scroll().p(px(8.0)).border_1().border_color(theme::border()).rounded(px(4.0)).when(mono, |this| this.font_family("Menlo")).text_size(px(11.5)).child(sql))
                        .child(div().debug_selector(|| "mock-review-note".into()).text_size(px(11.5)).text_color(theme::text_muted()).child(note)),
                )
                .button_props(gpui_component::dialog::DialogButtonProps::default().ok_text(t!("mock_data.generate")))
                .confirm()
                .on_ok(move |_, _, cx| {
                    if let Some(request) = request.borrow_mut().take() {
                        let _ = root.update(cx, |this, cx| this.start_mock(request, cx));
                    }
                    true
                })
        });
    }

    pub(super) fn refused(&mut self, message: String, cx: &mut Context<Self>) {
        self.message = Some(message);
        cx.notify();
    }

    pub(super) fn run_started(&mut self, progress: Arc<Progress>, control: Arc<ApplyControl>, cx: &mut Context<Self>) {
        let (total, batch) = self.settings(cx).map(|(rows, settings, _)| (rows, settings.batch_size as u64)).unwrap_or((0, 1));
        self.run = Some(RunningLoad { progress, control, started: Instant::now(), last: ProgressSnapshot::default(), total, batch: batch.max(1), batches: total.div_ceil(batch.max(1)), cancelling: false });
        self.report = None;
        self.message = None;
        cx.notify();
    }

    /// The worker reported: read the counters.
    pub(super) fn tick(&mut self, cx: &mut Context<Self>) {
        if let Some(run) = &mut self.run {
            run.last = run.progress.snapshot();
            cx.notify();
        }
    }

    pub(super) fn finished(&mut self, report: Report, cx: &mut Context<Self>) {
        self.run = None;
        self.report = Some(report);
        cx.notify();
    }

    /// Cancel: the running statement is stopped through the driver, off the UI thread.
    pub(super) fn cancel(&mut self, cx: &mut Context<Self>) {
        let Some(run) = &mut self.run else { return };
        if std::mem::replace(&mut run.cancelling, true) {
            return;
        }
        let control = run.control.clone();
        cx.background_executor().spawn(async move { smol::unblock(move || control.cancel()).await }).detach();
        cx.notify();
    }

    /// "Generate more": back to the settings, with a new seed.
    pub(super) fn again(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.report = None;
        self.step = Step::Settings;
        self.roll_seed(window, cx);
        cx.notify();
    }

    pub(super) fn close_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Closing asks the wizard whether it is running: after this update ends.
        let (root, tab_id) = (self.root.clone(), self.tab_id);
        window.defer(cx, move |window, cx| {
            let _ = root.update(cx, |root, cx| root.close_mock_tab(tab_id, window, cx));
        });
    }
}

impl Drop for MockView {
    fn drop(&mut self) {
        // A tab closed under a running load stops it (rows already committed stay; a one-transaction load rolls back).
        if let Some(run) = self.run.take() {
            std::thread::spawn(move || run.control.cancel());
        }
    }
}

/// What a test can see of a wizard.
#[cfg(test)]
pub(in crate::app) struct Snapshot {
    pub(in crate::app) step: &'static str,
    pub(in crate::app) ready: bool,
    pub(in crate::app) failed: Option<String>,
    /// `(name, generator)` of every column.
    pub(in crate::app) columns: Vec<(String, Kind)>,
    pub(in crate::app) progress: Option<ProgressSnapshot>,
    pub(in crate::app) report: Option<Report>,
    pub(in crate::app) message: Option<String>,
    pub(in crate::app) notes: Vec<String>,
    /// The target cannot do one transaction: every batch commits by itself.
    pub(in crate::app) per_batch_only: bool,
}

#[cfg(test)]
impl MockView {
    pub(in crate::app) fn snapshot(&self) -> Snapshot {
        Snapshot {
            step: match self.step {
                Step::Columns => "columns",
                Step::Settings => "settings",
                Step::Run => "run",
            },
            ready: matches!(self.phase, Phase::Ready),
            failed: match &self.phase {
                Phase::Failed(message) => Some(message.clone()),
                _ => None,
            },
            columns: self.columns.iter().map(|column| (column.info.name.clone(), column.kind)).collect(),
            progress: self.run.as_ref().map(|run| run.progress.snapshot()),
            report: self.report.clone(),
            message: self.message.clone(),
            notes: self.notes.clone(),
            per_batch_only: !self.transactions(),
        }
    }
}
