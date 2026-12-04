// Clone as New Row on tables opened through a real driver: the key and generated-column flags travel the
// driver's own navigator listing (the way the sidebar and a restored tab load a table's structure), so a
// table with a single auto-increment key clones, with the key left to the server. SQLite runs always; the
// live PostgreSQL / MySQL tests are `#[ignore]`d and need `TABLEX_TEST_PG_URI` / `TABLEX_TEST_MYSQL_URI`.

impl SqlRig<'_> {
    /// Right-clicks the cell of `row` / `column` and walks the real cell menu down to Clone as New Row,
    /// then presses Enter on it. Disabled entries are skipped by the keys, so a disabled clone makes
    /// Enter land on whatever follows it: callers assert what was staged.
    fn clone_row_from_menu(&mut self, row: usize, column: usize) {
        self.open_clone_menu(row, column);
        self.visual.simulate_keystrokes("enter");
        settle(self.visual);
    }

    /// Right-clicks the cell and walks the menu down to where Clone as New Row is (the entry that
    /// follows it when it is disabled).
    fn open_clone_menu(&mut self, row: usize, column: usize) {
        self.visual.update(|window, _| {
            window.activate_window();
            window.refresh();
        });
        settle(self.visual);
        let selector: &'static str = Box::leak(format!("grid-body-cell-{row}-{column}").into_boxed_str());
        self.wait_rendered(selector);
        let cell = self.visual.debug_bounds(selector).expect("the cell is painted");
        self.visual.simulate_event(gpui::MouseDownEvent {
            button: MouseButton::Right,
            position: cell.center(),
            modifiers: Default::default(),
            click_count: 1,
            first_mouse: false,
        });
        settle(self.visual);
        // The keys skip separators, labels and disabled entries: database sort (two), page sort (3), details (3),
        // Pin Column (when it applies), Copy, Set NULL, Bulk Edit, Generate Value, Transpose, Clear Selection,
        // the two compare entries of a single cell (the foreign key entries are disabled while Properties
        // load, and a table without keys has none), Screenshot, then Clone.
        let downs = self.app.read_with(self.visual, |this, _| {
            let tab_id = this.active_id();
            2 + 3 + 3 + usize::from(this.pinning_available(tab_id) && !this.pinning_locked(tab_id)) + 1 + 5 + 2 + 1 + 1
        });
        for _ in 0..downs {
            self.visual.simulate_keystrokes("down");
        }
        settle(self.visual);
    }

    /// The painted menu around `inner`: the largest quad that holds it and is smaller than the window.
    fn menu_around(&mut self, inner: gpui::Bounds<gpui::Pixels>) -> gpui::Bounds<gpui::Pixels> {
        let (window, scale) = self.visual.update(|window, _| (window.viewport_size(), window.scale_factor()));
        let quads = self.visual.update(|window, _| window.painted_quads());
        quads
            .iter()
            .map(|quad| {
                let b = quad.bounds;
                gpui::Bounds::new(
                    gpui::point(gpui::px(b.origin.x.0 / scale), gpui::px(b.origin.y.0 / scale)),
                    gpui::size(gpui::px(b.size.width.0 / scale), gpui::px(b.size.height.0 / scale)),
                )
            })
            .filter(|quad| quad.contains(&inner.origin) && quad.size.width < window.width && quad.size.height < window.height)
            .max_by(|a, b| (f32::from(a.size.width) * f32::from(a.size.height)).total_cmp(&(f32::from(b.size.width) * f32::from(b.size.height))))
            .expect("the menu is painted")
    }

    /// The staged row operations: the inserts' values, `None` for a delete.
    fn staged_inserts(&self) -> Vec<Option<Vec<(String, crate::staged_sql::MutationValue)>>> {
        let tab = self.tab;
        self.app.read_with(self.visual, |this, _| {
            this.workspace
                .runtime(tab)
                .unwrap()
                .pending_sql_rows
                .iter()
                .map(|row| match row {
                    crate::workspace::PendingSqlRow::Insert(request) => Some(request.values.clone()),
                    _ => None,
                })
                .collect()
        })
    }

    fn clone_available(&self) -> bool {
        let tab = self.tab;
        self.app.read_with(self.visual, |this, _| this.sql_clone_available(tab))
    }
}

/// The reported case: a table with one auto-increment key, opened the way a restored session opens it (its
/// structure comes from the navigator listing). The menu entry is enabled, clicking it stages an insert of
/// the row's values without the key, and Apply adds the row.
fn clone_a_single_auto_increment_key_row(rig: &mut SqlRig<'_>, (database, schema): (&str, &str), table: &str) {
    rig.visual.simulate_resize(gpui::size(gpui::px(1400.0), gpui::px(850.0)));
    rig.open_restored_table((database, schema), table, "", "");
    assert_eq!(rig.rows(), 3);
    rig.wait_structure();
    assert!(rig.clone_available(), "Clone as New Row is enabled");

    rig.clone_row_from_menu(0, 1);
    let staged = rig.staged_inserts();
    assert_eq!(staged.len(), 1, "one staged row: {staged:?}");
    let values = staged[0].clone().expect("an insert");
    assert!(!values.iter().any(|(name, _)| name == "id"), "the auto-increment key is left empty: {values:?}");
    let name = values.iter().find(|(name, _)| name == "name").expect("the name is copied");
    assert_eq!(name.1, crate::staged_sql::MutationValue::Text("alpha".into()));
    assert!(values.iter().any(|(name, _)| name == "created_ms"), "{values:?}");

    rig.apply();
    rig.wait_apply_finished();
    assert_eq!(rig.detail_error(), None);
    assert!(rig.log().is_empty(), "{:?}", rig.log());
    rig.wait_not_running("the reload after Apply");
    let rows = rig.grid_rows();
    assert_eq!(rows.len(), 4, "{rows:?}");
    assert_eq!(rows[3][0], "4", "the server numbered the new row: {rows:?}");
    assert_eq!(rows[3][1], "alpha");
    assert_eq!(rows[3][rows[3].len() - 1], rows[0][rows[0].len() - 1], "the last column is copied: {rows:?}");
}

#[gpui::test]
fn sqlite_clones_a_row_with_a_rowid_key(cx: &mut TestAppContext) {
    let db = SqliteDb::new(
        "CREATE TABLE events(id INTEGER PRIMARY KEY, name TEXT, created_ms INTEGER); \
         INSERT INTO events(name, created_ms) VALUES ('alpha', 1700000000001), ('b', NULL), ('c', 3);",
    );
    let mut rig = SqlRig::sqlite(cx, &db);
    clone_a_single_auto_increment_key_row(&mut rig, ("main", "main"), "events");
    assert_eq!(db.sql("SELECT count(*) FROM events"), "4");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MYSQL_URI (container tablex-live-d-mysql)"]
fn live_mysql_clones_a_row_of_the_reported_events_table(cx: &mut TestAppContext) {
    const TABLE: &str = "tablex_clone_events";
    let Ok(uri) = std::env::var("TABLEX_TEST_MYSQL_URI") else {
        eprintln!("skipped: set TABLEX_TEST_MYSQL_URI to a dedicated tablex-live-* container URI");
        return;
    };
    let mut rig = SqlRig::new(cx, ConnectionKind::Mysql, ("dbengine-mysql", "abi-v2"), &uri);
    let _drop = DropScratchTable(rig.session.clone(), TABLE);
    exec_confirmed(&rig.session, &format!("DROP TABLE IF EXISTS {TABLE}"));
    exec_confirmed(
        &rig.session,
        &format!(
            "CREATE TABLE `{TABLE}` (`id` int NOT NULL AUTO_INCREMENT, `name` varchar(50) DEFAULT NULL, \
             `created_at` timestamp NULL DEFAULT NULL, `local_time` datetime DEFAULT NULL, \
             `created_ms` bigint DEFAULT NULL, PRIMARY KEY (`id`))"
        ),
    );
    exec_confirmed(
        &rig.session,
        &format!(
            "INSERT INTO {TABLE} (name, created_at, local_time, created_ms) VALUES \
             ('alpha', '2026-01-02 03:04:05', '2026-01-02 03:04:05', 1700000000001), \
             ('b', NULL, NULL, NULL), ('c', '2026-02-03 04:05:06', '2026-02-03 04:05:06', 3)"
        ),
    );
    clone_a_single_auto_increment_key_row(&mut rig, ("tablex", ""), TABLE);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_PG_URI (container tablex-live-d-pg)"]
fn live_postgresql_clones_a_row_of_a_serial_key_table(cx: &mut TestAppContext) {
    const TABLE: &str = "tablex_clone_events";
    let Ok(uri) = std::env::var("TABLEX_TEST_PG_URI") else {
        eprintln!("skipped: set TABLEX_TEST_PG_URI to a dedicated tablex-live-* container URI");
        return;
    };
    let mut rig = SqlRig::new(cx, ConnectionKind::Postgres, ("dbengine-postgres", "abi-v2"), &uri);
    let _drop = DropScratchTable(rig.session.clone(), TABLE);
    exec_confirmed(&rig.session, &format!("DROP TABLE IF EXISTS {TABLE}"));
    exec_confirmed(
        &rig.session,
        &format!(
            "CREATE TABLE {TABLE} (id serial PRIMARY KEY, name varchar(50), created_at timestamptz, \
             local_time timestamp, created_ms bigint)"
        ),
    );
    exec_confirmed(
        &rig.session,
        &format!(
            "INSERT INTO {TABLE} (name, created_at, local_time, created_ms) VALUES \
             ('alpha', '2026-01-02 03:04:05+00', '2026-01-02 03:04:05', 1700000000001), \
             ('b', NULL, NULL, NULL), ('c', '2026-02-03 04:05:06+00', '2026-02-03 04:05:06', 3)"
        ),
    );
    clone_a_single_auto_increment_key_row(&mut rig, ("tablex", "public"), TABLE);
}

/// A table with a composite key or none clones too: the key columns the server does not fill are asked
/// for in the draft, a keyless table needs nothing.
#[gpui::test]
fn a_composite_or_missing_key_no_longer_blocks_the_clone(cx: &mut TestAppContext) {
    let (app, visual) = context_test_app(cx, "result-grid", "sample");
    app.update(visual, |this, _| {
        let tab_id = this.workspace.active_tab().unwrap().id;
        for column in &mut this.workspace.runtime_mut(tab_id).unwrap().structure_columns {
            column.is_generated = Some(false);
            column.auto_increment = Some(false);
            column.primary_key = false;
        }
        // No key: every column is copied.
        assert_eq!(this.sql_clone_blocker(tab_id), None);
        assert!(this.sql_clone_available(tab_id));
        let columns = this.workspace.runtime(tab_id).unwrap().structure_columns.len();
        let CloneSqlRow::Ready(request) = this.prepare_sql_clone(tab_id, 0).unwrap() else {
            panic!("a keyless table needs no draft")
        };
        assert_eq!(request.values.len(), columns);
        // A composite key: both parts are asked for.
        for column in &mut this.workspace.runtime_mut(tab_id).unwrap().structure_columns[..2] {
            column.primary_key = true;
        }
        let names: Vec<_> = this.workspace.runtime(tab_id).unwrap().structure_columns[..2]
            .iter()
            .map(|column| column.name.clone())
            .collect();
        assert!(this.sql_clone_available(tab_id));
        let CloneSqlRow::NeedsValues { request, missing } = this.prepare_sql_clone(tab_id, 0).unwrap() else {
            panic!("the key parts need values")
        };
        assert_eq!(missing, names);
        assert_eq!(request.values.len(), columns - 2);
        // One of them filled by the server: only the other is asked for.
        this.workspace.runtime_mut(tab_id).unwrap().structure_columns[0].auto_increment = Some(true);
        let CloneSqlRow::NeedsValues { missing, .. } = this.prepare_sql_clone(tab_id, 0).unwrap() else {
            panic!("the other part needs a value")
        };
        assert_eq!(missing, &names[1..]);
    });
}

/// What is left of the reasons a clone is refused: one line each, in the language of the app.
#[gpui::test]
fn a_disabled_clone_says_exactly_why_in_one_line(cx: &mut TestAppContext) {
    let (app, visual) = context_test_app(cx, "result-grid", "sample");
    app.update(visual, |this, _| {
        let tab_id = this.workspace.active_tab().unwrap().id;
        let ready = |this: &mut AppRoot| {
            for column in &mut this.workspace.runtime_mut(tab_id).unwrap().structure_columns {
                column.is_generated = Some(false);
                column.auto_increment = Some(false);
            }
        };
        ready(this);
        assert_eq!(this.sql_clone_blocker(tab_id), None);

        let saved = std::mem::take(&mut this.workspace.runtime_mut(tab_id).unwrap().structure_columns);
        this.workspace.runtime_mut(tab_id).unwrap().structure_loading = true;
        let blocker = this.sql_clone_blocker(tab_id);
        assert_eq!(blocker, Some(CloneBlocker::Loading));
        assert_eq!(blocker.unwrap().reason(), "Loading the table structure…");
        this.workspace.runtime_mut(tab_id).unwrap().structure_loading = false;
        this.workspace.runtime_mut(tab_id).unwrap().structure_error = Some("no".into());
        let blocker = this.sql_clone_blocker(tab_id);
        assert_eq!(blocker, Some(CloneBlocker::StructureFailed));
        assert_eq!(blocker.unwrap().reason(), "The table structure could not be read.");

        this.workspace.runtime_mut(tab_id).unwrap().structure_columns = saved;
        this.workspace.runtime_mut(tab_id).unwrap().structure_columns[1].auto_increment = None;
        let blocker = this.sql_clone_blocker(tab_id);
        assert_eq!(blocker, Some(CloneBlocker::NoMetadata));
        assert_eq!(
            blocker.unwrap().reason(),
            "This driver is out of date and cannot tell which columns are generated."
        );
        ready(this);

        this.workspace.runtime_mut(tab_id).unwrap().sql_apply_running = true;
        assert_eq!(this.sql_clone_blocker(tab_id), Some(CloneBlocker::Applying));
        this.workspace.runtime_mut(tab_id).unwrap().sql_apply_running = false;

        this.workspace.tab_mut(tab_id).unwrap().sql = "SELECT 1".into();
        let blocker = this.sql_clone_blocker(tab_id);
        assert_eq!(blocker, Some(CloneBlocker::NotPlainSelect));
        assert_eq!(blocker.unwrap().reason(), "The tab's query is not a plain SELECT of this table.");
        assert!(!this.sql_clone_available(tab_id));
    });
    // Every reason has its Vietnamese line (the key itself comes back for a missing one).
    for key in [
        "clone_blocked_loading",
        "clone_blocked_structure",
        "clone_blocked_metadata",
        "clone_blocked_applying",
        "clone_blocked_query",
    ] {
        let key = format!("grid.{key}");
        let line = rust_i18n::t!(key.as_str(), locale = "vi");
        assert!(line != key.as_str() && !line.is_empty(), "{key}");
    }
}

/// The staged insert is a row of the grid: it follows the loaded rows, scrolled into view, with the
/// server-filled column empty; Discard removes it; Apply inserts it and the reload shows it.
#[gpui::test]
fn a_cloned_row_is_shown_at_the_end_of_the_grid_until_discard_or_apply(cx: &mut TestAppContext) {
    let db = SqliteDb::new(
        "CREATE TABLE events(id INTEGER PRIMARY KEY, name TEXT, created_ms INTEGER); \
         WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 90) \
         INSERT INTO events(name, created_ms) SELECT 'row ' || x, x FROM n;",
    );
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.visual.simulate_resize(gpui::size(gpui::px(1400.0), gpui::px(850.0)));
    rig.open_restored_table(("main", "main"), "events", "", "");
    rig.wait_structure();
    let loaded = rig.rows();
    assert_eq!(loaded, 90);
    let selector: &'static str = Box::leak(format!("grid-body-cell-{loaded}-1").into_boxed_str());
    assert!(rig.visual.debug_bounds(selector).is_none(), "nothing is staged yet");

    rig.clone_row_from_menu(0, 1);
    assert_eq!(rig.staged_inserts().len(), 1);
    // The grid only paints the rows in view: the staged row is painted, so it was scrolled to.
    rig.wait_rendered(selector);
    let cell = rig.visual.debug_bounds(selector).expect("the staged row is painted");
    let header = rig.visual.debug_bounds("grid-header-gutter").expect("the grid is painted");
    assert!(cell.top() >= header.bottom() && cell.bottom() <= gpui::px(850.0), "{cell:?} {header:?}");
    let gutter_mark: &'static str = Box::leak(format!("pending-delete-row-{loaded}").into_boxed_str());
    let mark = rig.visual.debug_bounds(gutter_mark).expect("the gutter");
    assert!(mark.size.width > gpui::px(0.0), "the gutter marks the insert");
    assert_eq!(rig.rows(), loaded, "the loaded page is untouched");

    // Discard removes it.
    click_debug_button(rig.visual, "discard-edit");
    settle(rig.visual);
    assert!(rig.staged_inserts().is_empty());
    assert!(rig.visual.debug_bounds(selector).is_none(), "the staged row is gone");

    // Apply inserts it; the reload shows it as a loaded row, where the grid was: no jump back to the first row, and the
    // selection stays.
    let (app, tab) = (rig.app.clone(), rig.tab);
    app.update(rig.visual, |this, _| this.view(tab).grid_scroll.scroll_to_item(80, gpui::ScrollStrategy::Top));
    settle(rig.visual);
    rig.clone_row_from_menu(80, 1);
    assert_eq!(rig.staged_inserts().len(), 1);
    rig.wait_rendered(selector);
    let before = app.read_with(rig.visual, |this, _| this.view(tab).grid_ui.selection.borrow().clone());
    assert!(before.anchor.is_some(), "the cloned row's cell is selected");
    rig.apply();
    rig.wait_apply_finished();
    rig.wait_not_running("the reload after Apply");
    settle(rig.visual);
    assert_eq!(rig.rows(), loaded + 1);
    assert!(rig.staged_inserts().is_empty());
    assert_eq!(db.sql("SELECT count(*) FROM events"), "91");
    assert_eq!(db.sql("SELECT name FROM events WHERE id = 91"), "row 81");
    assert!(rig.visual.debug_bounds(selector).is_some(), "the new row is still in view after the reload");
    assert!(rig.visual.debug_bounds("grid-body-cell-0-1").is_none(), "the grid did not go back to the first row");
    let after = app.read_with(rig.visual, |this, _| this.view(tab).grid_ui.selection.borrow().clone());
    assert_eq!(after, before, "the selection is kept");
}

/// Double-clicking a staged row opens the insert editor on it (Escape leaves the row as it was); saving the editor
/// replaces that row instead of adding another.
#[gpui::test]
fn a_staged_insert_is_edited_in_place(cx: &mut TestAppContext) {
    let db = SqliteDb::new(
        "CREATE TABLE events(id INTEGER PRIMARY KEY, name TEXT, created_ms INTEGER); \
         INSERT INTO events(name, created_ms) VALUES ('alpha', 1), ('b', 2), ('c', 3);",
    );
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.visual.simulate_resize(gpui::size(gpui::px(1400.0), gpui::px(850.0)));
    rig.open_restored_table(("main", "main"), "events", "", "");
    rig.wait_structure();
    rig.clone_row_from_menu(0, 1);
    let before = rig.staged_inserts();
    rig.double_click_cell(3, 1);
    settle(rig.visual);
    assert!(rig.visual.debug_bounds("document-editor").is_some(), "the insert editor opens");
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    assert!(rig.visual.debug_bounds("document-editor").is_none(), "Escape closes it");
    assert_eq!(rig.staged_inserts(), before, "and leaves the row as it was");
    // What the editor's Stage Insert does with a row it was opened on.
    let (app, tab) = (rig.app.clone(), rig.tab);
    app.update(rig.visual, |this, cx| {
        let mut request = this.workspace.runtime(tab).unwrap().staged_inserts().next().cloned().unwrap();
        for (name, value) in &mut request.values {
            if name == "name" {
                *value = crate::staged_sql::MutationValue::Text("edited".into());
            }
        }
        this.replace_staged_sql_insert(tab, 0, request, cx);
    });
    let staged = rig.staged_inserts();
    assert_eq!(staged.len(), 1, "replaced, not added: {staged:?}");
    let values = staged[0].clone().unwrap();
    assert!(
        values.iter().any(|(name, value)| name == "name" && *value == crate::staged_sql::MutationValue::Text("edited".into())),
        "{values:?}"
    );
}

/// Refresh reads the table's columns again: a driver that did not report the generated columns and was
/// updated enables the entry without closing the tab.
#[gpui::test]
fn refresh_reloads_the_structure_so_the_clone_entry_follows_the_driver(cx: &mut TestAppContext) {
    let db = SqliteDb::new(
        "CREATE TABLE events(id INTEGER PRIMARY KEY, name TEXT, created_ms INTEGER); \
         INSERT INTO events(name, created_ms) VALUES ('alpha', 1), ('b', 2), ('c', 3);",
    );
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.visual.simulate_resize(gpui::size(gpui::px(1400.0), gpui::px(850.0)));
    rig.open_restored_table(("main", "main"), "events", "", "");
    rig.wait_structure();
    assert!(rig.clone_available());
    // What the old driver said: no answer about the generated columns.
    let (app, tab) = (rig.app.clone(), rig.tab);
    app.update(rig.visual, |this, _| {
        for column in &mut this.workspace.runtime_mut(tab).unwrap().structure_columns {
            column.auto_increment = None;
        }
    });
    assert!(!rig.clone_available());
    app.update_in(rig.visual, |this, window, cx| this.refresh_tab_results(tab, window, cx));
    wait_until(rig.visual, "the entry to follow the reloaded structure", |visual| {
        app.read_with(visual, |this, _| this.sql_clone_available(tab))
    });
}

/// A reconnect (the connection comes back with an updated driver) re-reads the columns of its table tabs
/// along with their result.
#[gpui::test]
fn a_stale_table_tab_reloads_its_structure_with_its_result(cx: &mut TestAppContext) {
    let db = SqliteDb::new("CREATE TABLE events(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO events(name) VALUES ('a');");
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.open_restored_table(("main", "main"), "events", "", "");
    rig.wait_structure();
    let (app, tab) = (rig.app.clone(), rig.tab);
    app.update(rig.visual, |this, _| {
        for column in &mut this.workspace.runtime_mut(tab).unwrap().structure_columns {
            column.auto_increment = None;
        }
    });
    assert!(!rig.clone_available());
    app.update(rig.visual, |this, cx| {
        this.rerun_stale_tab(tab, cx);
    });
    wait_until(rig.visual, "the structure to be read again", |visual| {
        app.read_with(visual, |this, _| this.sql_clone_available(tab))
    });
}

/// The reason under a disabled Clone wraps inside the menu, and the action under it opens Driver Manager
/// on the driver of the connection.
#[gpui::test]
fn the_blocked_reason_fits_the_menu_and_offers_the_driver_update(cx: &mut TestAppContext) {
    let db = SqliteDb::new("CREATE TABLE events(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO events(name) VALUES ('a'), ('b');");
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.visual.simulate_resize(gpui::size(gpui::px(1400.0), gpui::px(850.0)));
    rig.open_restored_table(("main", "main"), "events", "", "");
    rig.wait_structure();
    let (app, tab) = (rig.app.clone(), rig.tab);
    app.update(rig.visual, |this, _| {
        for column in &mut this.workspace.runtime_mut(tab).unwrap().structure_columns {
            column.auto_increment = None;
        }
    });
    rig.open_clone_menu(0, 1);
    let reason = rig.visual.debug_bounds("clone-blocked-reason").expect("the reason is in the menu");
    let menu = rig.menu_around(reason);
    assert!(
        reason.left() >= menu.left() && reason.right() <= menu.right() && reason.bottom() <= menu.bottom(),
        "the reason {reason:?} is inside the menu {menu:?}"
    );
    assert!(reason.size.height > gpui::px(24.0), "the long line wraps: {reason:?}");
    // The entry after the disabled Clone and its reason is the driver action.
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
    app.read_with(rig.visual, |this, _| {
        assert_eq!(this.workspace.active_tab().map(|tab| tab.kind), Some(TabKind::DriverManager));
    });
    // The row of the connection's driver is the selected one (read before the catalog answers: the test has none).
    app.update_in(rig.visual, |this, window, cx| {
        this.driver_ui.selected = None;
        this.open_driver_manager_for_tab_driver(tab, window, cx);
        assert_eq!(this.driver_ui.selected.as_deref(), Some("sqlite"));
    });
}
