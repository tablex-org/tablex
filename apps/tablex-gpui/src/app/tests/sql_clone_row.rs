// Clone as New Row on tables opened through a real driver: the key and generated-column flags travel the
// driver's own navigator listing (the way the sidebar and a restored tab load a table's structure), so a
// table with a single auto-increment key clones, with the key left to the server. SQLite runs always; the
// live PostgreSQL / MySQL tests are `#[ignore]`d and need `TABLEX_TEST_PG_URI` / `TABLEX_TEST_MYSQL_URI`.

impl SqlRig<'_> {
    /// Right-clicks the cell of `row` / `column` and clicks Clone as New Row in the real cell menu. A disabled
    /// clone takes no click: callers assert what was staged.
    fn clone_row_from_menu(&mut self, row: usize, column: usize) {
        self.right_click_cell(row, column);
        mr_click(self.visual, "grid-menu-clone");
    }

    fn right_click_cell(&mut self, row: usize, column: usize) {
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
    }

    /// Right-clicks the cell and walks the menu down to where Clone as New Row is (the entry that
    /// follows it when it is disabled).
    fn open_clone_menu(&mut self, row: usize, column: usize) {
        self.right_click_cell(row, column);
        // The keys skip separators, labels and disabled entries: database sort (two), page sort (3), details (3),
        // Pin Column (when it applies), Copy, Set NULL, Bulk Edit, Generate Value, Clear Selection,
        // the two compare entries of a single cell (the foreign key entries are disabled while Properties
        // load, and a table without keys has none), Screenshot, then Clone.
        let downs = self.app.read_with(self.visual, |this, _| {
            let tab_id = this.active_id();
            2 + 3 + 3 + usize::from(this.pinning_available(tab_id) && !this.pinning_locked(tab_id)) + 1 + 4 + 2 + 1 + 1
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
                    crate::workspace::PendingSqlRow::Insert { request, .. } => Some(request.values.clone()),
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
    assert_eq!(rig.staged_rows(), [1], "right under the row it was made from");

    let marks = rig.run_marks();
    rig.apply();
    rig.wait_apply_finished();
    assert_eq!(rig.detail_error(), None);
    assert!(rig.log().is_empty(), "{:?}", rig.log());
    // The id was read back by its key: the page was not run again.
    assert_eq!(rig.run_marks(), marks, "no re-query");
    let rows = rig.grid_rows();
    assert_eq!(rows.len(), 4, "{rows:?}");
    // The copy sits under the row it was made from, with the id the server gave it.
    assert_eq!(rows[1][0], "4", "the server numbered the new row: {rows:?}");
    assert_eq!(rows[1][1], "alpha");
    assert_eq!(rows[1][rows[1].len() - 1], rows[0][rows[0].len() - 1], "the last column is copied: {rows:?}");
    assert_eq!(rows[2][1], "b", "{rows:?}");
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

/// A row added with "+" on MySQL: the auto-increment id and a default are read back into the row where it was added.
#[gpui::test]
#[ignore = "needs TABLEX_TEST_MYSQL_URI (container tablex-live-b-mysql)"]
fn live_mysql_reads_back_the_id_and_a_default_of_an_added_row(cx: &mut TestAppContext) {
    const TABLE: &str = "tablex_apply_added";
    let Ok(uri) = std::env::var("TABLEX_TEST_MYSQL_URI") else {
        eprintln!("skipped: set TABLEX_TEST_MYSQL_URI to a dedicated tablex-live-* container URI");
        return;
    };
    let mut rig = SqlRig::new(cx, ConnectionKind::Mysql, ("dbengine-mysql", "abi-v2"), &uri);
    let _drop = DropScratchTable(rig.session.clone(), TABLE);
    exec_confirmed(&rig.session, &format!("DROP TABLE IF EXISTS {TABLE}"));
    exec_confirmed(
        &rig.session,
        &format!("CREATE TABLE `{TABLE}` (`id` int NOT NULL AUTO_INCREMENT, `name` varchar(20) DEFAULT NULL, `note` varchar(20) DEFAULT 'filled in', PRIMARY KEY (`id`))"),
    );
    exec_confirmed(&rig.session, &format!("INSERT INTO {TABLE} (name) VALUES ('a'), ('b'), ('c')"));
    rig.visual.simulate_resize(gpui::size(gpui::px(1400.0), gpui::px(850.0)));
    rig.open_restored_table(("tablex", ""), TABLE, "", "");
    rig.wait_structure();
    let (app, tab) = (rig.app.clone(), rig.tab);
    rig.select(1, 1);
    app.update(rig.visual, |this, cx| this.stage_empty_sql_insert(tab, cx));
    assert_eq!(rig.staged_rows(), [2]);
    rig.edit_cell(2, 1, "typed");
    let marks = rig.run_marks();
    rig.apply();
    rig.wait_apply_finished();
    assert_eq!(rig.detail_error(), None);
    assert!(rig.log().is_empty(), "{:?}", rig.log_text());
    assert_eq!(rig.run_marks(), marks, "no re-query");
    let rows = rig.grid_rows();
    assert_eq!(rows.len(), 4, "{rows:?}");
    assert_eq!(rows[2], ["4", "typed", "filled in"].map(String::from), "{rows:?}");
    assert_eq!(rows[3][1], "c");
}

/// A key the server makes that is not a number: a row added with "+" is read back by its uuid.
#[gpui::test]
#[ignore = "needs TABLEX_TEST_PG_URI (container tablex-live-b-pg)"]
fn live_postgresql_reads_back_a_uuid_key_the_server_made(cx: &mut TestAppContext) {
    const TABLE: &str = "tablex_apply_uuid";
    let Ok(uri) = std::env::var("TABLEX_TEST_PG_URI") else {
        eprintln!("skipped: set TABLEX_TEST_PG_URI to a dedicated tablex-live-* container URI");
        return;
    };
    let mut rig = SqlRig::new(cx, ConnectionKind::Postgres, ("dbengine-postgres", "abi-v2"), &uri);
    let _drop = DropScratchTable(rig.session.clone(), TABLE);
    exec_confirmed(&rig.session, &format!("DROP TABLE IF EXISTS {TABLE}"));
    exec_confirmed(&rig.session, &format!("CREATE TABLE {TABLE} (id uuid PRIMARY KEY DEFAULT gen_random_uuid(), name text, note text DEFAULT 'filled in')"));
    exec_confirmed(&rig.session, &format!("INSERT INTO {TABLE} (name) VALUES ('a'), ('b'), ('c')"));
    rig.visual.simulate_resize(gpui::size(gpui::px(1400.0), gpui::px(850.0)));
    rig.open_restored_table(("tablex", "public"), TABLE, "", "");
    rig.wait_structure();
    let (app, tab) = (rig.app.clone(), rig.tab);
    rig.select(0, 1);
    app.update(rig.visual, |this, cx| this.stage_empty_sql_insert(tab, cx));
    assert_eq!(rig.staged_rows(), [1]);
    rig.edit_cell(1, 1, "typed");
    let marks = rig.run_marks();
    rig.apply();
    rig.wait_apply_finished();
    assert_eq!(rig.detail_error(), None);
    assert!(rig.log().is_empty(), "{:?}", rig.log_text());
    assert_eq!(rig.run_marks(), marks, "no re-query");
    let rows = rig.grid_rows();
    assert_eq!(rows.len(), 4, "{rows:?}");
    assert_eq!(rows[1][1], "typed");
    assert_eq!(rows[1][0].len(), 36, "the uuid the server made was read back: {rows:?}");
    assert_ne!(rows[1][0], rows[0][0]);
    assert_eq!(rows[1][2], "filled in", "a default the insert left to the server is read back too: {rows:?}");
    assert_eq!(rows[2][1], "b");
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

/// A table of 90 rows, ids 1..=90, `name` = `row <id>`.
const NINETY_ROWS: &str = "CREATE TABLE events(id INTEGER PRIMARY KEY, name TEXT, created_ms INTEGER); \
     WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 90) \
     INSERT INTO events(name, created_ms) SELECT 'row ' || x, x FROM n;";

/// What Apply must leave alone: the number of runs the tab began, its last statement, the page it is on.
#[derive(Debug, PartialEq)]
struct RunMarks {
    runs: u64,
    last_sql: Option<String>,
    paging: (u64, bool),
}

impl SqlRig<'_> {
    fn run_marks(&self) -> RunMarks {
        let (tab, paging) = (self.tab, self.paging());
        self.app.read_with(self.visual, |this, _| {
            let runtime = this.workspace.runtime(tab).unwrap();
            RunMarks { runs: runtime.query.generation(), last_sql: runtime.last_executed_query.clone(), paging }
        })
    }

    /// The display rows of the staged inserts.
    fn staged_rows(&self) -> Vec<usize> {
        let tab = self.tab;
        self.app.read_with(self.visual, |this, _| this.workspace.runtime(tab).unwrap().grid.staged_rows().to_vec())
    }

    /// The first row of the selection.
    fn selected_row(&self) -> Option<usize> {
        let tab = self.tab;
        self.app.read_with(self.visual, |this, _| {
            this.view(tab).grid_ui.selection.borrow().range.map(|range| range.normalized().start.row)
        })
    }

    fn scroll_offset(&self) -> gpui::Point<gpui::Pixels> {
        let tab = self.tab;
        self.app.read_with(self.visual, |this, _| this.view(tab).grid_scroll.0.borrow().base_handle.offset())
    }

    /// Selects the cell the way a click does.
    fn select(&mut self, row: usize, column: usize) {
        let (app, tab) = (self.app.clone(), self.tab);
        app.update(self.visual, |this, _| this.select_grid_cell(tab, CellPosition { row, column }));
        settle(self.visual);
    }

    /// `(id, name)` of every row of the grid.
    fn id_names(&self) -> Vec<(String, String)> {
        self.grid_rows().into_iter().map(|row| (row[0].clone(), row[1].clone())).collect()
    }
}

fn ninety_rig<'a>(cx: &'a mut TestAppContext, db: &SqliteDb) -> SqlRig<'a> {
    let mut rig = SqlRig::sqlite(cx, db);
    rig.visual.simulate_resize(gpui::size(gpui::px(1400.0), gpui::px(850.0)));
    // A page smaller than the table: the new row (id 91) is outside it, so a reload could not show it.
    rig.set_page_size(50);
    rig.open_restored_table(("main", "main"), "events", "", "");
    rig.wait_structure();
    assert_eq!(rig.rows(), 50);
    rig
}

fn assert_gutter_marks(rig: &mut SqlRig<'_>, row: usize) {
    let mark: &'static str = Box::leak(format!("pending-delete-row-{row}").into_boxed_str());
    rig.wait_rendered(mark);
    let mark = rig.visual.debug_bounds(mark).expect("the gutter");
    assert!(mark.size.width > gpui::px(0.0), "the gutter marks the new row {row}");
}

/// Clone as New Row puts the copy right under the row it was made from, selected. Apply keeps it there: the page is
/// not read again (the run count, the statement and the page stay), the new row's id is read back by its key, and
/// the rows around it, the scroll and the selection do not move.
#[gpui::test]
fn a_cloned_row_sits_under_its_source_row_and_apply_keeps_it_there(cx: &mut TestAppContext) {
    let db = SqliteDb::new(NINETY_ROWS);
    let mut rig = ninety_rig(cx, &db);
    let before = rig.id_names();
    assert_eq!(rig.paging(), (0, true));

    rig.clone_row_from_menu(10, 1);
    assert_eq!(rig.staged_inserts().len(), 1);
    // Right under row 10 (display row 11), selected, and the loaded page is untouched.
    assert_eq!(rig.staged_rows(), [11]);
    assert_eq!(rig.selected_row(), Some(11));
    assert_eq!(rig.rows(), 51);
    assert_gutter_marks(&mut rig, 11);
    let staged = rig.id_names();
    assert_eq!(&staged[..11], &before[..11]);
    assert_eq!(staged[11], (String::new(), String::new()), "a staged row has no stored cells");
    assert_eq!(&staged[12..], &before[11..], "the rows below move down one");
    // Copy reads what the staged row sends, not the row behind it.
    rig.select(11, 1);
    let tsv = rig.app.read_with(rig.visual, |this, _| {
        let selection = this.view(rig.tab).grid_ui.selection.borrow().clone();
        this.selection_as_tsv(rig.tab, &selection)
    });
    assert_eq!(tsv, "row 11");
    let marks = rig.run_marks();
    let scroll = rig.scroll_offset();

    rig.apply();
    rig.wait_apply_finished();
    assert_eq!(rig.detail_error(), None);
    assert!(rig.log().is_empty(), "{:?}", rig.log());
    // The page was not read again, nothing moved.
    assert_eq!(rig.run_marks(), marks, "no re-query");
    assert_eq!(rig.scroll_offset(), scroll);
    assert!(rig.staged_rows().is_empty());
    assert_eq!(rig.selected_row(), Some(11));
    assert_eq!(rig.rows(), 51);
    let after = rig.id_names();
    assert_eq!(&after[..11], &before[..11]);
    assert_eq!(after[11], ("91".to_owned(), "row 11".to_owned()), "the server's id is read back into the row where it was");
    assert_eq!(&after[12..], &before[11..], "the others did not move");
    assert_eq!(db.sql("SELECT count(*) FROM events"), "91");
}

/// An edited cell keeps its new value and the row its place; a deleted row leaves the grid and the others stay; both
/// without reading the page again.
#[gpui::test]
fn apply_changes_edited_and_deleted_rows_in_place(cx: &mut TestAppContext) {
    let db = SqliteDb::new(NINETY_ROWS);
    let mut rig = ninety_rig(cx, &db);
    let before = rig.id_names();
    rig.edit_cell(3, 1, "edited");
    assert_eq!(rig.staged(), (1, 0));
    let marks = rig.run_marks();
    rig.apply();
    rig.wait_apply_finished();
    assert_eq!(rig.run_marks(), marks, "no re-query");
    let after = rig.id_names();
    assert_eq!(after.len(), 50);
    assert_eq!(after[3], ("4".to_owned(), "edited".to_owned()));
    assert_eq!((&after[..3], &after[4..]), (&before[..3], &before[4..]));
    assert_eq!(db.sql("SELECT name FROM events WHERE id = 4"), "edited");

    // A deletion: the row is gone from the page, the others are where they were.
    let before = rig.id_names();
    rig.delete_row(5);
    rig.select(20, 1);
    let marks = rig.run_marks();
    rig.apply();
    rig.wait_apply_finished();
    assert_eq!(rig.run_marks(), marks, "no re-query");
    let after = rig.id_names();
    assert_eq!(after.len(), 49);
    assert_eq!(&after[..5], &before[..5]);
    assert_eq!(&after[5..], &before[6..], "the rows below moved up one");
    assert_eq!(rig.selected_row(), Some(19), "the selection stays on the row it was on");
    assert_eq!(db.sql("SELECT count(*) FROM events WHERE id = 6"), "0");
}

/// A clone, an edit and a deletion applied together: each lands in place.
#[gpui::test]
fn a_mixed_apply_lands_each_change_in_place(cx: &mut TestAppContext) {
    let db = SqliteDb::new(NINETY_ROWS);
    let mut rig = ninety_rig(cx, &db);
    let before = rig.id_names();
    rig.clone_row_from_menu(2, 1);
    assert_eq!(rig.staged_rows(), [3]);
    // An edit and a delete below the staged row: their rows moved down with it.
    rig.edit_cell(5, 1, "five");
    rig.delete_row(7);
    let marks = rig.run_marks();
    rig.apply();
    rig.wait_apply_finished();
    assert_eq!(rig.run_marks(), marks, "no re-query");
    let after = rig.id_names();
    // Display rows before: 0..=2 as loaded, 3 = the clone, 4.. = loaded rows 3..; row 5 = id 5, row 7 = id 7.
    let mut expected = before.clone();
    expected.insert(3, ("91".to_owned(), "row 3".to_owned()));
    expected[5] = ("5".to_owned(), "five".to_owned());
    expected.remove(7);
    assert_eq!(after, expected);
}

/// A table without a key cannot tell its rows apart afterwards: Apply falls back to reading the page again, where
/// it was (the scroll and the selection stay).
#[gpui::test]
fn a_table_without_a_key_reloads_the_page_after_apply(cx: &mut TestAppContext) {
    let db = SqliteDb::new(
        "CREATE TABLE plain(name TEXT, n INTEGER); \
         INSERT INTO plain VALUES ('a', 1), ('b', 2), ('c', 3);",
    );
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.visual.simulate_resize(gpui::size(gpui::px(1400.0), gpui::px(850.0)));
    rig.open_restored_table(("main", "main"), "plain", "", "");
    rig.wait_structure();
    rig.clone_row_from_menu(0, 0);
    assert_eq!(rig.staged_rows(), [1]);
    let marks = rig.run_marks();
    rig.apply();
    rig.wait_apply_finished();
    rig.wait_not_running("the reload after Apply");
    assert_eq!(rig.run_marks().runs, marks.runs + 1, "the page was read again");
    assert_eq!(rig.rows(), 4);
    assert_eq!(db.sql("SELECT count(*) FROM plain"), "4");
}

/// A driver that does not say which id it gave (one that predates the report) cannot be read back by key: Apply reloads
/// the page and keeps the view. Simulated by a table whose generated key the driver does not report.
#[gpui::test]
fn an_id_the_driver_does_not_report_reloads_the_page(cx: &mut TestAppContext) {
    let db = SqliteDb::new(
        "CREATE TABLE tagged(tag TEXT PRIMARY KEY DEFAULT (lower(hex(randomblob(4)))), n INTEGER); \
         INSERT INTO tagged(tag, n) VALUES ('a', 1), ('b', 2);",
    );
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.visual.simulate_resize(gpui::size(gpui::px(1400.0), gpui::px(850.0)));
    rig.open_restored_table(("main", "main"), "tagged", "", "");
    rig.wait_structure();
    // The insert leaves the key to a default expression the driver cannot name: an empty row.
    let (app, tab) = (rig.app.clone(), rig.tab);
    app.update(rig.visual, |this, cx| {
        this.select_grid_cell(tab, CellPosition { row: 0, column: 1 });
        this.stage_empty_sql_insert(tab, cx);
    });
    assert_eq!(rig.staged_rows(), [1]);
    let marks = rig.run_marks();
    rig.apply();
    rig.wait_apply_finished();
    rig.wait_not_running("the reload after Apply");
    assert_eq!(rig.run_marks().runs, marks.runs + 1, "the page was read again");
    assert_eq!(rig.rows(), 3);
    assert_eq!(db.sql("SELECT count(*) FROM tagged"), "3");
}

/// The toolbar's "+" stages an empty row under the current row, selected; its cells are filled in with the inline
/// editor, cell by cell (a cell left empty is left to the server); Apply stores it where it is and reads the id back.
#[gpui::test]
fn the_add_row_button_stages_an_empty_row_under_the_current_row(cx: &mut TestAppContext) {
    let db = SqliteDb::new(NINETY_ROWS);
    let mut rig = ninety_rig(cx, &db);
    let before = rig.id_names();
    rig.select(10, 1);
    click_debug_button(rig.visual, "sql-add-row");
    settle(rig.visual);
    // No dialog: the row is in the grid, under row 10, selected, and sends nothing yet.
    assert!(rig.visual.debug_bounds("document-editor").is_none());
    assert_eq!(rig.staged_rows(), [11]);
    assert_eq!(rig.selected_row(), Some(11));
    assert_eq!(rig.staged_inserts(), [Some(Vec::new())]);
    assert_gutter_marks(&mut rig, 11);
    // Type a value into the name cell, like into any other cell.
    rig.double_click_cell(11, 1);
    assert_eq!(rig.editing(), Some(CellPosition { row: 11, column: 1 }), "the inline editor opens on the new row's cell");
    let editor = rig.app.read_with(rig.visual, |this, _| this.av().grid_ui.inline_edit.as_ref().unwrap().editor.clone());
    editor.as_input().expect("a short value").update_in(rig.visual, |state, window, cx| state.set_value("typed", window, cx));
    rig.app.update_in(rig.visual, |this, window, cx| {
        this.commit_inline_edit(this.active_id(), InlineEditExit::Submit, Some(window), cx);
    });
    settle(rig.visual);
    assert_eq!(
        rig.staged_inserts(),
        [Some(vec![("name".to_owned(), crate::staged_sql::MutationValue::Text("typed".into()))])],
        "only what was typed is sent: the id and the other column are left to the server"
    );
    // Emptying the cell takes the value back out.
    rig.edit_cell(11, 1, "");
    assert_eq!(rig.staged_inserts(), [Some(Vec::new())]);
    rig.edit_cell(11, 1, "typed");

    let marks = rig.run_marks();
    rig.apply();
    rig.wait_apply_finished();
    assert_eq!(rig.detail_error(), None);
    assert_eq!(rig.run_marks(), marks, "no re-query");
    let after = rig.id_names();
    assert_eq!(&after[..11], &before[..11]);
    assert_eq!(after[11], ("91".to_owned(), "typed".to_owned()));
    assert_eq!(&after[12..], &before[11..]);
    assert_eq!(db.sql("SELECT name FROM events WHERE id = 91"), "typed");
}

/// "+" with nothing selected adds the row at the end of the loaded rows.
#[gpui::test]
fn the_add_row_button_without_a_selection_adds_at_the_end(cx: &mut TestAppContext) {
    let db = SqliteDb::new("CREATE TABLE events(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO events(name) VALUES ('a'), ('b'), ('c');");
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.visual.simulate_resize(gpui::size(gpui::px(1400.0), gpui::px(850.0)));
    rig.open_restored_table(("main", "main"), "events", "", "");
    rig.wait_structure();
    assert_eq!(rig.selected_row(), None);
    click_debug_button(rig.visual, "sql-add-row");
    settle(rig.visual);
    assert_eq!(rig.staged_rows(), [3]);
}

/// A staged row can be taken back on its own (Delete Row on it needs no confirmation), the rows below move up, and
/// Discard takes back all of them.
#[gpui::test]
fn a_staged_row_is_taken_back_without_touching_the_rows_around_it(cx: &mut TestAppContext) {
    let db = SqliteDb::new(NINETY_ROWS);
    let mut rig = ninety_rig(cx, &db);
    let before = rig.id_names();
    rig.clone_row_from_menu(10, 1);
    rig.clone_row_from_menu(2, 1);
    // Two staged rows: the first one moved down when the second went in above it.
    assert_eq!(rig.staged_rows(), [3, 12]);
    // The selection is on the new row under row 2; Delete Row takes it back.
    assert_eq!(rig.selected_row(), Some(3));
    rig.app.update_in(rig.visual, |this, window, cx| {
        this.confirm_delete_selected_row(this.active_id(), window, cx);
    });
    settle(rig.visual);
    assert_eq!(rig.staged_rows(), [11], "the other staged row moved up with the rows below");
    assert_eq!(rig.staged_inserts().len(), 1);
    // Discard removes what is left, and the page is as it was.
    click_debug_button(rig.visual, "discard-edit");
    settle(rig.visual);
    assert!(rig.staged_rows().is_empty());
    assert_eq!(rig.id_names(), before);
}

/// A staged row's context menu offers what applies to it: Set NULL on its cells and Discard New Row. Set NULL makes the
/// insert send NULL for the cell.
#[gpui::test]
fn the_context_menu_of_a_staged_row_sets_null_and_discards(cx: &mut TestAppContext) {
    let db = SqliteDb::new(NINETY_ROWS);
    let mut rig = ninety_rig(cx, &db);
    rig.clone_row_from_menu(10, 1);
    assert_eq!(rig.staged_rows(), [11]);
    // Set NULL on the created_ms cell of the staged row.
    rig.select(11, 2);
    rig.app.update_in(rig.visual, |this, window, cx| this.set_context_selection_null(this.active_id(), window, cx));
    settle(rig.visual);
    let sent = rig.staged_inserts().remove(0).unwrap();
    assert!(sent.contains(&("created_ms".to_owned(), crate::staged_sql::MutationValue::Null)), "{sent:?}");
    // The right-click menu on the staged row: two entries, the last one discards the row.
    rig.visual.update(|window, _| window.activate_window());
    let cell: &'static str = "grid-body-cell-11-1";
    rig.wait_rendered(cell);
    let center = rig.visual.debug_bounds(cell).expect("the staged cell is painted").center();
    rig.visual.simulate_event(gpui::MouseDownEvent {
        button: MouseButton::Right,
        position: center,
        modifiers: Default::default(),
        click_count: 1,
        first_mouse: false,
    });
    settle(rig.visual);
    rig.visual.simulate_keystrokes("down down enter");
    settle(rig.visual);
    assert!(rig.staged_rows().is_empty(), "Discard New Row took the row back");
}

/// Double-clicking the gutter of a staged row opens the insert editor on its values (Escape leaves the row as it was);
/// saving the editor replaces that row instead of adding another. Double-clicking a cell edits that cell instead.
#[gpui::test]
fn a_staged_insert_is_edited_as_json_from_its_gutter(cx: &mut TestAppContext) {
    let db = SqliteDb::new(
        "CREATE TABLE events(id INTEGER PRIMARY KEY, name TEXT, created_ms INTEGER); \
         INSERT INTO events(name, created_ms) VALUES ('alpha', 1), ('b', 2), ('c', 3);",
    );
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.visual.simulate_resize(gpui::size(gpui::px(1400.0), gpui::px(850.0)));
    rig.open_restored_table(("main", "main"), "events", "", "");
    rig.wait_structure();
    rig.clone_row_from_menu(0, 1);
    assert_eq!(rig.staged_rows(), [1]);
    let before = rig.staged_inserts();
    // The gutter of the staged row.
    rig.wait_rendered("grid-body-gutter-1");
    let gutter = rig.visual.debug_bounds("grid-body-gutter-1").expect("the gutter is painted").center();
    double_click(rig.visual, gutter);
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
    assert_eq!(rig.staged_rows(), [1], "in the same place");
    // A double-click on a cell opens the cell's own editor.
    rig.double_click_cell(1, 1);
    assert_eq!(rig.editing(), Some(CellPosition { row: 1, column: 1 }));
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

/// Rows deleted in place leave the pages after them where they were: the rows that moved up are still reached by Next.
#[gpui::test]
fn next_after_an_in_place_delete_does_not_skip_the_rows_that_moved_up(cx: &mut TestAppContext) {
    let db = SqliteDb::new(NINETY_ROWS);
    let mut rig = ninety_rig(cx, &db);
    rig.delete_row(0);
    rig.delete_row(1);
    rig.delete_row(2);
    let marks = rig.run_marks();
    rig.apply();
    rig.wait_apply_finished();
    assert_eq!(rig.run_marks(), marks, "no re-query");
    let page = rig.id_names();
    assert_eq!((page.len(), page[0].0.as_str()), (47, "4"));
    // Next: the first row of page 2 is the one after the page's last row (id 50), not three rows further.
    let (app, tab) = (rig.app.clone(), rig.tab);
    app.update(rig.visual, |this, cx| this.page_tab_query(tab, true, cx));
    rig.wait_not_running("the next page");
    let next = rig.id_names();
    assert_eq!(next[0].0, "51", "{:?}", &next[..3]);
    assert_eq!(next.len(), 40);
}

/// The paging follows the rows an Apply deleted and inserted in place: a known table total (90) goes down by the deleted
/// rows and up by the inserted one, and the page still has a next page.
#[gpui::test]
fn apply_in_place_moves_the_known_total_by_the_rows_deleted_and_inserted(cx: &mut TestAppContext) {
    let db = SqliteDb::new(NINETY_ROWS);
    let mut rig = ninety_rig(cx, &db);
    let (app, tab) = (rig.app.clone(), rig.tab);
    let state = |rig: &SqlRig<'_>| {
        rig.app.read_with(rig.visual, |this, _| {
            let pagination = &this.workspace.runtime(tab).unwrap().pagination;
            (pagination.exact_total_count(), pagination.has_next())
        })
    };
    // This driver reports no total for a table page: seed the one a driver that counts would have reported.
    assert_eq!(state(&rig), (None, true));
    app.update(rig.visual, |this, _| this.workspace.runtime_mut(tab).unwrap().pagination.set_driver_page(Some(90), true, true));
    assert_eq!(state(&rig), (Some(90), true));
    rig.delete_row(2);
    rig.delete_row(3);
    rig.apply();
    rig.wait_apply_finished();
    assert_eq!(rig.rows(), 48);
    assert_eq!(state(&rig), (Some(88), true));
    rig.clone_row_from_menu(10, 1);
    rig.apply();
    rig.wait_apply_finished();
    assert_eq!(rig.rows(), 49);
    assert_eq!(state(&rig), (Some(89), true));
    // An edit alone changes neither.
    rig.edit_cell(3, 1, "edited");
    rig.apply();
    rig.wait_apply_finished();
    assert_eq!(state(&rig), (Some(89), true));
    // Next starts after the rows the page still shows of the first 50 (the clone is not one of them): the table has
    // 89 rows, so the second page ends the paging.
    app.update(rig.visual, |this, cx| this.page_tab_query(tab, true, cx));
    rig.wait_not_running("the next page");
    assert_eq!(rig.id_names().len(), 89 - 48);
    assert!(!state(&rig).1);
}

/// The export flow (the grid's Export entries) with a staged row among the rows: the files hold the stored rows only,
/// for the whole page and for a selection that spans the staged row.
#[gpui::test]
fn exporting_a_page_with_a_staged_row_writes_the_stored_rows_only(cx: &mut TestAppContext) {
    use super::results::export::ContextExportFormat;
    let db = SqliteDb::new(NINETY_ROWS);
    let mut rig = ninety_rig(cx, &db);
    rig.clone_row_from_menu(10, 1);
    assert_eq!(rig.staged_rows(), [11]);
    let (app, tab) = (rig.app.clone(), rig.tab);
    app.update(rig.visual, |this, _| {
        this.set_staged_insert_value(tab, 11, "name", Some(MutationValue::Text("STAGED-ROW".into()))).unwrap();
    });
    let dir = std::env::temp_dir().join(format!("tablex-staged-export-{}", uuid::Uuid::new_v4()));
    app.update(rig.visual, |this, _| std::sync::Arc::make_mut(&mut this.settings).results.export.folder = dir.display().to_string());
    let export = |rig: &mut SqlRig<'_>, format: ContextExportFormat, extension: &str, whole_page: bool| -> String {
        let _ = std::fs::remove_dir_all(&dir);
        rig.app.update_in(rig.visual, |this, window, cx| this.export_context_selection(this.active_id(), format, whole_page, window, cx));
        rig.visual.run_until_parked();
        let file = std::fs::read_dir(&dir)
            .unwrap_or_else(|error| panic!("the export folder: {error}"))
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == extension))
            .unwrap_or_else(|| panic!("a .{extension} file in the export folder"));
        std::fs::read_to_string(file).unwrap()
    };
    // The whole page: 50 stored rows and the header, not the 51st (the staged one).
    let csv = export(&mut rig, ContextExportFormat::CsvWithHeaders, "csv", true);
    assert_eq!(csv.lines().count(), 51, "{csv}");
    assert!(!csv.contains("STAGED-ROW"), "{csv}");
    let json: serde_json::Value = serde_json::from_str(&export(&mut rig, ContextExportFormat::Json, "json", true)).unwrap();
    assert_eq!(json.as_array().unwrap().len(), 50);
    assert!(!json.to_string().contains("STAGED-ROW"));
    let sql = export(&mut rig, ContextExportFormat::Sql, "sql", true);
    assert_eq!(sql.matches("(\"id\", \"name\", \"created_ms\")").count(), 1, "{sql}");
    assert_eq!(sql.matches("\n(").count(), 50, "{sql}");
    assert!(!sql.contains("STAGED-ROW"), "{sql}");
    // A selection from row 10 to 12 spans the staged row (display row 11): the two stored rows around it.
    rig.select(10, 0);
    app.update(rig.visual, |this, _| {
        let range = crate::grid::CellRange { start: CellPosition { row: 10, column: 0 }, end: CellPosition { row: 12, column: 2 } };
        this.view(tab).grid_ui.selection.borrow_mut().range = Some(range);
    });
    let csv = export(&mut rig, ContextExportFormat::Csv, "csv", false);
    assert_eq!(csv.lines().collect::<Vec<_>>(), ["id,name,created_ms", "11,row 11,11", "12,row 12,12"], "{csv}");
    // The staged row is still staged and the page was not read again.
    assert_eq!(rig.staged_rows(), [11]);
    let _ = std::fs::remove_dir_all(dir);
}

/// A deletion above the top of the view does not move what the user is looking at: the row at the top stays there.
#[gpui::test]
fn deleting_rows_above_the_view_keeps_the_top_row_in_place(cx: &mut TestAppContext) {
    let db = SqliteDb::new(NINETY_ROWS);
    let mut rig = ninety_rig(cx, &db);
    let (app, tab) = (rig.app.clone(), rig.tab);
    let row_height = crate::theme::ROW_HEIGHT;
    // Scrolled to row 12, a little into it.
    app.update(rig.visual, |this, _| {
        this.view(tab).grid_scroll.0.borrow().base_handle.set_offset(gpui::point(gpui::px(0.0), gpui::px(-(12.0 * row_height + 5.0))));
    });
    settle(rig.visual);
    // Scrolling down loads the next rows, and no row is deleted while a query runs.
    wait_until(rig.visual, "the next rows", |visual| app.read_with(visual, |this, _| this.workspace.runtime(tab).unwrap().query.can_run()));
    rig.delete_row(2);
    rig.delete_row(3);
    rig.apply();
    rig.wait_apply_finished();
    // The page is read again after the save, and the view moves with it.
    wait_until(rig.visual, "the view to move", |visual| {
        app.read_with(visual, |this, _| (f32::from(this.view(tab).grid_scroll.0.borrow().base_handle.offset().y) + 12.0 * row_height + 5.0).abs() > 0.5)
    });
    let offset = rig.scroll_offset();
    // Row 12 (id 13) was at the top; two rows above it are gone, so it is row 10 now, still 5 px in.
    let top = -f32::from(offset.y);
    assert_eq!((top / row_height) as usize, 10, "{top}");
    assert!((top - 10.0 * row_height - 5.0).abs() < 0.5, "{top}");
    assert_eq!(rig.id_names()[10].0, "13");
}

/// Copying a selection that includes a staged row copies what the row sends (a column left to the server is empty); an
/// export skips the staged row, a copy keeps it.
#[gpui::test]
fn copy_reads_the_values_of_a_staged_row_and_export_leaves_it_out(cx: &mut TestAppContext) {
    let db = SqliteDb::new(NINETY_ROWS);
    let mut rig = ninety_rig(cx, &db);
    rig.clone_row_from_menu(10, 1);
    assert_eq!(rig.staged_rows(), [11]);
    let (app, tab) = (rig.app.clone(), rig.tab);
    let range = crate::grid::CellRange {
        start: CellPosition { row: 10, column: 0 },
        end: CellPosition { row: 12, column: 2 },
    };
    app.read_with(rig.visual, |this, _| {
        // A copy: the loaded rows and the staged one between them (no id, the name and the date it was cloned with).
        let copy = this.collect_copy_context_rows(tab, range, usize::MAX, false).expect("a copy including a staged row");
        let texts: Vec<Vec<String>> = copy.rows.iter().map(|row| row.iter().map(|cell| cell.plain_text().to_owned()).collect()).collect();
        assert_eq!(texts.len(), 3);
        assert_eq!(texts[0], ["11", "row 11", "11"]);
        assert_eq!(texts[1], ["", "row 11", "11"], "the staged row: the id is left to the server");
        assert_eq!(texts[2], ["12", "row 12", "12"]);
        // Copy as SQL INSERT: what Apply sends, so the id the server fills is left out of the staged row's columns.
        let insert = copy.format(CopyFormat::SqlInsert).expect("an INSERT including a staged row");
        let inserts: Vec<&str> = insert.split('\n').collect();
        assert_eq!(inserts.len(), 6, "{insert}");
        assert!(inserts[0].ends_with("(\"id\", \"name\", \"created_ms\") VALUES"), "{insert}");
        assert_eq!(inserts[1], "(11, 'row 11', 11);");
        assert!(inserts[2].ends_with("(\"name\", \"created_ms\") VALUES"), "{insert}");
        assert_eq!(inserts[3], "('row 11', 11);", "the staged row has no id and no ''");
        assert_eq!(inserts[5], "(12, 'row 12', 12);");
        // An export: what is stored.
        let export = this.collect_copy_context_rows(tab, range, usize::MAX, true).expect("an export");
        let texts: Vec<Vec<String>> = export.rows.iter().map(|row| row.iter().map(|cell| cell.plain_text().to_owned()).collect()).collect();
        assert_eq!(texts, [["11", "row 11", "11"], ["12", "row 12", "12"]]);
        // The whole page, as Export Page asks.
        let page = crate::grid::CellRange {
            start: CellPosition { row: 0, column: 0 },
            end: CellPosition { row: this.grid(tab).row_count() - 1, column: 2 },
        };
        assert_eq!(this.collect_copy_context_rows(tab, page, usize::MAX, true).unwrap().rows.len(), 50);
        assert_eq!(this.collect_copy_context_rows(tab, page, usize::MAX, false).unwrap().rows.len(), 51);
    });
    // A cell the user sets to NULL stays NULL in the INSERT; the other formats keep reading the unset id as empty.
    rig.select(11, 2);
    rig.app.update_in(rig.visual, |this, window, cx| this.set_context_selection_null(this.active_id(), window, cx));
    settle(rig.visual);
    app.read_with(rig.visual, |this, _| {
        let copy = this.collect_copy_context_rows(tab, range, usize::MAX, false).unwrap();
        let insert = copy.format(CopyFormat::SqlInsert).unwrap();
        assert!(insert.contains("(\"name\", \"created_ms\") VALUES\n('row 11', NULL);"), "{insert}");
        assert_eq!(copy.format(CopyFormat::Csv).unwrap().lines().nth(1).unwrap(), "\"\",row 11,", "{insert}");
    });
}

/// CQL orders by no column a user picks, yet its rows are deleted and cloned like any table's (the rig's SQLite stands in for
/// the server: what is offered is decided by the connection's kind).
#[gpui::test]
fn a_cassandra_row_can_be_deleted_and_cloned_though_cql_cannot_sort_it(cx: &mut TestAppContext) {
    let db = SqliteDb::new("CREATE TABLE codes(code TEXT PRIMARY KEY, label TEXT); INSERT INTO codes VALUES ('a', 'x');");
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.open_restored_table(("main", "main"), "codes", "", "");
    rig.wait_structure();
    let (app, tab, key) = (rig.app.clone(), rig.tab, rig.key.clone());
    app.update(rig.visual, |this, _| {
        this.saved_connections.iter_mut().find(|saved| saved.matches_id(&key)).unwrap().kind = ConnectionKind::Cassandra;
        assert!(!this.sql_table_sortable(tab));
        assert!(this.prepare_sql_delete(tab, 0).is_ok(), "{:?}", this.prepare_sql_delete(tab, 0).err());
        assert!(this.prepare_sql_clone(tab, 0).is_ok(), "{:?}", this.prepare_sql_clone(tab, 0).err());
    });
}
