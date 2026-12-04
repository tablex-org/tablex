// Connection presets (TiDB, YugabyteDB, CockroachDB, TimescaleDB, Dolt, Valkey, Dragonfly, KeyDB, FerretDB) against a live server of
// each. They reuse the generic live helpers of the driver they ride on (navigator, edit and
// Properties, Process List, the Redis and MongoDB tabs), with the connection marked as the preset
// so its quirks apply. Every test is `#[ignore]`d and needs its own URI:
//
//   TABLEX_TEST_TIDB_URI         mysql://root@127.0.0.1:4000/tablex
//   TABLEX_TEST_YUGABYTE_URI     postgresql://yugabyte:yugabyte@127.0.0.1:5433/tablex
//   TABLEX_TEST_COCKROACH_URI    postgresql://root@127.0.0.1:26257/tablex
//   TABLEX_TEST_TIMESCALE_URI    postgresql://postgres:<password>@127.0.0.1:5432/tablex
//   TABLEX_TEST_DOLT_URI         mysql://root@127.0.0.1:3306/tablex
//   TABLEX_TEST_VALKEY_URI       redis://127.0.0.1:6379
//   TABLEX_TEST_DRAGONFLY_URI    redis://127.0.0.1:6379
//   TABLEX_TEST_KEYDB_URI        redis://127.0.0.1:6379
//   TABLEX_TEST_FERRET_URI       mongodb://127.0.0.1:27017
//
// The databases (`tablex` on the SQL ones, `tablex_seed` with one collection on FerretDB) must exist. Run them with `--run-ignored only` and the
// exact test names; a container per preset is all they need.

use engine_connect::preset::{self, Preset};

thread_local! {
    static PRESET_UNDER_TEST: std::cell::Cell<Option<&'static Preset>> = const { std::cell::Cell::new(None) };
}

/// What the rigs of the generic live helpers put in their saved connection.
fn tested_preset() -> Option<&'static Preset> {
    PRESET_UNDER_TEST.get()
}

fn use_preset(id: &str) {
    PRESET_UNDER_TEST.set(Some(preset::by_id(id).expect("a known preset")));
}

const PG_DRIVER: (&str, &str) = ("dbengine-postgres", "abi-v2");
const MYSQL_DRIVER: (&str, &str) = ("dbengine-mysql", "abi-v2");

/// The tables of the Properties check; the child goes first when they are dropped.
const PRESET_PARENT: &str = "tablex_preset_parent";
const PRESET_CHILD: &str = "tablex_preset_child";

/// A table with a key, a foreign key and an index: open it, then Properties shows each of them and
/// the DDL view builds a `CREATE TABLE`. No error may reach the log.
fn live_preset_views(
    cx: &mut TestAppContext,
    id: &str,
    (kind, driver): (ConnectionKind, (&'static str, &'static str)),
    env: &str,
    schema: Option<&str>,
) {
    let Ok(uri) = std::env::var(env) else {
        eprintln!("skipped: set {env} to a dedicated test server URI");
        return;
    };
    use_preset(id);
    let database = uri.rsplit('/').next().unwrap().split('?').next().unwrap().to_string();
    let mut rig = SqlRig::new(cx, kind, driver, &uri);
    let _parent = DropScratchTable(rig.session.clone(), PRESET_PARENT);
    let _child = DropScratchTable(rig.session.clone(), PRESET_CHILD);
    for table in [PRESET_CHILD, PRESET_PARENT] {
        exec_confirmed(&rig.session, &format!("DROP TABLE IF EXISTS {table}"));
    }
    exec_confirmed(&rig.session, &format!("CREATE TABLE {PRESET_PARENT} (id integer PRIMARY KEY, name varchar(30))"));
    exec_confirmed(
        &rig.session,
        &format!(
            "CREATE TABLE {PRESET_CHILD} (id integer PRIMARY KEY, parent_id integer, note varchar(30), \
             CONSTRAINT tablex_preset_fk FOREIGN KEY (parent_id) REFERENCES {PRESET_PARENT} (id))"
        ),
    );
    exec_confirmed(&rig.session, &format!("CREATE INDEX tablex_preset_note_idx ON {PRESET_CHILD} (note)"));
    exec_confirmed(&rig.session, &format!("INSERT INTO {PRESET_PARENT} (id, name) VALUES (1, 'p')"));
    exec_confirmed(&rig.session, &format!("INSERT INTO {PRESET_CHILD} (id, parent_id, note) VALUES (1, 1, 'a'), (2, 1, 'b')"));
    rig.visual.simulate_resize(gpui::size(gpui::px(1400.0), gpui::px(850.0)));

    rig.open_table_in(&database, schema, PRESET_CHILD);
    assert_eq!(rig.rows(), 2);
    let (app, tab) = (rig.app.clone(), rig.tab);
    properties_open(rig.visual);
    wait_until(rig.visual, "the properties fetch", |visual| {
        app.read_with(visual, |this, _| this.workspace.runtime(tab).unwrap().columns_panel.props.status != LoadStatus::Loading)
    });
    settle(rig.visual);
    assert_eq!(properties_snapshot(&app, rig.visual).1, LoadStatus::Loaded);

    properties_click_tab(rig.visual, PropertiesTab::Keys);
    let (_, keys, ..) = properties_table(&app, rig.visual, PropertiesTab::Keys);
    assert!(keys.iter().any(|key| key[1] == "PK" && key[2].contains("id")), "{keys:?}");
    properties_click_tab(rig.visual, PropertiesTab::ForeignKeys);
    let (_, fks, ..) = properties_table(&app, rig.visual, PropertiesTab::ForeignKeys);
    assert!(fks.iter().any(|row| row.iter().any(|cell| cell.contains(PRESET_PARENT))), "{fks:?}");
    properties_click_tab(rig.visual, PropertiesTab::Indexes);
    let (_, indexes, ..) = properties_table(&app, rig.visual, PropertiesTab::Indexes);
    assert!(indexes.iter().any(|row| row[0] == "tablex_preset_note_idx"), "{indexes:?}");
    properties_click_tab(rig.visual, PropertiesTab::Ddl);
    app.read_with(rig.visual, |this, cx| {
        let editor = this.workspace.runtime(tab).unwrap().columns_panel.props.ddl.as_ref().expect("DDL editor");
        let text = editor.state.read(cx).value();
        assert!(text.contains("CREATE TABLE") && text.contains(PRESET_CHILD), "{text}");
    });
    assert!(rig.log().is_empty(), "{:?}", rig.log());
}

// ---- TiDB (MySQL driver) ------------------------------------------------------------------------

const TIDB: (ConnectionKind, (&str, &str)) = (ConnectionKind::Mysql, MYSQL_DRIVER);

#[gpui::test]
#[ignore = "needs TABLEX_TEST_TIDB_URI (a TiDB server)"]
fn live_tidb_navigator_and_create_database(cx: &mut TestAppContext) {
    use_preset("tidb");
    live_navigator_smoke(cx, TIDB.0, TIDB.1, "TABLEX_TEST_TIDB_URI");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_TIDB_URI (a TiDB server)"]
fn live_tidb_query_edit_and_properties(cx: &mut TestAppContext) {
    use_preset("tidb");
    live_edit_smoke(cx, TIDB.0, TIDB.1, "TABLEX_TEST_TIDB_URI", None);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_TIDB_URI (a TiDB server)"]
fn live_tidb_table_views_and_ddl(cx: &mut TestAppContext) {
    live_preset_views(cx, "tidb", TIDB, "TABLEX_TEST_TIDB_URI", None);
}

// ---- YugabyteDB (PostgreSQL driver) -------------------------------------------------------------

const YUGABYTE: (ConnectionKind, (&str, &str)) = (ConnectionKind::Postgres, PG_DRIVER);

#[gpui::test]
#[ignore = "needs TABLEX_TEST_YUGABYTE_URI (a YugabyteDB server)"]
fn live_yugabytedb_navigator_and_create_database(cx: &mut TestAppContext) {
    use_preset("yugabytedb");
    live_navigator_smoke(cx, YUGABYTE.0, YUGABYTE.1, "TABLEX_TEST_YUGABYTE_URI");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_YUGABYTE_URI (a YugabyteDB server)"]
fn live_yugabytedb_query_edit_and_properties(cx: &mut TestAppContext) {
    use_preset("yugabytedb");
    live_edit_smoke(cx, YUGABYTE.0, YUGABYTE.1, "TABLEX_TEST_YUGABYTE_URI", Some("public"));
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_YUGABYTE_URI (a YugabyteDB server)"]
fn live_yugabytedb_table_views_and_ddl(cx: &mut TestAppContext) {
    live_preset_views(cx, "yugabytedb", YUGABYTE, "TABLEX_TEST_YUGABYTE_URI", Some("public"));
}

// ---- CockroachDB (PostgreSQL driver) ------------------------------------------------------------

const COCKROACH: (ConnectionKind, (&str, &str)) = (ConnectionKind::Postgres, PG_DRIVER);

#[gpui::test]
#[ignore = "needs TABLEX_TEST_COCKROACH_URI (a CockroachDB server)"]
fn live_cockroachdb_navigator_and_create_database(cx: &mut TestAppContext) {
    use_preset("cockroachdb");
    live_navigator_smoke(cx, COCKROACH.0, COCKROACH.1, "TABLEX_TEST_COCKROACH_URI");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_COCKROACH_URI (a CockroachDB server)"]
fn live_cockroachdb_query_edit_and_properties(cx: &mut TestAppContext) {
    use_preset("cockroachdb");
    live_edit_smoke(cx, COCKROACH.0, COCKROACH.1, "TABLEX_TEST_COCKROACH_URI", Some("public"));
}

/// CockroachDB has no `pg_blocking_pids` or `pg_terminate_backend`: its Process List is not offered
/// (the quirk), and the connection menu has no entry for it.
#[gpui::test]
#[ignore = "needs TABLEX_TEST_COCKROACH_URI (a CockroachDB server)"]
fn live_cockroachdb_has_no_process_list(cx: &mut TestAppContext) {
    use_preset("cockroachdb");
    let Ok(uri) = std::env::var("TABLEX_TEST_COCKROACH_URI") else {
        eprintln!("skipped: set TABLEX_TEST_COCKROACH_URI to a dedicated CockroachDB URI");
        return;
    };
    let rig = nav_rig(cx, COCKROACH.0, COCKROACH.1, &uri);
    let key = rig.key.clone();
    rig.app.read_with(rig.visual, |this, _| {
        assert!(!this.process_list_supported(&key), "the preset turns the Process List off");
    });
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_COCKROACH_URI (a CockroachDB server)"]
fn live_cockroachdb_table_views_and_ddl(cx: &mut TestAppContext) {
    live_preset_views(cx, "cockroachdb", COCKROACH, "TABLEX_TEST_COCKROACH_URI", Some("public"));
}

// ---- The same three checks for the other SQL presets -----------------------------------------------

/// Navigator + Create Database, query + edit + Properties, and the Keys / Foreign Keys / Indexes / DDL views of a
/// preset on a PostgreSQL or MySQL driver; `$schema` is the schema its tables live in (`None` on MySQL).
/// A server that cannot pass them as they are (no foreign keys, bound `LIMIT`, a catalog without roles) is not a preset.
macro_rules! sql_preset_tests {
    ($id:literal, $env:literal, $reason:literal, $target:expr, $schema:expr, $nav:ident, $edit:ident, $views:ident) => {
        #[gpui::test]
        #[ignore = $reason]
        fn $nav(cx: &mut TestAppContext) {
            use_preset($id);
            live_navigator_smoke(cx, $target.0, $target.1, $env);
        }

        #[gpui::test]
        #[ignore = $reason]
        fn $edit(cx: &mut TestAppContext) {
            use_preset($id);
            live_edit_smoke(cx, $target.0, $target.1, $env, $schema);
        }

        #[gpui::test]
        #[ignore = $reason]
        fn $views(cx: &mut TestAppContext) {
            live_preset_views(cx, $id, $target, $env, $schema);
        }
    };
}

const PG_TARGET: (ConnectionKind, (&str, &str)) = (ConnectionKind::Postgres, PG_DRIVER);
const MYSQL_TARGET: (ConnectionKind, (&str, &str)) = (ConnectionKind::Mysql, MYSQL_DRIVER);

sql_preset_tests!("timescaledb", "TABLEX_TEST_TIMESCALE_URI", "needs TABLEX_TEST_TIMESCALE_URI (a TimescaleDB server)", PG_TARGET, Some("public"), live_timescaledb_navigator_and_create_database, live_timescaledb_query_edit_and_properties, live_timescaledb_table_views_and_ddl);
sql_preset_tests!("dolt", "TABLEX_TEST_DOLT_URI", "needs TABLEX_TEST_DOLT_URI (a Dolt server)", MYSQL_TARGET, None, live_dolt_navigator_and_create_database, live_dolt_query_edit_and_properties, live_dolt_table_views_and_ddl);

/// Dolt lists its sessions but ignores `KILL` and `KILL QUERY` for a statement that is running: its Process List is not
/// offered (the quirk), and the connection menu has no entry for it.
#[gpui::test]
#[ignore = "needs TABLEX_TEST_DOLT_URI (a Dolt server)"]
fn live_dolt_has_no_process_list(cx: &mut TestAppContext) {
    use_preset("dolt");
    let Ok(uri) = std::env::var("TABLEX_TEST_DOLT_URI") else {
        eprintln!("skipped: set TABLEX_TEST_DOLT_URI to a dedicated Dolt URI");
        return;
    };
    let rig = nav_rig(cx, MYSQL_TARGET.0, MYSQL_TARGET.1, &uri);
    let key = rig.key.clone();
    rig.app.read_with(rig.visual, |this, _| {
        assert!(!this.process_list_supported(&key), "the preset turns the Process List off");
    });
}

// ---- Valkey and the other Redis presets (Redis driver) ----------------------------------------------------------------------

/// The Redis live tests read `TABLEX_TEST_REDIS_URI`; the preset's own variable is copied there.
fn redis_preset_env(id: &str, env: &str) -> bool {
    let Ok(uri) = std::env::var(env) else {
        eprintln!("skipped: set {env} to a dedicated test server URI");
        return false;
    };
    std::env::set_var("TABLEX_TEST_REDIS_URI", uri);
    use_preset(id);
    true
}

/// The two Redis live tests for a preset: connect, list databases and load keys; open every value type.
macro_rules! redis_preset_tests {
    ($id:literal, $env:literal, $reason:literal, $connects:ident, $types:ident) => {
        #[gpui::test]
        #[ignore = $reason]
        fn $connects(cx: &mut TestAppContext) {
            if redis_preset_env($id, $env) {
                redis_connects_lists_databases_and_loads_keys(cx);
            }
        }

        #[gpui::test]
        #[ignore = $reason]
        fn $types(cx: &mut TestAppContext) {
            if redis_preset_env($id, $env) {
                redis_opens_every_value_type(cx);
            }
        }
    };
}

redis_preset_tests!("valkey", "TABLEX_TEST_VALKEY_URI", "needs TABLEX_TEST_VALKEY_URI (a Valkey server)", live_valkey_connects_lists_databases_and_loads_keys, live_valkey_opens_every_value_type);
redis_preset_tests!("dragonfly", "TABLEX_TEST_DRAGONFLY_URI", "needs TABLEX_TEST_DRAGONFLY_URI (a Dragonfly server)", live_dragonfly_connects_lists_databases_and_loads_keys, live_dragonfly_opens_every_value_type);
redis_preset_tests!("keydb", "TABLEX_TEST_KEYDB_URI", "needs TABLEX_TEST_KEYDB_URI (a KeyDB server)", live_keydb_connects_lists_databases_and_loads_keys, live_keydb_opens_every_value_type);

// ---- FerretDB (MongoDB driver) ------------------------------------------------------------------

/// The MongoDB live tests read `TABLEX_TEST_MONGO_URI` and the built driver in
/// `TABLEX_TEST_MONGO_DYLIB`.
fn ferretdb_env() -> bool {
    let Ok(uri) = std::env::var("TABLEX_TEST_FERRET_URI") else {
        eprintln!("skipped: set TABLEX_TEST_FERRET_URI to a dedicated FerretDB server URI");
        return false;
    };
    std::env::set_var("TABLEX_TEST_MONGO_URI", uri);
    std::env::set_var("TABLEX_TEST_MONGO_DYLIB", built_driver("dbengine-mongo", "abi-v2"));
    // FerretDB lists only databases that hold a collection: the one the setup seeded.
    std::env::set_var("TABLEX_TEST_MONGO_FIRST_DATABASE", "tablex_seed");
    use_preset("ferretdb");
    true
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_FERRET_URI (a FerretDB server)"]
fn live_ferretdb_indexes_folder(cx: &mut TestAppContext) {
    if ferretdb_env() {
        // FerretDB rejects `expireAfterSeconds`: the preset's New Index form has no TTL field.
        mongodb_indexes_folder_with(cx, false);
    }
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_FERRET_URI (a FerretDB server)"]
fn live_ferretdb_document_edit_keeps_bson_types(cx: &mut TestAppContext) {
    if ferretdb_env() {
        mongo_document_edit_commits_set_and_unset(cx);
    }
}
