// Generate Test Data: the navigator's menu, the wizard tab, the review dialog and the REAL SQLite driver on a second
// session. The database is read back with rusqlite.
//
// * The live tests at the end are `#[ignore]`d (PostgreSQL and MySQL containers of their own).

use crate::app::mock_data::view::Snapshot as MockSnapshot;
use crate::mock_data::generators::Kind as MockKind;

const MEMBERS_SEED: &str = "CREATE TABLE team(id INTEGER PRIMARY KEY, name TEXT); \
     INSERT INTO team VALUES (1,'a'),(2,'b'),(3,'c'); \
     CREATE TABLE member(id INTEGER PRIMARY KEY, team_id INTEGER NOT NULL REFERENCES team(id), full_name TEXT NOT NULL, code TEXT UNIQUE NOT NULL, age INTEGER); \
     CREATE VIEW team_view AS SELECT * FROM team;";

fn md_snapshot(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> MockSnapshot {
    app.read_with(visual, |this, cx| this.mock_datas.values().next().expect("a test data tab is open").read(cx).snapshot())
}

fn md_wait(rig: &mut SqlRig<'_>, label: &'static str, ready: impl Fn(&MockSnapshot) -> bool) {
    let app = rig.app.clone();
    wait_until(rig.visual, label, |visual| ready(&md_snapshot(&app, visual)));
    settle(rig.visual);
}

/// Generate Test Data on the navigator row `id`, then waits for the columns.
fn md_open(rig: &mut SqlRig<'_>, id: &NavigatorNodeId) {
    oa_menu(rig, id, "object-menu-generate-data");
    md_wait(rig, "the columns to be read", |snapshot| snapshot.ready || snapshot.failed.is_some());
    assert!(md_snapshot(&rig.app, rig.visual).ready, "{:?}", md_snapshot(&rig.app, rig.visual).failed);
}

fn md_kind(rig: &mut SqlRig<'_>, column: &str) -> MockKind {
    md_snapshot(&rig.app, rig.visual).columns.into_iter().find(|(name, _)| name == column).unwrap_or_else(|| panic!("column {column}")).1
}

fn md_tab(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> u64 {
    app.read_with(visual, |this, _| this.workspace.tabs().iter().find(|tab| tab.kind == TabKind::MockData).expect("a test data tab").id)
}

/// `(rows, text of the cell)` of the preview grid.
fn md_preview(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, row: usize, column: usize) -> (usize, String) {
    let tab = md_tab(app, visual);
    app.read_with(visual, |this, _| {
        let grid = &this.workspace.runtime(tab).unwrap().grid;
        (grid.row_count(), grid.cell_text(crate::grid::CellPosition { row, column }).map(|text| text.to_string()).unwrap_or_default())
    })
}

/// Whether the context menu of the navigator row `id` offers Generate Test Data.
fn md_menu_has_entry(rig: &mut SqlRig<'_>, id: &NavigatorNodeId) -> bool {
    settle(rig.visual);
    let index = rig.app.read_with(rig.visual, |this, _| this.navigator.visible_index(id)).unwrap_or_else(|| panic!("{id:?} is a visible row"));
    right_click_row(rig.visual, index);
    settle(rig.visual);
    let found = rig.visual.debug_bounds("object-menu-generate-data").is_some();
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    found
}

/// The position of `name` among the columns the preview shows (the generated ones).
fn md_preview_column(rig: &mut SqlRig<'_>, name: &str) -> usize {
    let snapshot = md_snapshot(&rig.app, rig.visual);
    snapshot.columns.iter().filter(|(_, kind)| !kind.omitted()).position(|(column, _)| column == name).expect("a generated column")
}

/// Opens the select drawn at `selector` and moves `steps` rows (positive: down) before choosing.
fn md_choose(rig: &mut SqlRig<'_>, selector: &'static str, steps: i32) {
    rig.click(selector);
    let key = if steps >= 0 { "down" } else { "up" };
    for _ in 0..steps.unsigned_abs() {
        rig.visual.simulate_keystrokes(key);
    }
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
}

/// Next, to the settings; types the row count and the batch; Next, to the run step.
fn md_to_run(rig: &mut SqlRig<'_>, rows: &str, batch: &str) {
    rig.click("mock-next");
    assert_eq!(md_snapshot(&rig.app, rig.visual).step, "settings");
    oa_type(rig.visual, "mock-count", rows);
    oa_type(rig.visual, "mock-batch", batch);
    rig.click("mock-next");
    assert_eq!(md_snapshot(&rig.app, rig.visual).step, "run");
}

/// Review SQL, then OK in the dialog, then waits for the report.
fn md_run(rig: &mut SqlRig<'_>) -> crate::app::data_import::run::Report {
    rig.click("mock-review");
    assert!(rig.visual.debug_bounds("mock-review-sql").is_some(), "the review shows the INSERT: {:?}", md_snapshot(&rig.app, rig.visual).message);
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
    md_wait(rig, "the run to end", |snapshot| snapshot.report.is_some() || snapshot.message.is_some());
    let snapshot = md_snapshot(&rig.app, rig.visual);
    snapshot.report.unwrap_or_else(|| panic!("the run did not start: {:?}", snapshot.message))
}

#[gpui::test]
fn the_wizard_fills_a_table_with_rows_that_respect_the_keys(cx: &mut TestAppContext) {
    let db = SqliteDb::new(MEMBERS_SEED);
    let mut rig = oa_rig(cx, &db);
    let member = oa_table(&rig, "member");
    md_open(&mut rig, &member);
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.workspace.active_tab().unwrap().title.clone()), "Test data: member");

    // The generators the columns start with, from their types, names and keys.
    assert_eq!(md_kind(&mut rig, "team_id"), MockKind::Reference);
    assert_eq!(md_kind(&mut rig, "full_name"), MockKind::FullName);
    assert!(matches!(md_kind(&mut rig, "code"), MockKind::Uuid | MockKind::Pattern), "a unique text column");
    assert!(matches!(md_kind(&mut rig, "id"), MockKind::Skip | MockKind::Sequence));
    for selector in ["mock-columns-panel", "mock-gen-0", "mock-params-0", "mock-nulls-0", "mock-preview", "mock-next"] {
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector}");
    }
    let column = md_preview_column(&mut rig, "full_name");
    let (rows, first) = md_preview(&rig.app, rig.visual, 0, column);
    assert_eq!(rows, 20, "the preview is twenty rows of the app's grid");
    assert!(first.contains(' '), "a full name has two words: {first}");

    // Changing a generator makes the preview again: Last name (one word) is one row up in the list.
    md_choose(&mut rig, "mock-gen-2", -1);
    assert_eq!(md_kind(&mut rig, "full_name"), MockKind::LastName);
    let (rows, changed) = md_preview(&rig.app, rig.visual, 0, column);
    assert_eq!(rows, 20);
    assert!(!changed.contains(' ') && !changed.is_empty(), "{changed}");

    // Settings, then the run step: 500 rows in batches of 200; the review shows the INSERT and runs it.
    md_to_run(&mut rig, "500", "200");
    for selector in ["mock-run-summary", "mock-review"] {
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector}");
    }
    let report = md_run(&mut rig);
    assert_eq!((report.outcome.clone(), report.inserted), (crate::app::data_import::run::Outcome::Completed, 500), "{report:?}");
    assert_eq!(db.sql("SELECT count(*) FROM member"), "500");
    assert_eq!(db.sql("SELECT count(*) FROM member WHERE team_id NOT IN (SELECT id FROM team)"), "0", "every row points at a team");
    assert_eq!(db.sql("SELECT count(DISTINCT team_id) FROM member"), "3");
    assert_eq!(db.sql("SELECT count(DISTINCT code) FROM member"), "500", "unique column");
    assert_eq!(db.sql("SELECT count(*) FROM member WHERE full_name LIKE '% %'"), "0", "the chosen generator is the one used");
    for selector in ["mock-summary", "mock-headline", "mock-stats", "mock-again", "mock-close"] {
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector}");
    }
}

#[gpui::test]
fn the_same_seed_makes_the_same_rows_twice(cx: &mut TestAppContext) {
    let db = SqliteDb::new("CREATE TABLE a(n INTEGER, name TEXT, mail TEXT); CREATE TABLE b(n INTEGER, name TEXT, mail TEXT);");
    let mut rig = oa_rig(cx, &db);
    for table in ["a", "b"] {
        let id = oa_table(&rig, table);
        md_open(&mut rig, &id);
        rig.click("mock-next");
        oa_type(rig.visual, "mock-count", "50");
        oa_type(rig.visual, "mock-seed", "1234");
        rig.click("mock-next");
        let report = md_run(&mut rig);
        assert_eq!(report.inserted, 50);
        rig.click("mock-close");
        settle(rig.visual);
    }
    // The streams are by column name: the same names and seed, the same rows.
    assert_eq!(db.sql("SELECT group_concat(n || name || mail) FROM a"), db.sql("SELECT group_concat(n || name || mail) FROM b"));
}

#[gpui::test]
fn an_empty_parent_is_said_before_anything_runs(cx: &mut TestAppContext) {
    let db = SqliteDb::new("CREATE TABLE team(id INTEGER PRIMARY KEY); CREATE TABLE member(id INTEGER PRIMARY KEY, team_id INTEGER NOT NULL REFERENCES team(id));");
    let mut rig = oa_rig(cx, &db);
    let member = oa_table(&rig, "member");
    md_open(&mut rig, &member);
    let snapshot = md_snapshot(&rig.app, rig.visual);
    assert!(snapshot.message.as_deref().is_some_and(|message| message.contains("Generate rows in team first")), "{:?}", snapshot.message);
    assert!(snapshot.notes.iter().any(|note| note.contains("team has no rows")), "{:?}", snapshot.notes);
}

#[gpui::test]
fn cancel_in_one_transaction_leaves_no_rows(cx: &mut TestAppContext) {
    let db = SqliteDb::new("CREATE TABLE big(id INTEGER PRIMARY KEY, v TEXT);");
    let mut rig = oa_rig(cx, &db);
    let big = oa_table(&rig, "big");
    md_open(&mut rig, &big);
    // One row per batch: slow enough to cancel in the middle.
    md_to_run(&mut rig, "300000", "1");
    rig.click("mock-review");
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
    md_wait(&mut rig, "some rows to go in", |snapshot| snapshot.progress.is_some_and(|progress| progress.inserted > 50));
    assert!(rig.visual.debug_bounds("mock-progress").is_some() && rig.visual.debug_bounds("mock-cancel").is_some());
    rig.click("mock-cancel");
    md_wait(&mut rig, "the cancelled run to end", |snapshot| snapshot.report.is_some());
    let report = md_snapshot(&rig.app, rig.visual).report.unwrap();
    assert_eq!(report.outcome, crate::app::data_import::run::Outcome::Cancelled);
    assert_eq!(report.inserted, 0);
    assert!(report.rolled_back > 50, "{}", report.rolled_back);
    assert_eq!(db.sql("SELECT count(*) FROM big"), "0", "one transaction: nothing stays");
}

#[gpui::test]
fn a_connection_made_production_after_the_tab_opened_still_asks_for_the_name(cx: &mut TestAppContext) {
    use crate::settings::connection::PRODUCTION;
    let db = SqliteDb::new(MEMBERS_SEED);
    let mut rig = oa_rig(cx, &db);
    let key = rig.key.clone();
    let team = oa_table(&rig, "team");
    md_open(&mut rig, &team);
    assert!(rig.visual.debug_bounds("mock-banner").is_none(), "not Production yet");
    md_to_run(&mut rig, "10", "10");
    give_profile(&rig.app, rig.visual, &key, typed(PRODUCTION));
    rig.click("mock-review");
    assert!(rig.visual.debug_bounds("mock-review-sql").is_none(), "no review before the name is typed");
    assert!(md_snapshot(&rig.app, rig.visual).message.is_some_and(|message| message.contains("Type the table's name")));
}

#[gpui::test]
fn closing_the_tab_under_a_running_load_stops_it(cx: &mut TestAppContext) {
    let db = SqliteDb::new("CREATE TABLE big(id INTEGER PRIMARY KEY, v TEXT);");
    let mut rig = oa_rig(cx, &db);
    let big = oa_table(&rig, "big");
    md_open(&mut rig, &big);
    rig.click("mock-next");
    // Every batch commits by itself and holds one row: the count grows while the run goes.
    md_choose(&mut rig, "mock-transaction", -1);
    oa_type(rig.visual, "mock-count", "300000");
    oa_type(rig.visual, "mock-batch", "1");
    rig.click("mock-next");
    rig.click("mock-review");
    // The load holds after 10 rows have gone in until it is cancelled: closing the tab is then the only thing that can
    // stop it, and the rows are not a matter of how fast the box commits.
    crate::app::data_import::run::Hold::next_run_at(10);
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
    md_wait(&mut rig, "some rows to go in", |snapshot| snapshot.progress.is_some_and(|progress| progress.inserted >= 10));
    let (handle, open) = (rig.handle.clone(), rig.handle.active_session_count());
    // What the Discard dialog does: the tab goes, the wizard with it.
    let tab = md_tab(&rig.app, rig.visual);
    rig.app.update(rig.visual, |this, cx| this.close_tab(tab, cx));
    settle(rig.visual);
    // The run's session closes when its worker ends; nothing writes after that, and the table is read only then (two
    // SQLite libraries in this process must not open one file while a driver writes it).
    wait_until(rig.visual, "the run to stop after its tab closed", |_| handle.active_session_count() < open);
    assert_eq!(db.sql("SELECT count(*) FROM big"), "10", "the run kept the rows that were in and wrote no more");
}

#[gpui::test]
fn a_production_connection_asks_for_the_tables_name_and_a_read_only_one_has_no_entry(cx: &mut TestAppContext) {
    use crate::settings::connection::PRODUCTION;
    let db = SqliteDb::new(MEMBERS_SEED);
    let mut rig = oa_rig(cx, &db);
    let key = rig.key.clone();
    let team = oa_table(&rig, "team");

    // Views have no such entry; a table does.
    let team_view = oa_table(&rig, "team_view");
    assert!(!md_menu_has_entry(&mut rig, &team_view), "a view has no test data");
    assert!(md_menu_has_entry(&mut rig, &team));

    // Read-only: no entry at all.
    publish_types(&rig.app, rig.visual, true);
    give_profile(&rig.app, rig.visual, &key, typed(PRODUCTION));
    assert!(!md_menu_has_entry(&mut rig, &team), "a read-only connection has no entry");

    // Production, writable: the banner, and Review SQL wants the name.
    publish_types(&rig.app, rig.visual, false);
    md_open(&mut rig, &team);
    assert!(rig.visual.debug_bounds("mock-banner").is_some(), "a red banner on Production");
    md_to_run(&mut rig, "10", "10");
    assert!(rig.visual.debug_bounds("mock-typed-name").is_some());
    rig.click("mock-review");
    assert!(rig.visual.debug_bounds("mock-review-sql").is_none(), "no review before the name is typed");
    assert!(md_snapshot(&rig.app, rig.visual).message.is_some_and(|message| message.contains("Type the table's name")));
    oa_type(rig.visual, "mock-typed-name", "tea");
    rig.click("mock-review");
    assert!(rig.visual.debug_bounds("mock-review-sql").is_none(), "a wrong name does not do");
    oa_type(rig.visual, "mock-typed-name", "team");
    let before = db.sql("SELECT count(*) FROM team");
    let report = md_run(&mut rig);
    assert_eq!(report.inserted, 10);
    assert_eq!(db.sql("SELECT count(*) FROM team").parse::<u64>().unwrap(), before.parse::<u64>().unwrap() + 10);
}

// ---- live servers (ignored: PostgreSQL and MySQL containers of their own) ----------------------------------------

/// Generates `rows` rows into `child` through the wizard (the unique email is its own generator) and checks the keys.
fn md_live(cx: &mut TestAppContext, kind: ConnectionKind, driver: (&'static str, &'static str), env: &str) {
    let Ok(uri) = std::env::var(env) else {
        eprintln!("skipped: set {env} to a container URI");
        return;
    };
    let postgres = kind == ConnectionKind::Postgres;
    let database = uri.rsplit('/').next().unwrap().split('?').next().unwrap().to_string();
    let schema = if postgres { "public".to_owned() } else { database.clone() };
    let suffix = uuid::Uuid::new_v4().to_simple().to_string()[..8].to_owned();
    let (parent, child, mood) = (format!("md_parent_{suffix}"), format!("md_child_{suffix}"), format!("md_mood_{suffix}"));
    let mut rig = nav_rig(cx, kind, driver, &uri);
    let key = rig.key.clone();
    let q = |name: &str| if postgres { format!("public.{name}") } else { format!("{database}.{name}") };
    let mut cleanup = vec![format!("DROP TABLE IF EXISTS {}", q(&child)), format!("DROP TABLE IF EXISTS {}", q(&parent))];
    if postgres {
        cleanup.push(format!("DROP TYPE IF EXISTS {}", q(&mood)));
    }
    let _cleanup = OaCleanup(rig.session.clone(), cleanup.clone());
    // The parent first (identity column, 20 rows), then the child with an enum, a foreign key and a unique email.
    let (id_column, mood_type) = if postgres { ("id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY", mood.clone()) } else { ("id int AUTO_INCREMENT PRIMARY KEY", "enum('calm','happy','angry')".to_owned()) };
    if postgres {
        run_confirmed(&mut rig, &format!("CREATE TYPE {} AS ENUM ('calm', 'happy', 'angry')", q(&mood)));
    }
    run_confirmed(&mut rig, &format!("CREATE TABLE {} ({id_column}, name varchar(40))", q(&parent)));
    let values = (1..=20).map(|n| format!("('p{n}')")).collect::<Vec<_>>().join(", ");
    run_confirmed(&mut rig, &format!("INSERT INTO {} (name) VALUES {values}", q(&parent)));
    let created = format!(
        "CREATE TABLE {} (id bigint {} PRIMARY KEY, parent_id int NOT NULL, mood {mood_type} NOT NULL, email varchar(80) NOT NULL UNIQUE, born date, amount numeric(8,2), flag boolean, small smallint, note varchar(12), CONSTRAINT fk_{suffix} FOREIGN KEY (parent_id) REFERENCES {}(id))",
        q(&child),
        if postgres { "GENERATED ALWAYS AS IDENTITY" } else { "AUTO_INCREMENT" },
        q(&parent)
    );
    run_confirmed(&mut rig, &created);
    let parents = oa_scalar(&mut rig, &format!("SELECT count(*) FROM {}", q(&parent)));
    let origin = crate::app::structure_edit::apply::TableOrigin { connection: key.clone(), database: database.clone(), schema: schema.clone(), object: child.clone() };
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| this.open_mock_data(origin, window, cx)));
    settle(rig.visual);
    md_wait(&mut rig, "the columns", |snapshot| snapshot.ready || snapshot.failed.is_some());
    let snapshot = md_snapshot(&rig.app, rig.visual);
    assert!(snapshot.ready, "{:?}", snapshot.failed);
    assert_eq!(md_kind(&mut rig, "parent_id"), MockKind::Reference);
    assert_eq!(md_kind(&mut rig, "mood"), MockKind::Enum, "the enum labels were read");
    assert_eq!(md_kind(&mut rig, "email"), MockKind::Email);
    assert_eq!(md_kind(&mut rig, "id"), MockKind::Skip, "an identity column is left to the server");
    assert!(snapshot.message.is_none(), "{:?}", snapshot.message);
    md_to_run(&mut rig, "3000", "500");
    let report = md_run(&mut rig);
    assert_eq!((report.outcome.clone(), report.inserted), (crate::app::data_import::run::Outcome::Completed, 3000), "{report:?}");
    let c = q(&child);
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM {c}")), "3000");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM {c} c LEFT JOIN {} p ON p.id = c.parent_id WHERE p.id IS NULL", q(&parent))), "0", "every row has a parent");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(DISTINCT parent_id) FROM {c}")), parents, "all the parents are used");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(DISTINCT email) FROM {c}")), "3000", "unique emails");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(DISTINCT mood) FROM {c}")), "3", "every enum label is drawn");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM {c} WHERE char_length(note) > 12")), "0", "varchar(12) is respected");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM {c} WHERE small < 0 OR small > 32767")), "0");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_PG_URI (a PostgreSQL container of its own)"]
fn live_postgres_test_data(cx: &mut TestAppContext) {
    md_live(cx, ConnectionKind::Postgres, ("dbengine-postgres", "abi-v2"), "TABLEX_TEST_PG_URI");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MYSQL_URI (a MySQL container of its own)"]
fn live_mysql_test_data(cx: &mut TestAppContext) {
    md_live(cx, ConnectionKind::Mysql, ("dbengine-mysql", "abi-v2"), "TABLEX_TEST_MYSQL_URI");
}

// ---- a MongoDB collection (the scenario fixture; the sample of its documents is injected) -------------------------

/// A collection whose sample has an ObjectId `_id`, text, a number most documents have, a nested document and a date.
struct MdMongo;

impl crate::app::data_dictionary::MongoSource for MdMongo {
    fn collections(&mut self) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }

    fn validator(&mut self, _: &str) -> Result<Option<String>, String> {
        Ok(None)
    }

    fn sample(&mut self, _: &str, size: u32, _: &std::sync::atomic::AtomicBool) -> Result<crate::mongo_sample::Sample, String> {
        use crate::mongo_sample::SampledField;
        let field = |path: &str, types: &[&'static str], percent: u8| SampledField { path: path.into(), types: types.to_vec(), percent };
        Ok(crate::mongo_sample::Sample {
            documents: size as usize,
            fields: vec![field("_id", &["objectId"], 100), field("email", &["string"], 100), field("qty", &["int"], 80), field("address", &["object"], 100), field("address.city", &["string"], 100), field("joined", &["date"], 100)],
        })
    }

    fn indexes(&mut self, _: &str) -> Result<Vec<crate::mongo_admin::MongoIndexInfo>, String> {
        Ok(Vec::new())
    }
}

fn mdm_app(cx: &mut TestAppContext) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext) {
    let (app, visual) = mongo_admin_app(cx);
    app.update(visual, |this, _| this.data_dictionary_mongo_injected = Some(std::sync::Arc::new(|| -> Box<dyn crate::app::data_dictionary::MongoSource> { Box::new(MdMongo) }) as std::sync::Arc<crate::app::data_dictionary::InjectedMongo>));
    (app, visual)
}

fn mdm_wait_ready(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> MockSnapshot {
    let app_for_wait = app.clone();
    wait_until(visual, "the sample to be read", |visual| {
        let snapshot = md_snapshot(&app_for_wait, visual);
        snapshot.ready || snapshot.failed.is_some()
    });
    settle(visual);
    md_snapshot(app, visual)
}

#[gpui::test]
fn a_mongodb_collection_is_filled_with_documents_shaped_like_its_sample(cx: &mut TestAppContext) {
    let (app, visual) = mdm_app(cx);
    right_click_label(&app, visual, "fixture_collection_00");
    click_debug_button(visual, "mongo-menu-generate-data");
    let snapshot = mdm_wait_ready(&app, visual);
    assert!(snapshot.ready, "{:?}", snapshot.failed);
    assert_eq!(app.read_with(visual, |this, _| this.workspace.active_tab().unwrap().title.clone()), "Test data: fixture_collection_00");

    // The top-level fields, each with the generator its kind and name suggest; the nested field is not a column of its own.
    let kinds: Vec<(String, MockKind)> = snapshot.columns.clone();
    let names: Vec<&str> = kinds.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["_id", "email", "qty", "address", "joined"]);
    let kind_of = |name: &str| kinds.iter().find(|(column, _)| column == name).unwrap().1;
    assert_eq!((kind_of("_id"), kind_of("email"), kind_of("qty"), kind_of("address"), kind_of("joined")), (MockKind::Skip, MockKind::Email, MockKind::Integer, MockKind::Json, MockKind::DateTime));
    assert!(snapshot.message.is_none(), "{:?}", snapshot.message);
    for selector in ["mock-columns-panel", "mock-gen-1", "mock-preview", "mock-next"] {
        assert!(visual.debug_bounds(selector).is_some(), "{selector}");
    }

    // The preview is twenty rows of the app's grid; `_id` is the writer's, so it is not in it.
    let email = snapshot.columns.iter().filter(|(_, kind)| !kind.omitted()).position(|(name, _)| name == "email").unwrap();
    let (rows, first) = md_preview(&app, visual, 0, email);
    assert_eq!((rows, first.contains('@')), (20, true), "{first}");

    // A generator changed through its Select: Full name is one row above Email, and the preview is made again.
    oa_click(visual, "mock-gen-1");
    visual.simulate_keystrokes("up enter");
    settle(visual);
    assert_eq!(md_snapshot(&app, visual).columns.iter().find(|(name, _)| name == "email").unwrap().1, MockKind::FullName);
    let (rows, changed) = md_preview(&app, visual, 0, email);
    assert!(rows == 20 && !changed.contains('@') && changed.contains(' '), "{changed}");

    // A collection has no transactions: the settings say so.
    assert!(md_snapshot(&app, visual).per_batch_only);
    oa_click(visual, "mock-next");
    assert_eq!(md_snapshot(&app, visual).step, "settings");
    assert!(visual.debug_bounds("mock-transaction-note").is_some());
    oa_type(visual, "mock-count", "50");
    oa_click(visual, "mock-next");
    assert_eq!(md_snapshot(&app, visual).step, "run");
    assert!(visual.debug_bounds("mock-run-summary").is_some());

    // The review lists the documents of the first batch (nothing runs from here in the fixture).
    oa_click(visual, "mock-review");
    assert!(visual.debug_bounds("mock-review-sql").is_some(), "{:?}", md_snapshot(&app, visual).message);
    visual.simulate_keystrokes("escape");
    settle(visual);
    assert!(md_snapshot(&app, visual).report.is_none());
}

#[gpui::test]
fn a_mongodb_collection_asks_for_its_name_on_production_and_a_read_only_one_has_no_entry(cx: &mut TestAppContext) {
    use crate::settings::connection::PRODUCTION;
    let (app, visual) = mdm_app(cx);
    let key = crate::ui_fixture::MONGO_ID;

    // Read-only: no entry in the menu.
    publish_types(&app, visual, true);
    give_profile(&app, visual, key, typed(PRODUCTION));
    right_click_label(&app, visual, "fixture_collection_00");
    assert!(visual.debug_bounds("mongo-menu-new-query").is_some(), "the menu is open");
    assert!(visual.debug_bounds("mongo-menu-generate-data").is_none(), "a read-only connection has no test data");
    visual.simulate_keystrokes("escape");
    settle(visual);

    // Production, writable: the banner, and the review wants the collection's name.
    publish_types(&app, visual, false);
    right_click_label(&app, visual, "fixture_collection_00");
    click_debug_button(visual, "mongo-menu-generate-data");
    assert!(mdm_wait_ready(&app, visual).ready);
    assert!(visual.debug_bounds("mock-banner").is_some(), "a red banner on Production");
    oa_click(visual, "mock-next");
    oa_click(visual, "mock-next");
    assert!(visual.debug_bounds("mock-typed-name").is_some());
    oa_click(visual, "mock-review");
    assert!(visual.debug_bounds("mock-review-sql").is_none(), "no review before the name is typed");
    assert!(md_snapshot(&app, visual).message.is_some_and(|message| message.contains("Type the table's name")));
    oa_type(visual, "mock-typed-name", "fixture_collection_0");
    oa_click(visual, "mock-review");
    assert!(visual.debug_bounds("mock-review-sql").is_none(), "a wrong name does not do");
    oa_type(visual, "mock-typed-name", "fixture_collection_00");
    oa_click(visual, "mock-review");
    assert!(visual.debug_bounds("mock-review-sql").is_some());
    visual.simulate_keystrokes("escape");
}

#[gpui::test]
fn the_palette_generates_test_data_for_the_selected_mongodb_collection(cx: &mut TestAppContext) {
    let (app, visual) = mdm_app(cx);
    right_click_label(&app, visual, "fixture_collection_00");
    visual.simulate_keystrokes("escape");
    settle(visual);
    visual.update(|window, cx| app.update(cx, |this, cx| this.open_mock_data_from_context(window, cx)));
    assert!(mdm_wait_ready(&app, visual).ready);
    assert_eq!(app.read_with(visual, |this, _| this.workspace.active_tab().unwrap().title.clone()), "Test data: fixture_collection_00");
}

// ---- live: SQL Server and ClickHouse (ignored: containers of their own) ---------------------------------------------

/// SQL Server (identity, a foreign key, a unique email, one transaction) and ClickHouse (no keys, a batch is committed by itself):
/// the wizard fills a child table with 3000 rows and the server's own view of them is checked.
fn md_live_engine(cx: &mut TestAppContext, kind: ConnectionKind, driver: (&'static str, &'static str), env: &str) {
    let Ok(uri) = std::env::var(env) else {
        eprintln!("skipped: set {env} to a container URI");
        return;
    };
    let mssql = kind == ConnectionKind::Mssql;
    let database = uri.rsplit('/').next().unwrap().split('?').next().unwrap().to_string();
    let schema = if mssql { "dbo".to_owned() } else { database.clone() };
    let suffix = uuid::Uuid::new_v4().to_simple().to_string()[..8].to_owned();
    let (parent, child) = (format!("md_parent_{suffix}"), format!("md_child_{suffix}"));
    let mut rig = nav_rig(cx, kind, driver, &uri);
    let key = rig.key.clone();
    let q = |name: &str| if mssql { format!("dbo.{name}") } else { format!("{database}.{name}") };
    let _cleanup = OaCleanup(rig.session.clone(), vec![format!("DROP TABLE IF EXISTS {}", q(&child)), format!("DROP TABLE IF EXISTS {}", q(&parent))]);
    let values = (1..=20).map(|n| format!("('p{n}')")).collect::<Vec<_>>().join(", ");
    if mssql {
        run_confirmed(&mut rig, &format!("CREATE TABLE {} (id int IDENTITY(1,1) PRIMARY KEY, name varchar(40))", q(&parent)));
        run_confirmed(&mut rig, &format!("INSERT INTO {} (name) VALUES {values}", q(&parent)));
        run_confirmed(
            &mut rig,
            &format!(
                "CREATE TABLE {} (id bigint IDENTITY(1,1) PRIMARY KEY, parent_id int NOT NULL, email varchar(80) NOT NULL UNIQUE, born date, amount decimal(8,2), flag bit, small smallint, note varchar(12), CONSTRAINT fk_{suffix} FOREIGN KEY (parent_id) REFERENCES {}(id))",
                q(&child),
                q(&parent)
            ),
        );
    } else {
        run_confirmed(&mut rig, &format!("CREATE TABLE {} (id UInt32, name String) ENGINE = MergeTree ORDER BY id", q(&parent)));
        run_confirmed(&mut rig, &format!("INSERT INTO {} (id, name) VALUES {}", q(&parent), (1..=20).map(|n| format!("({n}, 'p{n}')")).collect::<Vec<_>>().join(", ")));
        run_confirmed(
            &mut rig,
            &format!(
                "CREATE TABLE {} (id UInt64, parent_id UInt32, mood Enum8('calm' = 1, 'happy' = 2, 'angry' = 3), email String, born Date, stamp DateTime, amount Decimal(8,2), flag Bool, small Int16, note Nullable(String)) ENGINE = MergeTree ORDER BY id",
                q(&child)
            ),
        );
    }
    let origin = crate::app::structure_edit::apply::TableOrigin { connection: key.clone(), database: database.clone(), schema: schema.clone(), object: child.clone() };
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| this.open_mock_data(origin, window, cx)));
    settle(rig.visual);
    md_wait(&mut rig, "the columns", |snapshot| snapshot.ready || snapshot.failed.is_some());
    let snapshot = md_snapshot(&rig.app, rig.visual);
    assert!(snapshot.ready, "{:?}", snapshot.failed);
    assert_eq!(md_kind(&mut rig, "email"), MockKind::Email);
    if mssql {
        assert_eq!(md_kind(&mut rig, "parent_id"), MockKind::Reference);
        assert_eq!(md_kind(&mut rig, "id"), MockKind::Skip, "an identity column is left to the server");
    } else {
        assert_eq!(md_kind(&mut rig, "mood"), MockKind::Enum, "the labels of the Enum8 are read from its type");
        assert!(snapshot.per_batch_only, "ClickHouse has no transactions: a batch commits by itself");
    }
    assert!(snapshot.message.is_none(), "{:?}", snapshot.message);
    md_to_run(&mut rig, "3000", "500");
    let report = md_run(&mut rig);
    assert_eq!((report.outcome.clone(), report.inserted), (crate::app::data_import::run::Outcome::Completed, 3000), "{report:?}");
    let c = q(&child);
    if mssql {
        assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM {c}")), "3000");
        assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM {c} c LEFT JOIN {} p ON p.id = c.parent_id WHERE p.id IS NULL", q(&parent))), "0", "every row has a parent");
        assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(DISTINCT parent_id) FROM {c}")), "20", "all the parents are used");
        assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(DISTINCT email) FROM {c}")), "3000", "unique emails");
        assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM {c} WHERE len(note) > 12")), "0", "varchar(12) is respected");
        assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(DISTINCT id) FROM {c}")), "3000", "the server numbered the identity column");
    } else {
        assert_eq!(oa_scalar(&mut rig, &format!("SELECT count() FROM {c}")), "3000");
        assert_eq!(oa_scalar(&mut rig, &format!("SELECT uniqExact(mood) FROM {c}")), "3", "every enum label is drawn");
        assert_eq!(oa_scalar(&mut rig, &format!("SELECT count() FROM {c} WHERE small < 0 OR small > 32767")), "0");
        assert_eq!(oa_scalar(&mut rig, &format!("SELECT count() FROM {c} WHERE born < '1970-01-02' OR born > today()")), "0", "dates are inside the last year");
        assert_eq!(oa_scalar(&mut rig, &format!("SELECT any(toTypeName(amount)) || any(toTypeName(flag)) FROM {c}")), "Decimal(8, 2)Bool");
    }
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MSSQL_URI (a SQL Server container of its own)"]
fn live_mssql_test_data(cx: &mut TestAppContext) {
    md_live_engine(cx, ConnectionKind::Mssql, ("dbengine-mssql", ""), "TABLEX_TEST_MSSQL_URI");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_CLICKHOUSE_URI (a ClickHouse container of its own)"]
fn live_clickhouse_test_data(cx: &mut TestAppContext) {
    md_live_engine(cx, ConnectionKind::Clickhouse, ("dbengine-clickhouse", ""), "TABLEX_TEST_CLICKHOUSE_URI");
}

// ---- live: MongoDB (ignored: a container of its own) -----------------------------------------------------------------

/// `n` of a reply, which is canonical Extended JSON.
fn mdl_int(value: &serde_json::Value) -> i64 {
    let text = value.get("$numberInt").or_else(|| value.get("$numberLong")).and_then(|text| text.as_str());
    value.as_i64().or_else(|| text.and_then(|text| text.parse().ok())).unwrap_or_else(|| panic!("not a number: {value}"))
}

/// The reply of one command on `database`, through the session's runner.
fn mdl_command(session: &std::sync::Arc<engine_driver_host::SharedDriverSession>, database: &str, command: serde_json::Value) -> serde_json::Value {
    let runner = session.query_runner().expect("runner");
    let request = serde_json::json!({ "operation_id": runner.operation_id().0, "database": database, "command": command, "read_only": false });
    let envelope: serde_json::Value = serde_json::from_str(&runner.mongo_command(&request.to_string()).expect("the command runs")).unwrap();
    assert_eq!(envelope["ok"], true, "{envelope}");
    envelope["value"]["reply"].clone()
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MONGO_URI (a MongoDB container of its own)"]
fn live_mongo_test_data(cx: &mut TestAppContext) {
    let Ok(uri) = std::env::var("TABLEX_TEST_MONGO_URI") else {
        eprintln!("skipped: set TABLEX_TEST_MONGO_URI to a container URI");
        return;
    };
    let mut rig = SqlRig::new(cx, ConnectionKind::Mongodb, ("dbengine-mongo", "abi-v2"), &uri);
    let key = rig.key.clone();
    let database = format!("tablex_mock_live_{}", std::process::id());
    let _cleanup = DropDatabase { session: rig.session.clone(), database: database.clone() };
    // 100 documents to learn from: every field but `note` is in all of them, `note` in half.
    for id in 0..100 {
        let mut document = serde_json::json!({
            "email": format!("seed{id}@example.com"),
            "qty": { "$numberInt": id.to_string() },
            "score": { "$numberDouble": "1.5" },
            "active": id % 2 == 0,
            "joined": { "$date": { "$numberLong": "1700000000000" } },
            "address": { "city": "Hue", "zip": "49000" },
            "tags": ["a", "b"],
        });
        if id % 2 == 0 {
            document["note"] = "hello".into();
        }
        let operation = rig.session.begin_operation().expect("operation");
        rig.session
            .mutate(&operation, engine_driver_api::MutationRequest { operation_id: operation.id(), kind: "insert".into(), database: Some(database.clone()), object: Some("people".into()), identity: serde_json::Value::Null, payload: document })
            .expect("seed a document");
    }
    let origin = crate::app::structure_edit::apply::TableOrigin { connection: key, database: database.clone(), schema: String::new(), object: "people".into() };
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| this.open_mock_data(origin, window, cx)));
    settle(rig.visual);
    md_wait(&mut rig, "the sample", |snapshot| snapshot.ready || snapshot.failed.is_some());
    let snapshot = md_snapshot(&rig.app, rig.visual);
    assert!(snapshot.ready, "{:?}", snapshot.failed);
    assert_eq!(md_kind(&mut rig, "_id"), MockKind::Skip, "the writer makes the ObjectIds");
    assert_eq!((md_kind(&mut rig, "email"), md_kind(&mut rig, "qty"), md_kind(&mut rig, "address")), (MockKind::Email, MockKind::Integer, MockKind::Json));
    md_to_run(&mut rig, "3000", "500");
    let report = md_run(&mut rig);
    assert_eq!((report.outcome.clone(), report.inserted), (crate::app::data_import::run::Outcome::Completed, 3000), "{report:?}");

    // The collection holds the 100 seeds and the 3000 new documents, and every field has the kind the sample found.
    let session = rig.session.clone();
    let counted = mdl_command(&session, &database, serde_json::json!({ "count": "people" }));
    assert_eq!(mdl_int(&counted["n"]), 3100);
    let kinds = |field: &str| serde_json::json!({ format!("f_{field}"): { "$addToSet": { "$type": format!("${field}") } } });
    let mut group = serde_json::Map::from_iter([("_id".to_owned(), serde_json::Value::Null)]);
    for field in ["_id", "email", "qty", "score", "active", "joined", "address", "tags", "note"] {
        group.extend(kinds(field).as_object().unwrap().clone());
    }
    let reply = mdl_command(&session, &database, serde_json::json!({ "aggregate": "people", "pipeline": [{ "$group": group }], "cursor": {} }));
    let found = &reply["cursor"]["firstBatch"][0];
    let types = |field: &str| {
        let mut names: Vec<String> = found[format!("f_{field}")].as_array().unwrap_or_else(|| panic!("{field} in {found}")).iter().map(|name| name.as_str().unwrap().to_owned()).collect();
        names.sort();
        names
    };
    for (field, kind) in [("_id", "objectId"), ("email", "string"), ("qty", "int"), ("score", "double"), ("active", "bool"), ("joined", "date"), ("address", "object"), ("tags", "array")] {
        assert_eq!(types(field), [kind], "{field}");
    }
    assert_eq!(types("note"), ["missing", "string"], "only the seeds lack a note");
    assert_eq!(mdl_int(&mdl_command(&session, &database, serde_json::json!({ "count": "people", "query": { "email": { "$regex": "@example\\." } } }))["n"]), 3100, "the emails use the reserved domains");
}
