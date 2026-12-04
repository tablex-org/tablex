// Live checks of the time zone work against real servers (all `#[ignore]`d: they need a server of their own).
//
//   TABLEX_TEST_PG_URI          postgres://USER:PASSWORD@HOST:PORT/DB
//   TABLEX_TEST_MYSQL_URI       mysql://USER:PASSWORD@HOST:PORT/DB
//   TABLEX_TEST_MARIADB_URI     mariadb://USER:PASSWORD@HOST:PORT/DB
//   TABLEX_TEST_CLICKHOUSE_URI  clickhouse://USER:PASSWORD@HOST:PORT/DB
//
// Each test connects the way a connection with a session time zone does (the zone goes into the URI,
// see `engine_connect::records::with_session_time_zone`), reads what the server says its zone is, and
// reads time columns through the grid with the settings' zone.

/// The first cell of the statement's result, as text.
fn tzl_first(rig: &mut SqlRig<'_>, sql: &str) -> String {
    rig.run(sql);
    rig.wait_not_running("the statement");
    let tab = rig.tab;
    rig.app.read_with(rig.visual, |this, _| {
        this.grid(tab).full_cell_text(CellPosition { row: 0, column: 0 }).unwrap_or_else(|| "<no rows>".into())
    })
}

/// The first cell as the grid shows it.
fn tzl_shown(rig: &mut SqlRig<'_>) -> String {
    let tab = rig.tab;
    rig.app.read_with(rig.visual, |this, _| this.grid(tab).cell_text(CellPosition { row: 0, column: 0 }).map(|text| text.to_string()).unwrap_or_default())
}

fn tzl_set_zone(rig: &mut SqlRig<'_>, zone: &str, pattern: crate::settings::DateTimePattern) {
    rig.app.update(rig.visual, |this, cx| {
        let mut settings = (**this.settings).clone();
        settings.results.datetime_zone = zone.into();
        settings.results.set_datetime_pattern(pattern);
        this.apply_settings(settings, None, cx);
    });
    settle(rig.visual);
}

fn tzl_uri(variable: &str, kind: ConnectionKind, zone: &str) -> Option<String> {
    let uri = std::env::var(variable).ok()?;
    Some(engine_connect::records::with_session_time_zone(uri, kind, zone))
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_PG_URI (a PostgreSQL of its own)"]
fn live_postgresql_session_zone_and_timestamptz_in_a_chosen_zone(cx: &mut TestAppContext) {
    let Some(uri) = tzl_uri("TABLEX_TEST_PG_URI", ConnectionKind::Postgres, "Asia/Tokyo") else {
        eprintln!("skipped: set TABLEX_TEST_PG_URI");
        return;
    };
    let mut rig = SqlRig::new(cx, ConnectionKind::Postgres, ("dbengine-postgres", "abi-v2"), &uri);
    // The session runs in the zone the connection asked for.
    assert_eq!(tzl_first(&mut rig, "SHOW timezone"), "Asia/Tokyo");
    assert_eq!(tzl_first(&mut rig, "SELECT '2024-01-02 04:04:05.25+01'::timestamptz"), "2024-01-02 12:04:05.25+09", "timestamptz is printed in the session zone");
    let tab = rig.tab;
    let native = rig.app.read_with(rig.visual, |this, _| this.grid(tab).native_type(0).map(str::to_owned));
    assert_eq!(native.as_deref(), Some("timestamp with time zone"));
    // "Show date-times in": an instant moves to the chosen zone; the stored text stays.
    assert_eq!(tzl_shown(&mut rig), "2024-01-02 12:04:05.25+09", "As the database returns them");
    tzl_set_zone(&mut rig, "UTC", crate::settings::DateTimePattern::Source);
    assert_eq!(tzl_shown(&mut rig), "2024-01-02 03:04:05.25+00:00");
    tzl_set_zone(&mut rig, "America/New_York", crate::settings::DateTimePattern::WithOffset);
    assert_eq!(tzl_shown(&mut rig), "2024-01-01 22:04:05-05:00", "a different zone, the pattern with the offset");
    // A plain timestamp is never moved.
    assert_eq!(tzl_first(&mut rig, "SELECT '2024-01-02 04:04:05'::timestamp"), "2024-01-02 04:04:05");
    assert_eq!(tzl_shown(&mut rig), "2024-01-02 04:04:05");
    // An epoch column (bigint) shown as date-times through a column format.
    assert_eq!(tzl_first(&mut rig, "SELECT 1752033379::bigint AS at"), "1752033379");
    rig.app.update(rig.visual, |this, _| {
        let format = TimeFormat { target: Zone::Named("Asia/Ho_Chi_Minh".into()), pattern: Pattern::DateTimeOffset, ..TimeFormat::default() };
        let columns = crate::time_zone::TimeColumns::new(vec![Some(format.resolve().unwrap())]);
        this.grid(tab).source().set_time_columns(Some(std::sync::Arc::new(columns)));
    });
    assert_eq!(tzl_shown(&mut rig), "2025-07-09 10:56:19+07:00");
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.grid(tab).full_cell_text(CellPosition { row: 0, column: 0 })).as_deref(), Some("1752033379"));
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_PG_URI (a PostgreSQL of its own)"]
fn live_postgresql_session_zone_an_offset_means_east_of_utc_and_keeps_the_uris_options(cx: &mut TestAppContext) {
    let Ok(base) = std::env::var("TABLEX_TEST_PG_URI") else {
        eprintln!("skipped: set TABLEX_TEST_PG_URI");
        return;
    };
    // `+07:00` is seven hours east of UTC (PostgreSQL itself would read a bare `+07:00` as POSIX, west).
    let uri = engine_connect::records::with_session_time_zone(base.clone(), ConnectionKind::Postgres, "+07:00");
    let mut rig = SqlRig::new(cx, ConnectionKind::Postgres, ("dbengine-postgres", "abi-v2"), &uri);
    assert_eq!(tzl_first(&mut rig, "SELECT '2024-01-02 03:04:05+00'::timestamptz"), "2024-01-02 10:04:05+07");
    assert_eq!(tzl_first(&mut rig, "SELECT (extract(timezone FROM now()))::int"), "25200");
    drop(rig);
    // A half hour offset, and a URI that has startup options of its own: the search_path stays, the zone is added.
    let separator = if base.contains('?') { '&' } else { '?' };
    let own = format!("{base}{separator}options=-c%20search_path%3Dpg_catalog");
    let uri = engine_connect::records::with_session_time_zone(own, ConnectionKind::Postgres, "-03:30");
    let mut rig = SqlRig::new(cx, ConnectionKind::Postgres, ("dbengine-postgres", "abi-v2"), &uri);
    assert_eq!(tzl_first(&mut rig, "SHOW search_path"), "pg_catalog");
    assert_eq!(tzl_first(&mut rig, "SELECT '2024-01-02 03:04:05+00'::timestamptz"), "2024-01-01 23:34:05-03:30");
    assert_eq!(tzl_first(&mut rig, "SELECT (extract(timezone FROM now()))::int"), "-12600");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MYSQL_URI (a MySQL of its own, with its time zone tables)"]
fn live_mysql_session_zone_an_offset_a_name_and_a_server_error(cx: &mut TestAppContext) {
    let Some(base) = std::env::var("TABLEX_TEST_MYSQL_URI").ok() else {
        eprintln!("skipped: set TABLEX_TEST_MYSQL_URI");
        return;
    };
    let with = |zone: &str| engine_connect::records::with_session_time_zone(base.clone(), ConnectionKind::Mysql, zone);
    // A zone the server does not know refuses the connection with the server's own words.
    let package = ("dbengine-mysql", "abi-v2");
    let copy = DriverCopy::of_app(&built_driver(package.0, package.1), cx);
    let handle = engine_driver_host::DriverLoader.load_verified(&copy.path, &driver_sha256(&copy.path)).expect("the driver loads");
    let refused = handle.connect(&engine_connect::preset::driver_connect_request(&with("Mars/Olympus"), None));
    let error = refused.err().expect("an unknown zone is refused").to_string();
    assert!(error.to_lowercase().contains("time zone"), "the server's message is shown: {error}");
    drop(handle);

    let mut rig = SqlRig::new(cx, ConnectionKind::Mysql, package, &with("+07:00"));
    assert_eq!(tzl_first(&mut rig, "SELECT @@session.time_zone"), "+07:00");
    assert_eq!(tzl_first(&mut rig, "SELECT CAST(FROM_UNIXTIME(1752033379) AS CHAR)"), "2025-07-09 10:56:19", "the session converts in its zone");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MYSQL_URI (a MySQL of its own, with its time zone tables)"]
fn live_mysql_session_zone_by_name(cx: &mut TestAppContext) {
    let Some(uri) = tzl_uri("TABLEX_TEST_MYSQL_URI", ConnectionKind::Mysql, "Asia/Tokyo") else {
        eprintln!("skipped: set TABLEX_TEST_MYSQL_URI");
        return;
    };
    let mut rig = SqlRig::new(cx, ConnectionKind::Mysql, ("dbengine-mysql", "abi-v2"), &uri);
    assert_eq!(tzl_first(&mut rig, "SELECT @@session.time_zone"), "Asia/Tokyo");
    // A DATETIME and a TIMESTAMP are never moved by "Show date-times in".
    tzl_set_zone(&mut rig, "UTC", crate::settings::DateTimePattern::Source);
    assert_eq!(tzl_first(&mut rig, "SELECT CAST('2024-01-02 04:04:05' AS DATETIME)"), "2024-01-02 04:04:05");
    assert_eq!(tzl_shown(&mut rig), "2024-01-02 04:04:05");
}

/// As the connect path does for MySQL and MariaDB: asks the session's zone and records it.
fn tzl_detect_session_zone(rig: &mut SqlRig<'_>) -> Option<Zone> {
    let zone = crate::app::column_time::detect_session_zone(&rig.session);
    let key = rig.key.clone();
    rig.app.update(rig.visual, |this, cx| {
        match zone.clone() {
            Some(zone) => this.driver_runtime.session_zones.insert(key, zone),
            None => this.driver_runtime.session_zones.remove(&key),
        };
        this.refresh_time_displays(cx);
    });
    zone
}

/// The URI's variable, the connection kind and the driver package of a MySQL-family server.
type TzlServer = (&'static str, ConnectionKind, (&'static str, &'static str));
const TZL_MYSQL: TzlServer = ("TABLEX_TEST_MYSQL_URI", ConnectionKind::Mysql, ("dbengine-mysql", "abi-v2"));
const TZL_MARIADB: TzlServer = ("TABLEX_TEST_MARIADB_URI", ConnectionKind::Mariadb, ("dbengine-mariadb", "abi-v2"));

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MYSQL_URI (a MySQL of its own)"]
fn live_mysql_a_timestamp_is_read_in_the_sessions_zone_and_moves_a_datetime_does_not(cx: &mut TestAppContext) {
    tzl_system_session_zone(cx, TZL_MYSQL);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MARIADB_URI (a MariaDB of its own)"]
fn live_mariadb_a_timestamp_is_read_in_the_sessions_zone(cx: &mut TestAppContext) {
    tzl_system_session_zone(cx, TZL_MARIADB);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MYSQL_URI (a MySQL of its own)"]
fn live_mysql_a_timestamp_moves_from_an_offset_session(cx: &mut TestAppContext) {
    tzl_timestamp_moves_from_an_offset_session(cx, TZL_MYSQL);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MARIADB_URI (a MariaDB of its own)"]
fn live_mariadb_a_timestamp_moves_from_an_offset_session(cx: &mut TestAppContext) {
    tzl_timestamp_moves_from_an_offset_session(cx, TZL_MARIADB);
}

fn tzl_system_session_zone(cx: &mut TestAppContext, (variable, kind, package): TzlServer) {
    let Some(base) = std::env::var(variable).ok() else {
        eprintln!("skipped: set {variable}");
        return;
    };
    // Without a session time zone: SYSTEM, read through the server's distance from UTC.
    let mut rig = SqlRig::new(cx, kind, package, &base);
    assert!(tzl_detect_session_zone(&mut rig).is_some(), "the server says its session's zone");
    drop(rig);
}

fn tzl_timestamp_moves_from_an_offset_session(cx: &mut TestAppContext, (variable, kind, package): TzlServer) {
    let Some(uri) = tzl_uri(variable, kind, "+07:00") else {
        eprintln!("skipped: set {variable}");
        return;
    };
    let mut rig = SqlRig::new(cx, kind, package, &uri);
    assert_eq!(tzl_detect_session_zone(&mut rig), Some(Zone::Named("+07:00".into())));
    rig.run("CREATE TEMPORARY TABLE tz_live (at TIMESTAMP NULL, wall DATETIME NULL)");
    rig.wait_not_running("create");
    rig.run("INSERT INTO tz_live VALUES ('2024-01-02 04:04:05', '2024-01-02 04:04:05')");
    rig.wait_not_running("insert");
    assert_eq!(tzl_first(&mut rig, "SELECT at, wall FROM tz_live"), "2024-01-02 04:04:05", "the session writes it in +07:00");
    let tab = rig.tab;
    let cell = |rig: &mut SqlRig<'_>, column: usize| {
        rig.app.read_with(rig.visual, |this, _| this.grid(tab).cell_text(CellPosition { row: 0, column }).map(|text| text.to_string()).unwrap_or_default())
    };
    // As the database returns them: nothing moves.
    assert_eq!((cell(&mut rig, 0), cell(&mut rig, 1)), ("2024-01-02 04:04:05".to_owned(), "2024-01-02 04:04:05".to_owned()));
    // In UTC: the TIMESTAMP moves seven hours back, the DATETIME stays, the header names the zone.
    tzl_set_zone(&mut rig, "UTC", crate::settings::DateTimePattern::WithOffset);
    assert_eq!(cell(&mut rig, 0), "2024-01-01 21:04:05+00:00");
    assert_eq!(cell(&mut rig, 1), "2024-01-02 04:04:05");
    assert!(rig.visual.debug_bounds("grid-header-zone-0").is_some() && rig.visual.debug_bounds("grid-header-zone-1").is_none());
    tzl_set_zone(&mut rig, "Asia/Tokyo", crate::settings::DateTimePattern::Source);
    assert_eq!(cell(&mut rig, 0), "2024-01-02 06:04:05+09:00");
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.grid(tab).full_cell_text(CellPosition { row: 0, column: 0 })).as_deref(), Some("2024-01-02 04:04:05"), "copy and edit keep the stored text");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MYSQL_URI (a MySQL of its own)"]
fn live_mysql_a_set_time_zone_of_the_session_moves_what_is_read(cx: &mut TestAppContext) {
    tzl_set_time_zone(cx, TZL_MYSQL);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MARIADB_URI (a MariaDB of its own)"]
fn live_mariadb_a_set_time_zone_of_the_session_moves_what_is_read(cx: &mut TestAppContext) {
    tzl_set_time_zone(cx, TZL_MARIADB);
}

/// Waits until the zone the tab reads TIMESTAMP values in is `expected`.
fn tzl_wait_zone(rig: &mut SqlRig<'_>, expected: &'static str) {
    let (app, tab, key) = (rig.app.clone(), rig.tab, rig.key.clone());
    wait_until(rig.visual, expected, |visual| {
        app.read_with(visual, |this, _| this.session_zone_of(tab, &key) == Some(&Zone::Named(expected.into())))
    });
    settle(rig.visual);
}

fn tzl_set_time_zone(cx: &mut TestAppContext, (variable, kind, package): TzlServer) {
    let Some(uri) = tzl_uri(variable, kind, "+07:00") else {
        eprintln!("skipped: set {variable}");
        return;
    };
    let mut rig = SqlRig::new(cx, kind, package, &uri);
    // The zone asked after the connect lands by itself (off the UI thread).
    let (key, session) = (rig.key.clone(), rig.session.clone());
    rig.app.update(rig.visual, |this, cx| this.detect_session_zone_later(key, session, true, cx));
    tzl_wait_zone(&mut rig, "+07:00");
    rig.run("CREATE TEMPORARY TABLE tz_live (at TIMESTAMP NULL)");
    rig.wait_not_running("create");
    rig.run("INSERT INTO tz_live VALUES ('2024-01-02 04:04:05')");
    rig.wait_not_running("insert");
    tzl_set_zone(&mut rig, "UTC", crate::settings::DateTimePattern::WithOffset);
    assert_eq!(tzl_first(&mut rig, "SELECT at FROM tz_live"), "2024-01-02 04:04:05", "the session reads it in +07:00");
    assert_eq!(tzl_shown(&mut rig), "2024-01-01 21:04:05+00:00");
    // `SET time_zone`: the server's text changes, and so does the zone it is read in: the instant stays.
    rig.run("SET time_zone = '+09:00'");
    rig.wait_not_running("set");
    tzl_wait_zone(&mut rig, "+09:00");
    assert_eq!(tzl_first(&mut rig, "SELECT at FROM tz_live"), "2024-01-02 06:04:05");
    assert_eq!(tzl_shown(&mut rig), "2024-01-01 21:04:05+00:00");
    // In a script, behind a comment, spelled the other way, with another assignment before it.
    rig.run("SELECT 1; -- zone\n/* again */ set @@session.autocommit = 1, @@SESSION.TIME_ZONE = '-03:00'");
    rig.wait_not_running("script");
    tzl_wait_zone(&mut rig, "-03:00");
    assert_eq!(tzl_first(&mut rig, "SELECT at FROM tz_live"), "2024-01-01 18:04:05");
    assert_eq!(tzl_shown(&mut rig), "2024-01-01 21:04:05+00:00");
    // What the app holds is what the server says.
    assert_eq!(tzl_detect_session_zone(&mut rig), Some(Zone::Named("-03:00".into())));
    // A tab on a session of its own starts in the zone the connection started in, not in the one the shared session was set to.
    let tab = rig.tab;
    rig.click("tx-mode-manual");
    rig.run_on(tab, "SELECT @@session.time_zone");
    assert_eq!(rig.tab_cell(tab), "+07:00", "a new session of the connection has the connection's zone");
    let key = rig.key.clone();
    let zones = rig.app.read_with(rig.visual, |this, _| (this.session_zone_of(tab, &key).cloned(), this.driver_runtime.session_zones.get(&key).cloned()));
    assert_eq!(zones, (Some(Zone::Named("+07:00".into())), Some(Zone::Named("-03:00".into()))));
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_CLICKHOUSE_URI (a ClickHouse of its own, 23.6 or later)"]
fn live_clickhouse_session_timezone_setting(cx: &mut TestAppContext) {
    let Some(uri) = tzl_uri("TABLEX_TEST_CLICKHOUSE_URI", ConnectionKind::Clickhouse, "Asia/Tokyo") else {
        eprintln!("skipped: set TABLEX_TEST_CLICKHOUSE_URI");
        return;
    };
    let mut rig = SqlRig::new(cx, ConnectionKind::Clickhouse, ("dbengine-clickhouse", ""), &uri);
    assert_eq!(tzl_first(&mut rig, "SELECT timezone()"), "Asia/Tokyo");
    // A DateTime with its zone is an instant: it moves with "Show date-times in".
    tzl_first(&mut rig, "SELECT toDateTime(1752033379, 'UTC') AS at");
    let before = tzl_shown(&mut rig);
    assert!(before.starts_with("2025-07-09 03:56:19"), "{before}");
    tzl_set_zone(&mut rig, "Asia/Ho_Chi_Minh", crate::settings::DateTimePattern::Source);
    assert_eq!(tzl_shown(&mut rig), "2025-07-09 10:56:19+07:00");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_PG_URI (a PostgreSQL of its own) with TABLEX_TEST_PG_TZ_TABLE: a table whose first timestamptz column holds a value"]
fn live_postgresql_show_date_times_in_moves_a_table_tabs_timestamptz(cx: &mut TestAppContext) {
    let (Ok(uri), Ok(target)) = (std::env::var("TABLEX_TEST_PG_URI"), std::env::var("TABLEX_TEST_PG_TZ_TABLE")) else {
        eprintln!("skipped: set TABLEX_TEST_PG_URI and TABLEX_TEST_PG_TZ_TABLE (database.schema.table)");
        return;
    };
    let parts: Vec<&str> = target.split('.').collect();
    let [database, schema, table] = parts[..] else { panic!("TABLEX_TEST_PG_TZ_TABLE is database.schema.table") };
    let mut rig = SqlRig::new(cx, ConnectionKind::Postgres, ("dbengine-postgres", "abi-v2"), &uri);
    let key = rig.key.clone();
    // The table's data tab, as a double-click in the sidebar opens it.
    rig.app.update(rig.visual, |this, cx| this.open_sql_table_data_tab(table, &key, database, schema, table, cx));
    let app = rig.app.clone();
    wait_until(rig.visual, "the table's rows", |visual| {
        app.read_with(visual, |this, _| this.workspace.active_tab().is_some_and(|tab| tab.collection == table) && this.active_grid().row_count() > 0)
    });
    settle(rig.visual);
    let column = app.read_with(rig.visual, |this, _| {
        let grid = this.active_grid();
        (0..grid.column_count()).find(|column| {
            grid.native_type(*column).is_some_and(|native| native.contains("with time zone") || native == "timestamptz")
        })
    });
    let column = column.unwrap_or_else(|| {
        let types = app.read_with(rig.visual, |this, _| {
            let grid = this.active_grid();
            (0..grid.column_count()).map(|column| (grid.column_type(column).map(str::to_owned), grid.native_type(column).map(str::to_owned))).collect::<Vec<_>>()
        });
        panic!("no timestamptz column in {table}: {types:?}")
    });
    let shown = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext| {
        app.read_with(visual, |this, _| this.active_grid().cell_text(CellPosition { row: 0, column }).map(|text| text.to_string()))
    };
    let stored = app.read_with(rig.visual, |this, _| this.active_grid().full_cell_text(CellPosition { row: 0, column })).expect("a value");
    assert_eq!(shown(&app, rig.visual).as_deref(), Some(stored.as_str()), "as the database returns them");
    tzl_set_zone(&mut rig, "Asia/Tokyo", crate::settings::DateTimePattern::Source);
    let moved = shown(&app, rig.visual).expect("a value");
    assert!(moved.ends_with("+09:00"), "moved to Tokyo: {moved} (stored {stored})");
    assert!(rig.visual.debug_bounds(leak(format!("grid-header-zone-{column}"))).is_some(), "the header names the zone");
    // A page loaded again (Refresh) keeps the zone.
    rig.app.update(rig.visual, |this, cx| this.run_active_tab_query(cx));
    wait_until(rig.visual, "the page again", |visual| {
        app.read_with(visual, |this, _| {
            this.active_grid().row_count() > 0
                && this.workspace.active_tab().and_then(|tab| this.workspace.runtime(tab.id)).is_some_and(|runtime| !matches!(runtime.query.status(), crate::query::QueryStatus::Running { .. }))
        })
    });
    settle(rig.visual);
    assert!(shown(&app, rig.visual).expect("a value").ends_with("+09:00"), "after Refresh");
}
