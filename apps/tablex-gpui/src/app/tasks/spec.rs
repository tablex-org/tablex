//! What a task is made of: its kind, its schedule and the versioned settings of the thing it runs.
//!
//! `settings_json` is one JSON object (`v`: 1) per task. Each kind has a typed body (below) that is read from it
//! and written back over it, so a key this build does not know (a newer build wrote it) stays when the task is
//! saved again. The bodies hold what the wizards of the kinds hold at their last step; none holds a password.

use std::borrow::Cow;
use std::path::PathBuf;

use engine_storage::tasks::TaskRecord;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::schedule::Schedule;
use crate::app::data_import::run::{LoadSettings, OnError, TransactionMode};
use crate::app::data_import::TargetTable;
use crate::app::data_transfer::job::{JobPlan, JobSink, MappedColumn};
use crate::app::data_transfer::reader::{KeyColumn, Keyset, Query};
use crate::app::data_transfer::sink::FileFormat;
use crate::app::data_transfer::{Namespace, TransferRequest};
use crate::app::results::copy::SqlTarget;
use crate::connections::ConnectionKind;

/// The version of the settings object this build writes.
pub(in crate::app) const SETTINGS_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum TaskKind {
    DataTransfer,
    Backup,
    Restore,
    CompareData,
    CompareSchema,
    RunScript,
    /// The scheduled health checks of a saved replication group (read-only).
    ReplicationHealth,
}

impl TaskKind {
    pub(in crate::app) const ALL: [Self; 7] = [
        Self::DataTransfer,
        Self::Backup,
        Self::Restore,
        Self::CompareData,
        Self::CompareSchema,
        Self::RunScript,
        Self::ReplicationHealth,
    ];

    pub(in crate::app) fn id(self) -> &'static str {
        match self {
            Self::DataTransfer => "data_transfer",
            Self::Backup => "backup",
            Self::Restore => "restore",
            Self::CompareData => "compare_data",
            Self::CompareSchema => "compare_schema",
            Self::RunScript => "run_script",
            Self::ReplicationHealth => "replication_health",
        }
    }

    pub(in crate::app) fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.id() == id)
    }

    pub(in crate::app) fn label(self) -> Cow<'static, str> {
        match self {
            Self::DataTransfer => t!("tasks.kind_data_transfer"),
            Self::Backup => t!("tasks.kind_backup"),
            Self::Restore => t!("tasks.kind_restore"),
            Self::CompareData => t!("tasks.kind_compare_data"),
            Self::CompareSchema => t!("tasks.kind_compare_schema"),
            Self::RunScript => t!("tasks.kind_run_script"),
            Self::ReplicationHealth => t!("tasks.kind_replication_health"),
        }
    }
}

/// The body of a `replication_health` task: the saved group it checks.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::app) struct ReplicationHealthBody {
    pub(in crate::app) group_id: String,
}

/// A stored task, read.
#[derive(Debug, Clone)]
pub(in crate::app) struct Task {
    pub(in crate::app) record: TaskRecord,
    pub(in crate::app) kind: TaskKind,
    pub(in crate::app) schedule: Schedule,
    pub(in crate::app) settings: Map<String, Value>,
}

impl Task {
    /// `None` for a task of a kind this build does not know: it stays in the database as it is.
    pub(in crate::app) fn from_record(record: TaskRecord) -> Option<Self> {
        let kind = TaskKind::from_id(&record.kind)?;
        let settings = serde_json::from_str::<Map<String, Value>>(&record.settings_json).unwrap_or_default();
        let schedule = Schedule::from_json(&record.schedule_json);
        Some(Self { record, kind, schedule, settings })
    }

    pub(in crate::app) fn id(&self) -> &str {
        &self.record.id
    }

    /// The body of the settings, as this build reads it.
    pub(in crate::app) fn body<T: for<'de> Deserialize<'de>>(&self) -> Result<T, String> {
        serde_json::from_value(Value::Object(self.settings.clone())).map_err(|error| error.to_string())
    }

    /// The task may change a Production connection with no one there to confirm it.
    pub(in crate::app) fn allow_production(&self) -> bool {
        self.settings.get("allow_production").and_then(Value::as_bool).unwrap_or(false)
    }
}

/// `body` written over the settings it was read from (`previous`): its keys replace the old ones, the keys it does
/// not have stay.
pub(in crate::app) fn settings_json<T: Serialize>(previous: Option<&str>, body: &T, allow_production: bool) -> String {
    let mut object = previous.and_then(|text| serde_json::from_str::<Map<String, Value>>(text).ok()).unwrap_or_default();
    if let Ok(Value::Object(new)) = serde_json::to_value(body) {
        object.extend(new);
    }
    object.insert("v".into(), Value::from(SETTINGS_VERSION));
    object.insert("allow_production".into(), Value::Bool(allow_production));
    Value::Object(object).to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::app) struct NsJson {
    pub(in crate::app) connection: String,
    pub(in crate::app) database: String,
    pub(in crate::app) schema: String,
}

impl From<&Namespace> for NsJson {
    fn from(namespace: &Namespace) -> Self {
        Self { connection: namespace.connection.clone(), database: namespace.database.clone(), schema: namespace.schema.clone() }
    }
}

impl From<&NsJson> for Namespace {
    fn from(namespace: &NsJson) -> Self {
        Self { connection: namespace.connection.clone(), database: namespace.database.clone(), schema: namespace.schema.clone() }
    }
}

/// The kind of a connection as it is stored in a task (its driver id).
pub(in crate::app) fn kind_id(kind: ConnectionKind) -> &'static str {
    kind.driver_id()
}

pub(in crate::app) fn kind_from_id(id: &str) -> Option<ConnectionKind> {
    use ConnectionKind::*;
    [Postgres, Sqlite, Mongodb, Mysql, Mariadb, Redis, Clickhouse, Duckdb, Mssql].into_iter().find(|kind| kind.driver_id() == id)
}

// ---- Data Transfer -----------------------------------------------------------------------------------------------

/// A transfer: what the wizard was set to (to open it again) and the plan it made (what runs).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::app) struct TransferBody {
    pub(in crate::app) source: NsJson,
    pub(in crate::app) source_kind: String,
    pub(in crate::app) tables: Vec<String>,
    pub(in crate::app) query: Option<String>,
    /// `None`: files.
    pub(in crate::app) target: Option<NsJson>,
    pub(in crate::app) folder: String,
    pub(in crate::app) file_name: String,
    pub(in crate::app) format: String,
    pub(in crate::app) overwrite: bool,
    pub(in crate::app) sql_dialect: Option<String>,
    pub(in crate::app) batch_size: usize,
    pub(in crate::app) whole_transaction: bool,
    pub(in crate::app) skip_errors: bool,
    pub(in crate::app) summary: String,
    /// Files of an export get the time of the run in their names, so a run never meets the file of the one before.
    pub(in crate::app) stamp: bool,
    pub(in crate::app) jobs: Vec<JobJson>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::app) struct JobJson {
    pub(in crate::app) label: String,
    pub(in crate::app) database: Option<String>,
    pub(in crate::app) sql: String,
    pub(in crate::app) keyset: Option<KeysetJson>,
    pub(in crate::app) types: Vec<(String, String)>,
    pub(in crate::app) sink: SinkJson,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::app) struct KeysetJson {
    pub(in crate::app) select: String,
    /// `(name, quoted, type)`.
    pub(in crate::app) columns: Vec<(String, String, String)>,
    /// The kind of connection the key values are written for.
    pub(in crate::app) kind: String,
    pub(in crate::app) expand_rows: bool,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::app) struct SinkJson {
    /// `table` or `file`.
    pub(in crate::app) kind: String,
    pub(in crate::app) database: String,
    pub(in crate::app) schema: String,
    pub(in crate::app) object: String,
    /// `(source, target, type)` of each loaded column.
    pub(in crate::app) columns: Vec<(String, String, String)>,
    pub(in crate::app) path: String,
    pub(in crate::app) sql_schema: Option<String>,
    pub(in crate::app) sql_table: String,
}

pub(in crate::app) fn format_id(format: FileFormat) -> &'static str {
    match format {
        FileFormat::Csv => "csv",
        FileFormat::Json => "json",
        FileFormat::SqlInsert => "sql",
        FileFormat::Xlsx => "xlsx",
        FileFormat::Xml => "xml",
        FileFormat::Parquet(engine_export::ParquetCompression::Snappy) => "parquet",
        FileFormat::Parquet(engine_export::ParquetCompression::None) => "parquet-none",
    }
}

pub(in crate::app) fn format_from_id(id: &str) -> FileFormat {
    match id {
        "json" => FileFormat::Json,
        "sql" => FileFormat::SqlInsert,
        "xlsx" => FileFormat::Xlsx,
        "xml" => FileFormat::Xml,
        "parquet" => FileFormat::Parquet(engine_export::ParquetCompression::Snappy),
        "parquet-none" => FileFormat::Parquet(engine_export::ParquetCompression::None),
        _ => FileFormat::Csv,
    }
}

fn target_of(kind: ConnectionKind) -> SqlTarget {
    SqlTarget { dialect: crate::sql_table::SqlDialect::for_kind(kind), binary: crate::sql_table::BinaryLiteral::for_kind(kind) }
}

/// `path` with `stamp` before its extension (`orders.csv` -> `orders-20260101-090000.csv`); a file of that name that exists (two runs
/// in one second) is not taken: the name gets `-2`, `-3`, ...
fn stamped(path: &str, stamp: Option<&str>) -> PathBuf {
    let path = PathBuf::from(path);
    let Some(stamp) = stamp else { return path };
    let stem = path.file_stem().map_or_else(String::new, |stem| stem.to_string_lossy().into_owned());
    let extension = path.extension().map(|extension| format!(".{}", extension.to_string_lossy())).unwrap_or_default();
    let mut candidate = path.with_file_name(format!("{stem}-{stamp}{extension}"));
    let mut n = 2;
    while candidate.exists() {
        candidate = path.with_file_name(format!("{stem}-{stamp}-{n}{extension}"));
        n += 1;
    }
    candidate
}

impl JobJson {
    fn from_plan(plan: &JobPlan, source_kind: ConnectionKind) -> Self {
        // N/A for a saved Spanner task: its key literals depend on the database's SQL dialect, which a saved job does not say, so it
        // reads by offset in the key order its statement already has.
        let keyset = plan.query.keyset.as_ref().filter(|_| source_kind != ConnectionKind::Spanner).map(|keyset| KeysetJson {
            select: keyset.select.clone(),
            columns: keyset.columns.iter().map(|column| (column.name.clone(), column.quoted.clone(), column.data_type.clone())).collect(),
            kind: kind_id(source_kind).to_owned(),
            expand_rows: keyset.expand_rows,
        });
        let sink = match &plan.sink {
            JobSink::Table { table, columns } => SinkJson {
                kind: "table".into(),
                database: table.database.clone(),
                schema: table.schema.clone(),
                object: table.object.clone(),
                columns: columns.iter().map(|column| (column.source.clone(), column.target.clone(), column.data_type.clone())).collect(),
                ..SinkJson::default()
            },
            JobSink::File { path, sql_table } => SinkJson { kind: "file".into(), path: path.display().to_string(), sql_schema: sql_table.0.clone(), sql_table: sql_table.1.clone(), ..SinkJson::default() },
        };
        Self { label: plan.label.clone(), database: plan.query.database.clone(), sql: plan.query.sql.clone(), keyset, types: plan.types.clone(), sink }
    }

    fn to_plan(&self, stamp: Option<&str>) -> JobPlan {
        let mut query = Query::new(self.database.clone(), self.sql.clone());
        query.keyset = self.keyset.as_ref().and_then(|keyset| {
            let kind = kind_from_id(&keyset.kind)?;
            Some(Keyset {
                select: keyset.select.clone(),
                columns: keyset.columns.iter().map(|(name, quoted, data_type)| KeyColumn { name: name.clone(), quoted: quoted.clone(), data_type: data_type.clone() }).collect(),
                target: target_of(kind),
                // By the engine, whatever an earlier build saved: a row comparison the engine refuses would stop the read.
                expand_rows: keyset.expand_rows || crate::app::data_transfer::reader::expands_rows(kind),
            })
        });
        let sink = if self.sink.kind == "table" {
            JobSink::Table {
                table: TargetTable { database: self.sink.database.clone(), schema: self.sink.schema.clone(), object: self.sink.object.clone() },
                columns: self.sink.columns.iter().map(|(source, target, data_type)| MappedColumn { source: source.clone(), target: target.clone(), data_type: data_type.clone() }).collect(),
            }
        } else {
            JobSink::File { path: stamped(&self.sink.path, stamp), sql_table: (self.sink.sql_schema.clone(), self.sink.sql_table.clone()) }
        };
        JobPlan { label: self.label.clone(), query, types: self.types.clone(), sink }
    }
}

impl TransferBody {
    /// The body of what a wizard is about to run. `wizard` is its own part (what it was set to), the request the plan.
    pub(in crate::app) fn of(request: &TransferRequest, source_kind: ConnectionKind, wizard: TransferBody) -> Self {
        Self {
            source: NsJson::from(&request.source),
            source_kind: kind_id(source_kind).to_owned(),
            target: request.target.as_ref().map(NsJson::from),
            format: format_id(request.format).to_owned(),
            overwrite: request.overwrite,
            sql_dialect: request.sql_dialect.map(|kind| kind_id(kind).to_owned()),
            batch_size: request.load.batch_size,
            whole_transaction: request.load.transaction == TransactionMode::Whole,
            skip_errors: request.load.on_error == OnError::SkipAndLog,
            summary: request.summary.clone(),
            jobs: request.jobs.iter().map(|job| JobJson::from_plan(job, source_kind)).collect(),
            ..wizard
        }
    }

    /// The request this body runs, for the window of no wizard (`tab_id` 0).
    pub(in crate::app) fn request(&self) -> Result<TransferRequest, String> {
        if self.jobs.is_empty() {
            return Err(t!("tasks.nothing_to_transfer").into_owned());
        }
        let stamp = (self.stamp && self.target.is_none()).then(|| chrono::Local::now().format("%Y%m%d-%H%M%S").to_string());
        Ok(TransferRequest {
            tab_id: 0,
            source: Namespace::from(&self.source),
            target: self.target.as_ref().map(Namespace::from),
            jobs: self.jobs.iter().map(|job| job.to_plan(stamp.as_deref())).collect(),
            load: LoadSettings {
                batch_size: self.batch_size.clamp(1, LoadSettings::MAX_BATCH),
                transaction: if self.whole_transaction { TransactionMode::Whole } else { TransactionMode::PerBatch },
                on_error: if self.skip_errors { OnError::SkipAndLog } else { OnError::Stop },
            },
            format: format_from_id(&self.format),
            overwrite: self.overwrite,
            sql_dialect: self.sql_dialect.as_deref().and_then(kind_from_id),
            summary: self.summary.clone(),
        })
    }
}

// ---- Run SQL Script ----------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::app) struct ScriptBody {
    pub(in crate::app) namespace: NsJson,
    /// `file` or `text`.
    pub(in crate::app) source: String,
    pub(in crate::app) path: String,
    pub(in crate::app) sql: String,
    /// The index in `crate::import::encoding::Encoding::ALL`.
    pub(in crate::app) encoding: usize,
    /// `autocommit`, `whole` or `every`.
    pub(in crate::app) transactions: String,
    pub(in crate::app) every: u64,
    pub(in crate::app) continue_on_error: bool,
}

// ---- Backup and Restore ------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::app) struct BackupBody {
    pub(in crate::app) namespace: NsJson,
    /// The options of the tool, as the JSON of `crate::backup::command`'s types.
    pub(in crate::app) options: Value,
    /// The file (or folder) a backup is written to, or the archive a restore reads.
    pub(in crate::app) path: String,
}

// ---- Compare -----------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::app) struct CompareBody {
    pub(in crate::app) source: NsJson,
    pub(in crate::app) target: NsJson,
    /// Data Compare: the table on each side.
    pub(in crate::app) source_table: String,
    pub(in crate::app) target_table: String,
    pub(in crate::app) key: Vec<String>,
    pub(in crate::app) ignore: Vec<String>,
    pub(in crate::app) tolerance: f64,
    /// Data Compare: what is compared. Empty or `table`: the one table of each side above; `tables`: the pairs below (a tab of many
    /// tables); `queries`: a query on each side, `key` naming result columns. A task saved before these keys reads as `table`.
    pub(in crate::app) scope: String,
    pub(in crate::app) pairs: Vec<TablePair>,
    pub(in crate::app) source_query: String,
    pub(in crate::app) target_query: String,
    /// Schema Compare: the options as the JSON of `CompareOptions`' booleans.
    pub(in crate::app) options: Value,
    /// Where the report is written.
    pub(in crate::app) folder: String,
}

/// A table of the source and the table of the target it is compared with.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::app) struct TablePair {
    pub(in crate::app) source: String,
    pub(in crate::app) target: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_body_written_over_old_settings_keeps_the_keys_it_does_not_know() {
        let old = r#"{"v":1,"allow_production":false,"namespace":{"connection":"c"},"from_the_future":{"a":[1,2]},"sql":"old"}"#;
        let body = ScriptBody { source: "text".into(), sql: "SELECT 1".into(), ..ScriptBody::default() };
        let written: Value = serde_json::from_str(&settings_json(Some(old), &body, true)).unwrap();
        assert_eq!(written["from_the_future"]["a"][1], 2, "an unknown key stays");
        assert_eq!((written["sql"].as_str(), written["allow_production"].as_bool(), written["v"].as_u64()), (Some("SELECT 1"), Some(true), Some(1)));
        let read: ScriptBody = serde_json::from_value(written).unwrap();
        assert_eq!(read.sql, "SELECT 1");
    }

    #[test]
    fn a_transfer_plan_round_trips_through_its_json() {
        let keyset = Keyset {
            select: "SELECT * FROM \"t\"".into(),
            columns: vec![KeyColumn { name: "id".into(), quoted: "\"id\"".into(), data_type: "integer".into() }],
            target: target_of(ConnectionKind::Sqlite),
            expand_rows: false,
        };
        let mut query = Query::new(Some("main".into()), "SELECT * FROM \"t\" ORDER BY \"id\"".into());
        query.keyset = Some(keyset);
        let plan = JobPlan {
            label: "t".into(),
            query,
            types: vec![("id".into(), "integer".into())],
            sink: JobSink::Table {
                table: TargetTable { database: "main".into(), schema: String::new(), object: "t2".into() },
                columns: vec![MappedColumn { source: "id".into(), target: "id".into(), data_type: "integer".into() }],
            },
        };
        let file = JobPlan { label: "q".into(), query: Query::new(None, "SELECT 1".into()), types: Vec::new(), sink: JobSink::File { path: PathBuf::from("/out/q.csv"), sql_table: (None, "query_result".into()) } };
        for plan in [plan, file] {
            let json = serde_json::to_string(&JobJson::from_plan(&plan, ConnectionKind::Sqlite)).unwrap();
            let back: JobJson = serde_json::from_str(&json).unwrap();
            let again = back.to_plan(None);
            assert_eq!((again.label, again.query.sql, again.query.database, again.types, again.sink), (plan.label, plan.query.sql, plan.query.database, plan.types, plan.sink));
            assert_eq!(again.query.keyset.map(|keyset| (keyset.select, keyset.columns)), plan.query.keyset.map(|keyset| (keyset.select, keyset.columns)));
        }
    }

    #[test]
    fn a_stamp_goes_before_the_extension_and_no_stamp_changes_nothing() {
        assert_eq!(stamped("/out/orders.csv", Some("20260101-090000")), PathBuf::from("/out/orders-20260101-090000.csv"));
        assert_eq!(stamped("/out/dump", Some("s")), PathBuf::from("/out/dump-s"));
        assert_eq!(stamped("/out/orders.csv", None), PathBuf::from("/out/orders.csv"));
        let dir = tempfile::tempdir().unwrap();
        let taken = dir.path().join("orders-s.csv");
        std::fs::write(&taken, "x").unwrap();
        assert_eq!(stamped(&dir.path().join("orders.csv").display().to_string(), Some("s")), dir.path().join("orders-s-2.csv"), "a name that is taken is not reused");
    }

    #[test]
    fn the_options_of_a_backup_and_a_restore_round_trip_and_a_key_a_newer_build_adds_does_not_break_them() {
        use crate::backup::command::{MongoRestoreOptions, PgDumpOptions, PgFormat, PgRestoreOptions, PgScope};
        use crate::backup::job::{DumpOptions, RestoreOptions};
        let dump = DumpOptions::Postgres(PgDumpOptions { format: PgFormat::Custom, compression: Some(5), scope: PgScope::Schemas(vec!["public".into()]), ..PgDumpOptions::default() });
        let value = serde_json::to_value(&dump).unwrap();
        assert_eq!(serde_json::to_value(serde_json::from_value::<DumpOptions>(value.clone()).unwrap()).unwrap(), value);
        let mut newer = value.clone();
        newer["Postgres"]["from_the_future"] = serde_json::json!(true);
        assert_eq!(serde_json::to_value(serde_json::from_value::<DumpOptions>(newer).unwrap()).unwrap(), value, "an unknown key is ignored");
        // A key an older build did not write is the option's default.
        let old: PgRestoreOptions = serde_json::from_value(serde_json::json!({ "clean": true })).unwrap();
        assert!(old.clean && !old.no_owner && old.jobs.is_none());
        let restore = RestoreOptions::Mongo(MongoRestoreOptions { drop: true, ..MongoRestoreOptions::default() });
        let value = serde_json::to_value(&restore).unwrap();
        assert_eq!(serde_json::to_value(serde_json::from_value::<RestoreOptions>(value.clone()).unwrap()).unwrap(), value);
    }

    #[test]
    fn every_kind_has_an_id_that_reads_back_and_an_unknown_one_is_no_task() {
        for kind in TaskKind::ALL {
            assert_eq!(TaskKind::from_id(kind.id()), Some(kind));
        }
        assert_eq!(TaskKind::from_id("teleport"), None);
        for kind in [ConnectionKind::Postgres, ConnectionKind::Sqlite, ConnectionKind::Mssql] {
            assert_eq!(kind_from_id(kind_id(kind)), Some(kind));
        }
    }
}
