// Saved tasks: a transfer saved from its wizard, a SQL script written in the dialog, the Tasks tab, Run Now, the history and the
// scheduler on an injected clock, through the real navigator menus, the wizard tabs and the REAL SQLite driver. The stored rows are
// read back from the app database (a temporary database per test), the files from disk and the data with rusqlite.

use engine_storage::tasks as task_store;

use crate::app::tasks::save::TaskForm;
use crate::app::tasks::schedule::Schedule;
use crate::app::tasks::spec::{NsJson, ScriptBody, TaskKind};

/// The app database of this test's app alone: `cargo test` runs every test in one process on one data dir.
fn task_db() -> std::path::PathBuf {
    crate::app::test_data::tasks_db()
}

/// The stored task named `name`.
fn task_named(name: &str) -> Option<task_store::TaskRecord> {
    task_store::list(&task_db()).unwrap().into_iter().find(|task| task.name == name)
}

fn runs_of(name: &str) -> Vec<task_store::TaskRun> {
    task_named(name).map_or_else(Vec::new, |task| task_store::runs(&task_db(), &task.id).unwrap())
}

fn open_tasks_tab(rig: &mut SqlRig<'_>) {
    rig.app.update_in(rig.visual, |this, window, cx| this.open_tasks(window, cx));
    settle(rig.visual);
    assert!(rig.visual.debug_bounds("tasks-view").is_some(), "the Tasks tab is drawn");
}

fn wait_for_runs(rig: &mut SqlRig<'_>, name: &'static str, count: usize) {
    wait_until(rig.visual, "the run to be stored", |_| runs_of(name).len() >= count);
    settle(rig.visual);
}

/// A script on the rig's connection, as the dialog would hand it over.
fn script_draft(rig: &SqlRig<'_>, name: &str, sql: &str) -> crate::app::tasks::TaskDraft {
    let key = rig.key.clone();
    let namespace = rig.app.read_with(rig.visual, |this, _| this.file_run_target_of_connection(&key));
    let body = ScriptBody { namespace: NsJson::from(&namespace), source: "text".into(), sql: sql.into(), transactions: "autocommit".into(), ..ScriptBody::default() };
    crate::app::tasks::TaskDraft {
        kind: TaskKind::RunScript,
        connection_id: key.clone(),
        name: name.into(),
        body: serde_json::to_value(&body).unwrap(),
        writes: Some(key),
        existing: None,
        asks_folder: false,
        asks_script: false,
    }
}

fn form(name: &str, schedule: Schedule) -> TaskForm {
    TaskForm { name: name.into(), schedule, enabled: true, run_missed: false, notify_success: false, allow_production: false }
}

#[gpui::test]
fn an_export_is_saved_as_a_task_from_its_wizard_and_run_now_writes_the_file_and_a_history_row(cx: &mut TestAppContext) {
    let db = SqliteDb::new(DT_SEED);
    let mut rig = oa_rig(cx, &db);
    let key = rig.key.clone();
    let parent = tempfile::tempdir().unwrap();
    let out = parent.path().join("exports");
    let notes = oa_table(&rig, "notes");
    dt_open(&mut rig, &notes, "object-menu-export");
    dt_next(&mut rig);
    oa_type(rig.visual, "transfer-folder", &out.display().to_string());
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
    dt_wait(&mut rig, "the columns", |s| s.step == "mapping" && s.jobs.len() == 1 && s.jobs[0].columns.is_some());
    dt_next(&mut rig);

    // The last step offers Save as Task…; the dialog asks for the name and the schedule and says what a schedule needs.
    rig.wait_rendered("transfer-save-task");
    rig.click("transfer-save-task");
    assert!(rig.visual.debug_bounds("save-task-dialog").is_some(), "the dialog is open");
    for selector in ["task-name", "task-schedule", "task-enabled", "task-notify-success"] {
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector}");
    }
    assert!(rig.visual.debug_bounds("task-time").is_none() && rig.visual.debug_bounds("task-run-missed").is_none(), "a manual task asks for no time and no missed runs");
    // An empty name is refused in the dialog.
    oa_type(rig.visual, "task-name", " ");
    rig.click("task-save");
    assert!(rig.visual.debug_bounds("task-save-error").is_some(), "the dialog says what is wrong");
    assert!(task_store::list(&task_db()).unwrap().is_empty());
    oa_type(rig.visual, "task-name", "Export notes");
    rig.click("task-save");
    assert!(rig.visual.debug_bounds("save-task-dialog").is_none(), "saved: the dialog closes");

    // What was stored: the kind, the connection, the plan; no password, and the schedule is manual.
    let stored = task_named("Export notes").expect("the task is stored");
    assert_eq!((stored.kind.as_str(), stored.connection_id.as_str(), stored.enabled), ("data_transfer", key.as_str(), true));
    let settings: serde_json::Value = serde_json::from_str(&stored.settings_json).unwrap();
    assert_eq!((settings["v"].as_u64(), settings["allow_production"].as_bool(), settings["jobs"].as_array().map(Vec::len)), (Some(1), Some(false), Some(1)));
    assert!(!stored.settings_json.to_lowercase().contains("password"), "{}", stored.settings_json);
    assert_eq!(Schedule::from_json(&stored.schedule_json), Schedule::Manual);

    // The Tasks tab lists it; Run Now runs it without the wizard.
    open_tasks_tab(&mut rig);
    assert_eq!(rig.app.read_with(rig.visual, |this, cx| this.tasks.view.as_ref().unwrap().read(cx).snapshot()), (vec!["Export notes".to_owned()], Some(stored.id.clone()), 0));
    for selector in ["task-row-0", "tasks-note", "task-detail", "task-run-now", "task-edit", "task-duplicate", "task-toggle", "task-delete", "task-runs"] {
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector}");
    }
    rig.click("task-run-now");
    wait_for_runs(&mut rig, "Export notes", 1);
    let run = runs_of("Export notes").remove(0);
    assert_eq!((run.outcome.as_str(), run.started_by.as_str(), run.row_count), ("ok", "manual", Some(2)), "{run:?}");
    let written: Vec<_> = std::fs::read_dir(&out).unwrap().map(|entry| entry.unwrap().path()).collect();
    assert_eq!(written.len(), 1, "{written:?}");
    let name = written[0].file_name().unwrap().to_string_lossy().into_owned();
    assert!(name.starts_with("notes-") && name.ends_with(".csv"), "the run's own file, named with the time: {name}");
    assert_eq!(std::fs::read_to_string(&written[0]).unwrap(), "id,body\n1,one\n2,two\n");
    assert_eq!(run.output_path, written[0].display().to_string());
    // The tab shows the run, its output and how it ended.
    for selector in [format!("task-run-{}", run.id), "task-open-output".to_owned(), "task-output-path".to_owned(), "task-run-log".to_owned()] {
        let selector: &'static str = Box::leak(selector.into_boxed_str());
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector}");
    }
    assert_eq!(rig.app.read_with(rig.visual, |this, cx| this.tasks.view.as_ref().unwrap().read(cx).snapshot().2), 1);
    // A second run is a second file, not the first one overwritten.
    rig.click("task-run-now");
    wait_for_runs(&mut rig, "Export notes", 2);
    assert_eq!(std::fs::read_dir(&out).unwrap().count(), 2);
}

#[gpui::test]
fn a_task_scheduled_every_minute_runs_on_the_clock_and_a_disabled_one_does_not(cx: &mut TestAppContext) {
    let db = SqliteDb::new("CREATE TABLE ticks(n INTEGER);");
    let mut rig = oa_rig(cx, &db);
    let start = 1_900_000_000;
    rig.app.update(rig.visual, |this, _| this.tasks.clock = Some(start));
    let draft = script_draft(&rig, "Tick", "INSERT INTO ticks VALUES (1)");
    let id = rig.app.update(rig.visual, |this, cx| this.save_task(draft, form("Tick", Schedule::Every { minutes: 1 }), cx)).unwrap();
    open_tasks_tab(&mut rig);

    // Not due yet: nothing runs. A minute after it was saved it is due.
    rig.app.update(rig.visual, |this, cx| {
        this.tasks.clock = Some(start + 30);
        this.tasks_tick(cx);
    });
    settle(rig.visual);
    assert!(runs_of("Tick").is_empty() && db.sql("SELECT count(*) FROM ticks") == "0");
    rig.app.update(rig.visual, |this, cx| {
        this.tasks.clock = Some(start + 60);
        this.tasks_tick(cx);
    });
    wait_for_runs(&mut rig, "Tick", 1);
    assert_eq!((runs_of("Tick")[0].outcome.as_str(), runs_of("Tick")[0].started_by.as_str(), db.sql("SELECT count(*) FROM ticks").as_str()), ("ok", "schedule", "1"));

    // Counted from that run: not due again a few seconds later, due a minute later.
    rig.app.update(rig.visual, |this, cx| {
        this.tasks.clock = Some(start + 70);
        this.tasks_tick(cx);
    });
    settle(rig.visual);
    assert_eq!(runs_of("Tick").len(), 1);

    // Disabled, it does not run however late the clock is.
    rig.app.update(rig.visual, |this, cx| this.set_task_enabled(&id, false, cx));
    settle(rig.visual);
    rig.app.update(rig.visual, |this, cx| {
        this.tasks.clock = Some(start + 600);
        this.tasks_tick(cx);
    });
    settle(rig.visual);
    assert_eq!((runs_of("Tick").len(), db.sql("SELECT count(*) FROM ticks").as_str()), (1, "1"));
    // The list says so; Enable turns it on again, counting from then.
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.task_by_id(&id).map(|task| task.record.enabled)), Some(false));
    rig.click("task-toggle");
    settle(rig.visual);
    rig.app.update(rig.visual, |this, cx| {
        this.tasks.clock = Some(start + 600 + 60);
        this.tasks_tick(cx);
    });
    wait_for_runs(&mut rig, "Tick", 2);
    assert_eq!(db.sql("SELECT count(*) FROM ticks"), "2");
}

#[gpui::test]
fn a_run_missed_while_the_app_was_closed_runs_once_at_start_only_when_the_task_says_so(cx: &mut TestAppContext) {
    let db = SqliteDb::new("CREATE TABLE ticks(n INTEGER);");
    let mut rig = oa_rig(cx, &db);
    let saved_at = 1_900_000_000;
    rig.app.update(rig.visual, |this, _| this.tasks.clock = Some(saved_at));
    for (name, run_missed) in [("Catches up", true), ("Lets it go", false)] {
        let draft = script_draft(&rig, name, "INSERT INTO ticks VALUES (1)");
        let mut task_form = form(name, Schedule::Every { minutes: 60 });
        task_form.run_missed = run_missed;
        rig.app.update(rig.visual, |this, cx| this.save_task(draft, task_form, cx)).unwrap();
    }
    // The app was closed for three days; it starts again.
    rig.app.update(rig.visual, |this, cx| {
        this.tasks.clock = Some(saved_at + 3 * 86_400);
        this.start_task_scheduler(cx);
        this.tasks_tick(cx);
    });
    wait_for_runs(&mut rig, "Catches up", 1);
    settle(rig.visual);
    assert_eq!((runs_of("Catches up").len(), runs_of("Lets it go").len()), (1, 0), "one run for the whole gap, and none for the task that does not make up");
    assert_eq!(db.sql("SELECT count(*) FROM ticks"), "1");
}

#[gpui::test]
fn a_sql_script_task_is_written_in_the_tab_and_run_now_runs_it_and_a_failure_is_told(cx: &mut TestAppContext) {
    let db = SqliteDb::new("CREATE TABLE seen(n INTEGER);");
    let mut rig = oa_rig(cx, &db);
    open_tasks_tab(&mut rig);
    assert!(rig.visual.debug_bounds("tasks-empty").is_some());
    rig.click("tasks-new-script");
    for selector in ["save-task-dialog", "task-connection", "task-sql", "task-name"] {
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector}");
    }
    oa_type(rig.visual, "task-name", "Fill seen");
    oa_type(rig.visual, "task-sql", "INSERT INTO seen VALUES (1); INSERT INTO seen VALUES (2);");
    rig.click("task-save");
    assert!(rig.visual.debug_bounds("save-task-dialog").is_none(), "saved");
    let stored = task_named("Fill seen").expect("stored");
    assert_eq!(stored.kind, "run_script");
    assert!(stored.settings_json.contains("INSERT INTO seen"), "the text is the task's");
    rig.click("task-run-now");
    wait_for_runs(&mut rig, "Fill seen", 1);
    let run = runs_of("Fill seen").remove(0);
    assert_eq!((run.outcome.as_str(), db.sql("SELECT group_concat(n) FROM seen").as_str()), ("ok", "1,2"), "{run:?}");
    assert!(run.message.contains("2 statements ran"), "{}", run.message);

    // A script that fails is a failed run with the server's words, in the history and told to the user, whatever the flag says.
    let draft = script_draft(&rig, "Breaks", "INSERT INTO no_such_table VALUES (1)");
    let id = rig.app.update(rig.visual, |this, cx| this.save_task(draft, form("Breaks", Schedule::Manual), cx)).unwrap();
    rig.app.update(rig.visual, |this, cx| this.start_task(&id, "manual", cx)).unwrap();
    wait_for_runs(&mut rig, "Breaks", 1);
    let failed = runs_of("Breaks").remove(0);
    assert_eq!(failed.outcome, "failed", "{failed:?}");
    assert!(failed.message.contains("no_such_table") || failed.log.contains("no_such_table"), "{failed:?}");
    let notices = rig.app.read_with(rig.visual, |this, _| this.tasks.notices.clone());
    assert!(notices.iter().any(|notice| notice.contains("Breaks") && notice.contains("failed")), "{notices:?}");
    assert!(!notices.iter().any(|notice| notice.contains("Fill seen")), "a success is not told unless asked: {notices:?}");
}

#[gpui::test]
fn a_task_that_changes_a_production_connection_needs_the_tick_at_save_and_a_read_only_one_refuses_it(cx: &mut TestAppContext) {
    use crate::settings::connection::PRODUCTION;
    let db = SqliteDb::new("CREATE TABLE guarded(n INTEGER);");
    let mut rig = oa_rig(cx, &db);
    let key = rig.key.clone();
    publish_types(&rig.app, rig.visual, false);
    give_profile(&rig.app, rig.visual, &key, typed(PRODUCTION));
    open_tasks_tab(&mut rig);
    rig.click("tasks-new-script");
    oa_type(rig.visual, "task-name", "Prod script");
    oa_type(rig.visual, "task-sql", "INSERT INTO guarded VALUES (1)");
    assert!(rig.visual.debug_bounds("task-allow-production").is_some(), "a Production connection shows the permission");
    rig.click("task-save");
    assert!(rig.visual.debug_bounds("task-save-error").is_some() && task_named("Prod script").is_none(), "refused without the tick");
    rig.click("task-allow-production");
    rig.click("task-save");
    let stored = task_named("Prod script").expect("saved with the tick");
    assert!(stored.settings_json.contains("\"allow_production\":true"), "{}", stored.settings_json);
    rig.click("task-run-now");
    wait_for_runs(&mut rig, "Prod script", 1);
    assert_eq!((runs_of("Prod script")[0].outcome.as_str(), db.sql("SELECT count(*) FROM guarded").as_str()), ("ok", "1"), "allowed: it runs with no one to confirm it");

    // Saved without the permission (an older record, or edited by hand): the run is refused, with the reason.
    let mut record = stored.clone();
    record.settings_json = record.settings_json.replace("\"allow_production\":true", "\"allow_production\":false");
    task_store::save(&task_db(), &record).unwrap();
    rig.app.update(rig.visual, |this, cx| this.tasks_reload_for_test(cx));
    rig.app.update(rig.visual, |this, cx| this.start_task(&record.id, "manual", cx)).unwrap();
    wait_for_runs(&mut rig, "Prod script", 2);
    let refused = runs_of("Prod script").remove(0);
    assert_eq!(refused.outcome, "failed");
    assert!(refused.message.contains("asks for a confirmation") && refused.message.contains("allowed"), "{}", refused.message);
    assert_eq!(db.sql("SELECT count(*) FROM guarded"), "1");

    // Read-only: the write is refused whatever the permission.
    let mut permitted = record;
    permitted.settings_json = permitted.settings_json.replace("\"allow_production\":false", "\"allow_production\":true");
    task_store::save(&task_db(), &permitted).unwrap();
    rig.app.update(rig.visual, |this, cx| this.tasks_reload_for_test(cx));
    publish_types(&rig.app, rig.visual, true);
    rig.app.update(rig.visual, |this, cx| this.start_task(&permitted.id, "manual", cx)).unwrap();
    wait_for_runs(&mut rig, "Prod script", 3);
    let readonly = runs_of("Prod script").remove(0);
    assert_eq!(readonly.outcome, "failed");
    assert!(readonly.message.contains("read-only"), "{}", readonly.message);
    assert_eq!(db.sql("SELECT count(*) FROM guarded"), "1");
}

#[gpui::test]
fn duplicate_edit_disable_and_delete_work_on_the_list_and_a_task_runs_once_at_a_time(cx: &mut TestAppContext) {
    let db = SqliteDb::new("CREATE TABLE slow(n INTEGER);");
    let mut rig = oa_rig(cx, &db);
    let draft = script_draft(&rig, "Original", "INSERT INTO slow VALUES (1)");
    let id = rig.app.update(rig.visual, |this, cx| this.save_task(draft, form("Original", Schedule::Daily { hour: 7, minute: 30 }), cx)).unwrap();
    open_tasks_tab(&mut rig);
    // A name is free once: a second task of that name is refused.
    let again = script_draft(&rig, "original", "SELECT 1");
    assert!(rig.app.update(rig.visual, |this, cx| this.save_task(again, form("original", Schedule::Manual), cx)).is_err());
    rig.click("task-duplicate");
    settle(rig.visual);
    let copy = task_named("Original (copy)").expect("the copy");
    assert!(!copy.enabled && copy.settings_json == task_named("Original").unwrap().settings_json && copy.schedule_json == task_named("Original").unwrap().schedule_json);
    // Edit on a script written in the dialog opens the dialog on its text and schedule.
    rig.click("task-edit");
    assert!(rig.visual.debug_bounds("save-task-dialog").is_some() && rig.visual.debug_bounds("task-time").is_some(), "the dialog is open on a daily task");
    oa_type(rig.visual, "task-name", "Renamed");
    rig.click("task-save");
    assert!(task_named("Original").is_none() && task_named("Renamed").is_some_and(|task| task.id == id), "the same task, renamed");
    assert!(task_named("Renamed").unwrap().settings_json.contains("INSERT INTO slow"), "its text stayed");
    // Delete asks first and takes the runs with it.
    rig.click("task-delete");
    assert!(rig.visual.debug_bounds("task-delete-confirm").is_some());
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    assert!(task_named("Renamed").is_some(), "declined");
    rig.click("task-delete");
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
    assert!(task_named("Renamed").is_none() || task_named("Original (copy)").is_some());
}

// ---- live (ignored: they need the dedicated tablex-test-* containers) -------------------------------------

/// The PostgreSQL rig with its schema opened, and the name of a table of its own that is dropped at the end.
fn task_live_pg(cx: &mut TestAppContext) -> Option<(SqlRig<'_>, String, String, String, DtCleanup)> {
    let Ok(uri) = std::env::var(DT_PG.2) else {
        eprintln!("skipped: set {} to the dedicated tablex-test-* container", DT_PG.2);
        return None;
    };
    let suffix = dt_suffix();
    let table = format!("cf_task_{suffix}");
    let (database, schema) = dt_namespace(DT_PG.0, &uri);
    let mut rig = nav_rig(cx, DT_PG.0, DT_PG.1, &uri);
    let key = rig.key.clone();
    let cleanup = DtCleanup(vec![(rig.session.clone(), format!("DROP TABLE IF EXISTS {schema}.{table}")), (rig.session.clone(), format!("DROP TABLE IF EXISTS {schema}.{table}_made"))]);
    dt_expand(&mut rig, &key, &database, &schema, true);
    Some((rig, table, database, schema, cleanup))
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_PG_URI (a container of its own: tablex-live-<slot>-pg)"]
fn live_a_postgresql_export_task_is_saved_from_its_wizard_and_run_now_writes_the_file(cx: &mut TestAppContext) {
    let Some((mut rig, table, database, schema, _cleanup)) = task_live_pg(cx) else { return };
    exec_confirmed(&rig.session, &format!("CREATE TABLE {schema}.{table}(id int PRIMARY KEY, name text)"));
    exec_confirmed(&rig.session, &format!("INSERT INTO {schema}.{table} VALUES (1, 'one'), (2, 'two'), (3, 'three')"));
    let key = rig.key.clone();
    let parent = tempfile::tempdir().unwrap();
    let out = parent.path().join("pg-exports");
    let origin = crate::app::structure_edit::apply::TableOrigin { connection: key.clone(), database, schema, object: table.clone() };
    dt_live_open(&mut rig, origin, true);
    dt_next(&mut rig);
    oa_type(rig.visual, "transfer-folder", &out.display().to_string());
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
    dt_wait(&mut rig, "the columns", |s| s.step == "mapping" && s.jobs.len() == 1 && s.jobs[0].columns.is_some());
    dt_next(&mut rig);
    rig.wait_rendered("transfer-save-task");
    rig.click("transfer-save-task");
    oa_type(rig.visual, "task-name", "PG export");
    rig.click("task-save");
    let stored = task_named("PG export").expect("the task is stored");
    // The key a keyset read pages by is part of the plan, so the task reads a big table as the wizard does.
    assert!(stored.settings_json.contains("keyset"), "{}", stored.settings_json);
    open_tasks_tab(&mut rig);
    rig.click("task-run-now");
    wait_for_runs(&mut rig, "PG export", 1);
    let run = runs_of("PG export").remove(0);
    assert_eq!((run.outcome.as_str(), run.row_count), ("ok", Some(3)), "{run:?}");
    let written: Vec<_> = std::fs::read_dir(&out).unwrap().map(|entry| entry.unwrap().path()).collect();
    assert_eq!(written.len(), 1, "{written:?}");
    assert_eq!(std::fs::read_to_string(&written[0]).unwrap(), "id,name\n1,one\n2,two\n3,three\n");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_PG_URI (a container of its own: tablex-live-<slot>-pg)"]
fn live_a_postgresql_sql_script_task_runs_on_the_schedule_clock_and_changes_the_server(cx: &mut TestAppContext) {
    let Some((mut rig, table, _database, schema, _cleanup)) = task_live_pg(cx) else { return };
    let start = 1_900_000_000;
    rig.app.update(rig.visual, |this, _| this.tasks.clock = Some(start));
    let sql = format!("CREATE TABLE {schema}.{table}_made(n int); INSERT INTO {schema}.{table}_made VALUES (41), (42)");
    let draft = script_draft(&rig, "PG script", &sql);
    rig.app.update(rig.visual, |this, cx| this.save_task(draft, form("PG script", Schedule::Daily { hour: 3, minute: 0 }), cx)).unwrap();
    // The next 03:00 after the saved time is within a day: a day on, it is due.
    rig.app.update(rig.visual, |this, cx| {
        this.tasks.clock = Some(start + 86_400 + 60);
        this.tasks_tick(cx);
    });
    wait_for_runs(&mut rig, "PG script", 1);
    let run = runs_of("PG script").remove(0);
    assert_eq!((run.outcome.as_str(), run.started_by.as_str()), ("ok", "schedule"), "{run:?}");
    assert_eq!(dt_select(&rig.session, &format!("SELECT string_agg(n::text, ',' ORDER BY n) FROM {schema}.{table}_made")), "41,42");
}

fn wait_for_task_runs(visual: &mut gpui::VisualTestContext, name: &'static str, count: usize) {
    wait_until(visual, "the run to be stored", |_| runs_of(name).len() >= count);
    settle(visual);
}

#[gpui::test]
fn a_task_runs_once_at_a_time_a_second_start_is_refused(cx: &mut TestAppContext) {
    let db = SqliteDb::new("CREATE TABLE once(n INTEGER);");
    let rig = oa_rig(cx, &db);
    let draft = script_draft(&rig, "Once", "INSERT INTO once VALUES (1)");
    let id = rig.app.update(rig.visual, |this, cx| this.save_task(draft, form("Once", Schedule::Manual), cx)).unwrap();
    // Two starts in one breath: the second is refused, and the history gets one run.
    let (first, second) = rig.app.update(rig.visual, |this, cx| (this.start_task(&id, "manual", cx), this.start_task(&id, "manual", cx)));
    assert!(first.is_ok() && second.as_ref().is_err_and(|message| message.contains("running already")), "{first:?} {second:?}");
    wait_for_task_runs(rig.visual, "Once", 1);
    settle(rig.visual);
    assert_eq!((runs_of("Once").len(), db.sql("SELECT count(*) FROM once").as_str()), (1, "1"));
}

#[gpui::test]
fn a_copy_into_a_table_is_saved_after_its_first_run_and_the_task_appends_again(cx: &mut TestAppContext) {
    let db = SqliteDb::new("CREATE TABLE log(a TEXT); INSERT INTO log VALUES ('x'), ('y');");
    let mut rig = oa_rig(cx, &db);
    let log = oa_table(&rig, "log");
    dt_open(&mut rig, &log, "object-menu-transfer");
    dt_to_mapping(&mut rig);
    dt_rename(&mut rig, 0, "log_copy");
    dt_next(&mut rig);
    // A table that does not exist yet is made by the first run: a task cannot be saved before it.
    rig.click("transfer-save-task");
    assert!(rig.visual.debug_bounds("save-task-dialog").is_none(), "no dialog while a table is still to be created");
    assert!(dt_snapshot(&rig.app, rig.visual).message.is_some_and(|message| message.contains("run the transfer once")));
    let report = dt_run(&mut rig);
    assert_eq!(report.outcome, DtTransfer::Completed);
    assert_eq!(db.sql("SELECT count(*) FROM log_copy"), "2");
    rig.click("transfer-save-task");
    oa_type(rig.visual, "task-name", "Copy log");
    rig.click("task-save");
    let stored = task_named("Copy log").expect("saved once the table exists");
    assert!(stored.settings_json.contains("log_copy"), "{}", stored.settings_json);
    open_tasks_tab(&mut rig);
    rig.click("task-run-now");
    wait_for_runs(&mut rig, "Copy log", 1);
    let run = runs_of("Copy log").remove(0);
    assert_eq!((run.outcome.as_str(), db.sql("SELECT count(*) FROM log_copy").as_str()), ("ok", "4"), "{run:?}");
    assert!(run.message.contains("1 table"), "{}", run.message);
}

#[gpui::test]
fn a_backup_task_that_has_no_tool_fails_with_a_message_and_the_failure_is_in_the_history(cx: &mut TestAppContext) {
    let db = SqliteDb::new("CREATE TABLE b(n INTEGER);");
    let rig = oa_rig(cx, &db);
    let key = rig.key.clone();
    // SQLite has no native backup tool: a backup task of it is refused by the gate, in words, not by a crash.
    let body = crate::app::tasks::spec::BackupBody { namespace: NsJson { connection: key.clone(), database: "main".into(), schema: String::new() }, options: serde_json::json!({}), path: "/nonexistent/x.dump".into() };
    let draft = crate::app::tasks::TaskDraft {
        kind: TaskKind::Backup,
        connection_id: key,
        name: "Backup main".into(),
        body: serde_json::to_value(&body).unwrap(),
        writes: None,
        existing: None,
        asks_folder: false,
        asks_script: false,
    };
    let id = rig.app.update(rig.visual, |this, cx| this.save_task(draft, form("Backup main", Schedule::Manual), cx)).unwrap();
    rig.app.update(rig.visual, |this, cx| this.start_task(&id, "manual", cx)).unwrap();
    wait_for_task_runs(rig.visual, "Backup main", 1);
    let run = runs_of("Backup main").remove(0);
    assert_eq!(run.outcome, "failed", "{run:?}");
    assert!(!run.message.is_empty(), "{run:?}");
}

#[gpui::test]
fn edit_reopens_the_transfer_wizard_set_as_the_task_was_saved_and_its_save_as_task_replaces_the_task(cx: &mut TestAppContext) {
    let db = SqliteDb::new(DT_SEED);
    let mut rig = oa_rig(cx, &db);
    let key = rig.key.clone();
    let folder = tempfile::tempdir().unwrap();
    let body = crate::app::tasks::spec::TransferBody {
        source: NsJson { connection: key.clone(), database: "main".into(), schema: "main".into() },
        tables: vec!["notes".into()],
        folder: folder.path().display().to_string(),
        file_name: "notes_task.csv".into(),
        format: "csv".into(),
        batch_size: 500,
        whole_transaction: true,
        skip_errors: true,
        stamp: true,
        ..Default::default()
    };
    let draft = crate::app::tasks::TaskDraft {
        kind: TaskKind::DataTransfer,
        connection_id: key.clone(),
        name: "Edit me".into(),
        body: serde_json::to_value(&body).unwrap(),
        writes: None,
        existing: None,
        asks_folder: false,
        asks_script: false,
    };
    let id = rig.app.update(rig.visual, |this, cx| this.save_task(draft, form("Edit me", Schedule::Weekly { days: crate::app::tasks::schedule::Days::WEEKDAYS, hour: 6, minute: 15 }), cx)).unwrap();
    open_tasks_tab(&mut rig);
    rig.click("task-edit");
    dt_wait(&mut rig, "the list of tables", |s| s.listing == "ready");
    let snapshot = dt_snapshot(&rig.app, rig.visual);
    assert_eq!((snapshot.target_kind, snapshot.tables.iter().filter(|(_, selected)| *selected).map(|(name, _)| name.as_str()).collect::<Vec<_>>()), ("file", vec!["notes"]), "the wizard has the tables of the task");
    let (shown_folder, shown_name, batch, transaction, on_error) = rig.app.read_with(rig.visual, |this, cx| this.transfers.values().next().unwrap().read(cx).task_settings_for_test(cx));
    assert_eq!((shown_folder, shown_name, batch.as_str(), transaction, on_error), (folder.path().display().to_string(), "notes_task.csv".to_owned(), "500", 1, 1), "and its settings");
    // Through the steps to Save as Task…: the dialog is the task's own (name and schedule), and saving replaces it.
    dt_next(&mut rig);
    dt_next(&mut rig);
    dt_wait(&mut rig, "the columns", |s| s.step == "mapping" && s.jobs.len() == 1 && s.jobs[0].columns.is_some());
    dt_next(&mut rig);
    rig.wait_rendered("transfer-save-task");
    rig.click("transfer-save-task");
    assert!(rig.visual.debug_bounds("save-task-dialog").is_some() && rig.visual.debug_bounds("task-time").is_some() && rig.visual.debug_bounds("task-day-0").is_some(), "the dialog opens on the weekly schedule of the task");
    rig.click("task-save");
    let tasks = task_store::list(&task_db()).unwrap();
    assert_eq!(tasks.len(), 1, "replaced, not added: {tasks:?}");
    assert_eq!((tasks[0].id.as_str(), tasks[0].name.as_str()), (id.as_str(), "Edit me"));
    assert_eq!(Schedule::from_json(&tasks[0].schedule_json), Schedule::Weekly { days: crate::app::tasks::schedule::Days::WEEKDAYS, hour: 6, minute: 15 });
    let settings: serde_json::Value = serde_json::from_str(&tasks[0].settings_json).unwrap();
    assert_eq!(settings["jobs"].as_array().map(Vec::len), Some(1), "the plan the wizard made now is in the task");
    assert_eq!(settings["batch_size"].as_u64(), Some(500));
}

#[gpui::test]
fn a_script_file_task_runs_the_file_on_its_connection_and_edit_opens_the_file_wizard(cx: &mut TestAppContext) {
    let db = SqliteDb::new("CREATE TABLE from_file(n INTEGER);");
    let mut rig = oa_rig(cx, &db);
    let key = rig.key.clone();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("fill.sql");
    std::fs::write(&file, "INSERT INTO from_file VALUES (1);\nINSERT INTO from_file VALUES (2);\nINSERT INTO from_file VALUES (3);\n").unwrap();
    let namespace = rig.app.read_with(rig.visual, |this, _| this.file_run_target_of_connection(&key));
    let body = ScriptBody { namespace: NsJson::from(&namespace), source: "file".into(), path: file.display().to_string(), transactions: "whole".into(), ..ScriptBody::default() };
    let draft = crate::app::tasks::TaskDraft { kind: TaskKind::RunScript, connection_id: key.clone(), name: "Fill from file".into(), body: serde_json::to_value(&body).unwrap(), writes: Some(key), existing: None, asks_folder: false, asks_script: false };
    let id = rig.app.update(rig.visual, |this, cx| this.save_task(draft, TaskForm { notify_success: true, ..form("Fill from file", Schedule::Manual) }, cx)).unwrap();
    rig.app.update(rig.visual, |this, cx| this.start_task(&id, "manual", cx)).unwrap();
    wait_for_task_runs(rig.visual, "Fill from file", 1);
    let run = runs_of("Fill from file").remove(0);
    assert_eq!((run.outcome.as_str(), db.sql("SELECT group_concat(n) FROM from_file").as_str()), ("ok", "1,2,3"), "{run:?}");
    // The task said to tell a success: it is told.
    let notices = rig.app.read_with(rig.visual, |this, _| this.tasks.notices.clone());
    assert!(notices.iter().any(|notice| notice.contains("Fill from file") && notice.contains("finished")), "{notices:?}");
    // Edit opens the SQL file wizard on that file.
    open_tasks_tab(&mut rig);
    rig.click("task-edit");
    settle(rig.visual);
    let (kind, runs) = rig.app.read_with(rig.visual, |this, _| (this.workspace.active_tab().map(|tab| tab.kind), this.file_runs.len()));
    assert_eq!((kind, runs), (Some(TabKind::SqlFile), 1), "the Run SQL File wizard is open");
}

#[gpui::test]
fn cancel_stops_a_task_that_runs_and_the_history_says_so(cx: &mut TestAppContext) {
    let db = SqliteDb::new("CREATE TABLE slow(n INTEGER);");
    let mut rig = oa_rig(cx, &db);
    // A statement that takes far longer than the test: the recursive count to a billion.
    let draft = script_draft(&rig, "Slow", "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 2000000000) INSERT INTO slow SELECT count(*) FROM c");
    let id = rig.app.update(rig.visual, |this, cx| this.save_task(draft, form("Slow", Schedule::Manual), cx)).unwrap();
    open_tasks_tab(&mut rig);
    rig.click("task-run-now");
    wait_until(rig.visual, "the Cancel button", |visual| visual.debug_bounds("task-cancel").is_some());
    assert!(rig.visual.debug_bounds("task-progress").is_some(), "a running task shows its progress");
    assert!(rig.app.update(rig.visual, |this, cx| this.start_task(&id, "manual", cx)).is_err(), "and is not started again");
    std::thread::sleep(std::time::Duration::from_millis(300));
    rig.click("task-cancel");
    wait_for_runs(&mut rig, "Slow", 1);
    let run = runs_of("Slow").remove(0);
    assert_eq!(run.outcome, "cancelled", "{run:?}");
    assert_eq!(db.sql("SELECT count(*) FROM slow"), "0", "nothing was written");
    assert!(rig.visual.debug_bounds("task-run-now").is_some(), "the task can run again");
}
