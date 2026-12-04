//! Running a profile: one session of its own (opened as Find Data opens its sessions: a second session of the connection, read-only
//! where the server has it, never a SQL tab's), the columns read one at a time, off the UI thread.
//!
//! **Order.** The table's columns are described first (the tab lists them at once), then its size is learnt without reading it: the
//! catalog's estimate (one cell), and a count capped at `SAMPLE_ABOVE + 1` rows. A table that is not bigger is read whole; a bigger
//! one on a sample, unless all its rows were asked for. Then each column is read in up to three statements (the counts and extremes,
//! the most frequent values, the median) and sent to the tab as soon as it is done, so a wide table streams in.
//!
//! **Cancelling and failing.** The job's `ApplyControl` stops the statement in flight through the driver (`Runner::query`'s
//! watchdog also stops one that outlives `STATEMENT_SECS`) and no further statement starts. A column whose statements fail keeps what
//! was read and says why; the others go on.

use std::sync::Arc;
use std::time::Duration;

use engine_driver_api::sql::TableColumn;

use super::super::data_transfer::Namespace;
use super::super::find_data::run::{FindSession, FindSource, SearchFail};
use super::super::structure_edit::apply::ApplyControl;
use super::model::{self, ColumnProfile, Histogram, Scope};
use super::sql::{self, Kind, Sample, Source, SAMPLE_ABOVE, STATEMENT_SECS};
use crate::app::results::column_type::{value_kind, ValueKind};
use crate::connections::ConnectionKind;
use crate::sql_ddl::compare::qualifier_of;

const TIMEOUT: Duration = Duration::from_secs(STATEMENT_SECS);

/// What a running profile tells the tab.
#[derive(Debug)]
pub(in crate::app) enum Event {
    /// The columns to read, `(name, declared type)`, in the table's order.
    Columns(Vec<(String, String)>),
    /// What will be read of the table.
    Scope(Scope),
    /// One column done.
    Column(Box<ColumnProfile>),
    /// The profile could not run (no session, the table is gone, it cannot be read).
    Failed(String),
    /// Every column is done, or the run was cancelled.
    Finished,
}

/// What a profile needs.
pub(in crate::app) struct Job {
    pub(in crate::app) namespace: Namespace,
    pub(in crate::app) kind: ConnectionKind,
    pub(in crate::app) table: String,
    /// A table (not a view): the engines that sample by page can.
    pub(in crate::app) is_table: bool,
    /// Only this column.
    pub(in crate::app) only: Option<String>,
    /// All the rows, not a sample.
    pub(in crate::app) all_rows: bool,
    pub(in crate::app) source: FindSource,
    pub(in crate::app) control: Arc<ApplyControl>,
}

/// The histogram of one column, read on the sample (or the whole table) its profile was.
pub(in crate::app) struct HistogramJob {
    pub(in crate::app) namespace: Namespace,
    pub(in crate::app) kind: ConnectionKind,
    pub(in crate::app) table: String,
    pub(in crate::app) column: String,
    pub(in crate::app) data_type: String,
    pub(in crate::app) non_null: u64,
    pub(in crate::app) sample: Sample,
    pub(in crate::app) source: FindSource,
    pub(in crate::app) control: Arc<ApplyControl>,
}

fn failure_text(fail: SearchFail) -> String {
    match fail {
        SearchFail::Cancelled => "Cancelled.".to_owned(),
        SearchFail::TimedOut => format!("Timed out after {STATEMENT_SECS} s."),
        SearchFail::Failed(message) => message,
    }
}

type Rows = Vec<Vec<Option<String>>>;

/// A session and the statements it sends for one table.
struct Reader<'a> {
    session: &'a mut dyn FindSession,
    table: &'a str,
    control: &'a ApplyControl,
}

impl Reader<'_> {
    fn rows(&mut self, statement: &str) -> Result<Rows, SearchFail> {
        if self.control.is_cancelled() {
            return Err(SearchFail::Cancelled);
        }
        self.session.search(self.table, statement, self.control, TIMEOUT)
    }

    /// The first cell of the answer as a count.
    fn count(&mut self, statement: &str) -> Result<Option<u64>, SearchFail> {
        Ok(self.rows(statement)?.first().and_then(|row| row.first()).and_then(Option::as_deref).and_then(|text| text.trim().parse::<f64>().ok()).filter(|value| *value >= 0.0).map(|value| value as u64))
    }
}

/// What is read, from what the table's size says: the sample (`None`: the whole table), whether the distinct counts may be
/// approximate, and the scope the tab shows.
pub(in crate::app) fn choose_scope(kind: ConnectionKind, is_table: bool, all_rows: bool, counted: u64, estimate: Option<u64>) -> (Sample, bool, Scope) {
    if counted <= SAMPLE_ABOVE {
        return (Sample::Whole, false, Scope { total: Some(counted), estimate, sample: None, approximate: false, percent: None });
    }
    if all_rows {
        return (Sample::Whole, true, Scope { total: None, estimate, sample: None, approximate: true, percent: None });
    }
    let sample = Sample::of(kind, estimate, is_table);
    let percent = match sample {
        Sample::Rows { percent, .. } => percent,
        Sample::Whole => None,
    };
    (sample, false, Scope { total: None, estimate, sample: Some(sql::SAMPLE_ROWS), approximate: false, percent })
}

/// Runs `job`, blocking until it is done: call it off the UI thread. `send` hears each step.
pub(in crate::app) fn run(job: Job, send: &(dyn Fn(Event) + Sync)) {
    let Job { namespace, kind, table, is_table, only, all_rows, source, control } = job;
    let mut session = match source.open_limited(&namespace, kind, STATEMENT_SECS) {
        Ok(session) => session,
        Err(message) => return send(Event::Failed(message)),
    };
    let columns = match session.columns(&table) {
        Ok(Some(columns)) => columns,
        Ok(None) => return send(Event::Failed(format!("{table} no longer exists."))),
        Err(message) => return send(Event::Failed(message)),
    };
    let columns: Vec<TableColumn> = columns.into_iter().filter(|column| only.as_deref().is_none_or(|name| name == column.name)).collect();
    if columns.is_empty() {
        return send(Event::Failed(format!("{} is not a column of {table}.", only.unwrap_or_default())));
    }
    send(Event::Columns(columns.iter().map(|column| (column.name.clone(), column.data_type.clone())).collect()));
    let qualifier = qualifier_of(kind, &namespace.database, &namespace.schema);
    let quoted = match sql::quoted_table(kind, qualifier.as_deref(), &table) {
        Ok(quoted) => quoted,
        Err(message) => return send(Event::Failed(message)),
    };
    let mut reader = Reader { session: &mut *session, table: &table, control: &control };
    // The size, without reading the table: the catalog's guess, then a count that stops one row past the sampling threshold.
    let estimate = sql::estimate(kind, qualifier.as_deref(), &table, &quoted).and_then(|statement| reader.count(&statement).ok().flatten());
    let counted = match reader.count(&sql::probe(kind, &quoted, SAMPLE_ABOVE + 1)) {
        Ok(Some(counted)) => counted,
        Ok(None) => 0,
        Err(SearchFail::Cancelled) => return send(Event::Finished),
        Err(fail) => return send(Event::Failed(failure_text(fail))),
    };
    let (mut sample, approximate, mut scope) = choose_scope(kind, is_table, all_rows, counted, estimate);
    // An engine that cannot sample this object by page (a foreign table) takes the first rows instead.
    if let Some(check) = sql::sample_check(kind, &quoted, &sample) {
        if matches!(reader.rows(&check), Err(SearchFail::Failed(_))) {
            sample = Sample::Rows { limit: sql::SAMPLE_ROWS, percent: None };
            scope.percent = None;
        }
    }
    send(Event::Scope(scope));
    let source = Source::new(kind, quoted, sample, approximate);
    for column in &columns {
        match profile_column(&mut reader, &source, kind, column) {
            Ok(profile) => send(Event::Column(Box::new(profile))),
            Err(_) => break,
        }
    }
    send(Event::Finished);
}

/// One column's statements; `Err`: cancelled.
fn profile_column(reader: &mut Reader<'_>, source: &Source, kind: ConnectionKind, column: &TableColumn) -> Result<ColumnProfile, ()> {
    let data = sql::kind_of(kind, &column.data_type);
    let mut profile = ColumnProfile::new(&column.name, &column.data_type, data);
    let note = |profile: &mut ColumnProfile, fail: SearchFail| -> Result<(), ()> {
        if fail == SearchFail::Cancelled {
            return Err(());
        }
        profile.error.get_or_insert_with(|| failure_text(fail));
        Ok(())
    };
    let plan = match source.stats(&column.name, data) {
        Ok(plan) => plan,
        Err(message) => {
            profile.error = Some(message);
            return Ok(profile);
        }
    };
    match reader.rows(&plan.sql) {
        Ok(rows) => {
            if let Some(row) = rows.first() {
                profile.apply_stats(&plan, row);
            }
        }
        Err(fail) => {
            note(&mut profile, fail)?;
            return Ok(profile);
        }
    }
    if profile.non_null == 0 {
        return Ok(profile);
    }
    if let Ok(Some(statement)) = source.top(&column.name, data) {
        match reader.rows(&statement) {
            Ok(rows) => profile.apply_top(&rows),
            Err(fail) => note(&mut profile, fail)?,
        }
    }
    if let Ok(Some(statement)) = source.median(&column.name, data, profile.non_null) {
        match reader.rows(&statement) {
            Ok(rows) => profile.median = rows.first().and_then(|row| row.first().cloned()).flatten(),
            Err(fail) => note(&mut profile, fail)?,
        }
    }
    Ok(profile)
}

/// Reads the histogram of one column, blocking: call it off the UI thread.
pub(in crate::app) fn run_histogram(job: HistogramJob) -> Result<Histogram, String> {
    let HistogramJob { namespace, kind, table, column, data_type, non_null, sample, source, control } = job;
    let data = sql::kind_of(kind, &data_type);
    if !matches!(data, Kind::Number | Kind::Date) {
        return Err("This column has no histogram.".to_owned());
    }
    let mut session = source.open_limited(&namespace, kind, STATEMENT_SECS)?;
    let quoted = sql::quoted_table(kind, qualifier_of(kind, &namespace.database, &namespace.schema).as_deref(), &table)?;
    let source = Source::new(kind, quoted, sample, false);
    let mut reader = Reader { session: &mut *session, table: &table, control: &control };
    let bounds = reader.rows(&source.bounds(&column, data)?).map_err(failure_text)?;
    let float = |at: usize| bounds.first().and_then(|row| row.get(at)).and_then(Option::as_deref).and_then(|text| text.trim().parse::<f64>().ok()).filter(|value| value.is_finite());
    let (Some(low), Some(high)) = (float(0), float(1)) else { return Err("This column has no finite values to chart.".to_owned()) };
    let integer = data == Kind::Number && value_kind(&data_type) == ValueKind::Integer;
    let Some(plan) = model::bucket_plan(low, high, integer) else { return Ok(model::single_bar(data, low, non_null)) };
    let rows = reader.rows(&source.buckets(&column, data, plan.low, plan.width)?).map_err(failure_text)?;
    let answered: Vec<(f64, u64)> = rows
        .iter()
        .filter_map(|row| Some((row.first()?.as_deref()?.trim().parse::<f64>().ok()?, row.get(1)?.as_deref()?.trim().parse::<f64>().ok()? as u64)))
        .collect();
    Ok(model::histogram(data, integer, plan, &answered))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A session that answers by what the statement is about, and logs what it was sent.
    struct Scripted {
        log: Arc<Mutex<Vec<String>>>,
        columns: Vec<TableColumn>,
        /// The rows `COUNT(*)` of the probe says.
        probe: u64,
        /// Statements that fail, by a word in them.
        fail: Vec<(&'static str, SearchFail)>,
        /// Cancel the run's control when this word is seen.
        cancel_on: Option<(&'static str, Arc<ApplyControl>)>,
    }

    fn column(name: &str, data_type: &str) -> TableColumn {
        TableColumn { name: name.into(), data_type: data_type.into(), nullable: true, ..TableColumn::default() }
    }

    fn cells(values: &[&str]) -> Rows {
        vec![values.iter().map(|value| Some((*value).to_owned())).collect()]
    }

    impl FindSession for Scripted {
        fn tables(&mut self) -> Result<Vec<String>, String> {
            Ok(vec!["orders".into()])
        }

        fn columns(&mut self, _table: &str) -> Result<Option<Vec<TableColumn>>, String> {
            Ok(Some(self.columns.clone()))
        }

        fn search(&mut self, _table: &str, sql: &str, _control: &ApplyControl, _timeout: Duration) -> Result<Rows, SearchFail> {
            self.log.lock().unwrap().push(sql.to_owned());
            if let Some((word, control)) = &self.cancel_on {
                if sql.contains(word) {
                    control.cancel();
                    return Err(SearchFail::Cancelled);
                }
            }
            if let Some((_, fail)) = self.fail.iter().find(|(word, _)| sql.contains(word)) {
                return Err(match fail {
                    SearchFail::Cancelled => SearchFail::Cancelled,
                    SearchFail::TimedOut => SearchFail::TimedOut,
                    SearchFail::Failed(message) => SearchFail::Failed(message.clone()),
                });
            }
            Ok(if sql.contains("tx_one") {
                cells(&[&self.probe.to_string()])
            } else if sql.contains("reltuples") {
                cells(&["12000000"])
            } else if sql.contains("MIN(tx_e)") {
                cells(&["1", "10"])
            } else if sql.contains("tx_b") {
                vec![vec![Some("0".into()), Some("4".into())], vec![Some("9".into()), Some("6".into())]]
            } else if sql.contains("tx_count") {
                vec![vec![Some("paid".into()), Some("7".into())], vec![Some("open".into()), Some("3".into())]]
            } else if sql.contains("OFFSET") {
                cells(&["5"])
            } else if sql.contains("MIN(\"qty\")") {
                cells(&["10", "9", "4", "1", "10", "5.5"])
            } else if sql.contains("char_length") {
                cells(&["10", "10", "2", "open", "paid", "4", "4", "4"])
            } else {
                cells(&["10", "0"])
            })
        }
    }

    fn job(source: FindSource, only: Option<&str>, all_rows: bool, control: Arc<ApplyControl>) -> Job {
        Job { namespace: Namespace { connection: "c".into(), database: "shop".into(), schema: "public".into() }, kind: ConnectionKind::Postgres, table: "orders".into(), is_table: true, only: only.map(str::to_owned), all_rows, source, control }
    }

    fn scripted(probe: u64, fail: Vec<(&'static str, SearchFail)>) -> (Arc<Mutex<Vec<String>>>, FindSource) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let columns = vec![column("qty", "integer"), column("status", "text"), column("blob", "bytea")];
        let shared = Arc::clone(&log);
        let fail = Arc::new(Mutex::new(fail));
        let make = move |_: &Namespace| -> Result<Box<dyn FindSession>, String> {
            let fail = fail.lock().unwrap().drain(..).collect();
            Ok(Box::new(Scripted { log: Arc::clone(&shared), columns: columns.clone(), probe, fail, cancel_on: None }))
        };
        (log, FindSource::Injected(Arc::new(make)))
    }

    fn collect(job: Job) -> Vec<String> {
        let seen = Mutex::new(Vec::new());
        run(job, &|event| {
            seen.lock().unwrap().push(match event {
                Event::Columns(columns) => format!("columns {}", columns.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>().join(",")),
                Event::Scope(scope) => format!("scope total={:?} sample={:?} approx={}", scope.total, scope.sample, scope.approximate),
                Event::Column(profile) => format!("column {} rows={} nulls={} distinct={:?} top={} median={:?} error={:?}", profile.name, profile.rows, profile.nulls(), profile.distinct, profile.top.len(), profile.median, profile.error),
                Event::Failed(message) => format!("failed {message}"),
                Event::Finished => "finished".to_owned(),
            });
        });
        seen.into_inner().unwrap()
    }

    #[test]
    fn a_small_table_is_read_whole_one_column_at_a_time_and_each_column_is_sent_when_done() {
        let (log, source) = scripted(10, Vec::new());
        let seen = collect(job(source, None, false, Arc::new(ApplyControl::default())));
        assert_eq!(seen[0], "columns qty,status,blob");
        assert_eq!(seen[1], "scope total=Some(10) sample=None approx=false");
        assert_eq!(seen[2], "column qty rows=10 nulls=1 distinct=Some(4) top=2 median=Some(\"5\") error=None");
        assert!(seen[3].starts_with("column status rows=10"), "{}", seen[3]);
        assert_eq!(seen[4], "column blob rows=10 nulls=10 distinct=None top=0 median=None error=None");
        assert_eq!(seen.last().unwrap(), "finished");
        let log = log.lock().unwrap();
        // The column statements never overlap: all of qty's come before any of status's.
        let at = |needle: &str| log.iter().position(|sql| sql.contains(needle)).unwrap();
        assert!(at("\"qty\"") < at("\"status\"") && at("\"status\"") < at("\"blob\""));
        assert!(log.iter().all(|sql| sql.starts_with("SELECT ")), "{log:?}");
        assert!(log.iter().all(|sql| !sql.contains("TABLESAMPLE")), "a small table is read whole");
    }

    #[test]
    fn a_big_table_is_sampled_until_all_its_rows_are_asked_for() {
        let (log, source) = scripted(1_000_001, Vec::new());
        let seen = collect(job(source, Some("qty"), false, Arc::new(ApplyControl::default())));
        assert_eq!(seen[0], "columns qty");
        assert_eq!(seen[1], "scope total=None sample=Some(100000) approx=false");
        assert!(log.lock().unwrap().iter().any(|sql| sql.contains("TABLESAMPLE SYSTEM (1.0000) REPEATABLE (1) LIMIT 100000")), "{:?}", log.lock().unwrap());
        let (log, source) = scripted(1_000_001, Vec::new());
        let seen = collect(job(source, Some("qty"), true, Arc::new(ApplyControl::default())));
        assert_eq!(seen[1], "scope total=None sample=None approx=true");
        assert!(log.lock().unwrap().iter().all(|sql| !sql.contains("TABLESAMPLE") && !sql.contains("LIMIT 100000)")));
    }

    #[test]
    fn a_column_that_fails_says_why_and_the_next_one_is_read() {
        let (_, source) = scripted(10, vec![("\"qty\"", SearchFail::Failed("permission denied for column qty".into()))]);
        let seen = collect(job(source, None, false, Arc::new(ApplyControl::default())));
        assert_eq!(seen[2], "column qty rows=0 nulls=0 distinct=None top=0 median=None error=Some(\"permission denied for column qty\")");
        assert!(seen[3].starts_with("column status rows=10"));
        assert_eq!(seen.last().unwrap(), "finished");
        // A median that times out leaves the rest of the column in place.
        let (_, source) = scripted(10, vec![("OFFSET", SearchFail::TimedOut)]);
        let seen = collect(job(source, Some("qty"), false, Arc::new(ApplyControl::default())));
        assert_eq!(seen[2], "column qty rows=10 nulls=1 distinct=Some(4) top=2 median=None error=Some(\"Timed out after 120 s.\")");
    }

    #[test]
    fn a_cancel_stops_the_next_statement_and_the_run_ends_with_what_was_read() {
        let control = Arc::new(ApplyControl::default());
        let log = Arc::new(Mutex::new(Vec::new()));
        let (shared, stop) = (Arc::clone(&log), Arc::clone(&control));
        let make = move |_: &Namespace| -> Result<Box<dyn FindSession>, String> {
            Ok(Box::new(Scripted { log: Arc::clone(&shared), columns: vec![column("qty", "integer"), column("status", "text")], probe: 10, fail: Vec::new(), cancel_on: Some(("char_length", Arc::clone(&stop))) }))
        };
        let seen = collect(job(FindSource::Injected(Arc::new(make)), None, false, control));
        assert!(seen.iter().any(|line| line.starts_with("column qty")));
        assert!(!seen.iter().any(|line| line.starts_with("column status")), "the cancelled column is not sent: {seen:?}");
        assert_eq!(seen.last().unwrap(), "finished");
        // Cancelled before it starts: nothing but the session's setup is sent.
        let (log, source) = scripted(10, Vec::new());
        let control = Arc::new(ApplyControl::default());
        control.cancel();
        let seen = collect(job(source, None, false, control));
        assert_eq!(seen.last().unwrap(), "finished");
        assert!(log.lock().unwrap().is_empty());
    }

    #[test]
    fn a_table_that_cannot_be_read_or_a_missing_column_fails_the_run() {
        let (_, source) = scripted(10, vec![("tx_one", SearchFail::Failed("permission denied for table orders".into()))]);
        assert_eq!(collect(job(source, None, false, Arc::new(ApplyControl::default()))), ["columns qty,status,blob", "failed permission denied for table orders"]);
        let (_, source) = scripted(10, Vec::new());
        assert_eq!(collect(job(source, Some("nope"), false, Arc::new(ApplyControl::default()))), ["failed nope is not a column of orders."]);
        let refused = FindSource::Injected(Arc::new(|_: &Namespace| Err("could not connect".to_owned())));
        assert_eq!(collect(job(refused, None, false, Arc::new(ApplyControl::default()))), ["failed could not connect"]);
    }

    #[test]
    fn the_size_decides_the_scope() {
        let postgres = ConnectionKind::Postgres;
        let (sample, approximate, scope) = choose_scope(postgres, true, false, 1_000_000, Some(900_000));
        assert_eq!((sample, approximate, scope.total, scope.sample), (Sample::Whole, false, Some(1_000_000), None));
        let (sample, _, scope) = choose_scope(ConnectionKind::Mysql, true, false, 1_000_001, Some(5_000_000));
        assert_eq!((sample, scope.sample, scope.estimate, scope.percent), (Sample::Rows { limit: 100_000, percent: None }, Some(100_000), Some(5_000_000), None));
        let (_, approximate, scope) = choose_scope(ConnectionKind::Clickhouse, false, true, 1_000_001, None);
        assert!(approximate && scope.sample.is_none() && scope.total.is_none());
    }

    #[test]
    fn the_histogram_reads_the_bounds_then_the_buckets_on_the_same_sample() {
        let (log, source) = scripted(10, Vec::new());
        let job = HistogramJob {
            namespace: Namespace { connection: "c".into(), database: "shop".into(), schema: "public".into() },
            kind: ConnectionKind::Postgres,
            table: "orders".into(),
            column: "qty".into(),
            data_type: "integer".into(),
            non_null: 10,
            sample: Sample::Rows { limit: 100_000, percent: Some(1.0) },
            source,
            control: Arc::new(ApplyControl::default()),
        };
        let histogram = run_histogram(job).unwrap();
        assert_eq!(histogram.buckets.len(), 10, "1 to 10 as integers: one bar each");
        assert_eq!((histogram.buckets[0].count, histogram.buckets[9].count), (4, 6));
        let log = log.lock().unwrap();
        assert_eq!(log.len(), 2);
        assert!(log.iter().all(|sql| sql.contains("TABLESAMPLE SYSTEM (1.0000) REPEATABLE (1) LIMIT 100000")));
        // A text column has none.
        let (_, source) = scripted(10, Vec::new());
        let job = HistogramJob { namespace: Namespace { connection: "c".into(), database: String::new(), schema: String::new() }, kind: ConnectionKind::Postgres, table: "orders".into(), column: "status".into(), data_type: "text".into(), non_null: 1, sample: Sample::Whole, source, control: Arc::new(ApplyControl::default()) };
        assert!(run_histogram(job).is_err());
    }
}
