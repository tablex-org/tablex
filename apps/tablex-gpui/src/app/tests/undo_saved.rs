// Undo of a save (`results/undo_saved.rs`): what an Apply or a Commit of the grid stored is put back.

impl SqlRig<'_> {
    /// Opens the dialog of "Undo Save" and waits for the look at the rows before it.
    fn open_undo_save(&mut self) {
        self.app.update_in(self.visual, |this, window, cx| this.open_undo_save_of_active_tab(window, cx));
        wait_until(self.visual, "the undo dialog", |visual| visual.debug_bounds("undo-save-body").is_some());
    }

    fn confirm_undo_save(&mut self) {
        self.visual.simulate_keystrokes("enter");
        settle(self.visual);
        self.wait_apply_finished_or_error();
        self.wait_not_running("the reload after the undo");
    }

    fn can_undo_save(&self) -> bool {
        let tab = self.tab;
        self.app.read_with(self.visual, |this, _| this.last_save(tab).is_some())
    }

    fn undo_script(&self) -> String {
        let tab = self.tab;
        self.app.read_with(self.visual, |this, _| this.undo_save_script(tab, this.last_save(tab).expect("a save to undo")).0)
    }
}

#[gpui::test]
fn undoing_a_save_puts_back_edits_added_and_deleted_rows(cx: &mut TestAppContext) {
    let db = SqliteDb::new(EDIT_ITEMS_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.open_table("items");
    let before = db.sql(ITEMS_DUMP);
    assert!(!rig.can_undo_save(), "nothing was saved yet");

    rig.edit_cell(0, 1, "o'hara");
    rig.edit_cell(0, 2, "10");
    rig.stage_insert(r#"{"name":"new","qty":7}"#);
    rig.delete_row(2);
    assert!(!rig.can_undo_save(), "staged is not saved");
    rig.apply();
    rig.wait_apply_finished();
    rig.wait_not_running("the reload after Apply");
    assert_eq!(db.sql(ITEMS_DUMP), "1:o'hara:10|2:b:2|4:new:7");
    assert!(rig.can_undo_save());
    assert_eq!(
        rig.undo_script(),
        "INSERT INTO \"items\" (\"id\", \"name\", \"qty\") VALUES (3, 'c', 3);\nDELETE FROM \"items\" WHERE \"id\" = 4;\nUPDATE \"items\" SET \"name\" = 'a', \"qty\" = 1 WHERE \"id\" = 1;"
    );

    rig.open_undo_save();
    assert!(rig.visual.debug_bounds("undo-save-changed").is_none(), "nobody changed the rows since");
    assert!(rig.visual.debug_bounds("undo-save-blocked").is_none());
    assert_ne!(db.sql(ITEMS_DUMP), before, "nothing is sent before the answer");
    rig.confirm_undo_save();
    assert_eq!(rig.detail_error(), None, "{:?}", rig.log_text());
    assert_eq!(db.sql(ITEMS_DUMP), before);
    assert_eq!(rig.rows(), 3);
    assert!(!rig.can_undo_save(), "a save is undone once");
}

#[gpui::test]
fn saves_are_undone_one_by_one_the_newest_first(cx: &mut TestAppContext) {
    let db = SqliteDb::new(EDIT_ITEMS_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.open_table("items");
    for name in ["first", "second"] {
        rig.edit_cell(0, 1, name);
        rig.apply();
        rig.wait_apply_finished();
        rig.wait_not_running("the reload after Apply");
    }
    for name in ["first", "a"] {
        rig.open_undo_save();
        rig.confirm_undo_save();
        assert_eq!(db.sql("SELECT name FROM items WHERE id = 1"), name);
    }
    assert!(!rig.can_undo_save());
}

#[gpui::test]
fn a_row_changed_since_the_save_is_named_before_it_is_overwritten(cx: &mut TestAppContext) {
    let db = SqliteDb::new(EDIT_ITEMS_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.open_table("items");
    rig.edit_cell(0, 1, "mine");
    rig.apply();
    rig.wait_apply_finished();
    rig.wait_not_running("the reload after Apply");
    db.sql("UPDATE items SET name = 'theirs' WHERE id = 1");

    rig.open_undo_save();
    assert!(rig.visual.debug_bounds("undo-save-changed").is_some());
    // Cancel keeps both the row and the save.
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    assert_eq!(db.sql("SELECT name FROM items WHERE id = 1"), "theirs");
    assert!(rig.can_undo_save());
}

#[gpui::test]
fn an_undo_the_server_refuses_changes_nothing_and_can_be_tried_again(cx: &mut TestAppContext) {
    let db = SqliteDb::new(EDIT_ITEMS_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.open_table("items");
    rig.edit_cell(0, 1, "mine");
    rig.delete_row(2);
    rig.apply();
    rig.wait_apply_finished();
    rig.wait_not_running("the reload after Apply");
    db.sql("INSERT INTO items (id, name, qty) VALUES (3, 'other', 0)");

    rig.open_undo_save();
    assert!(rig.visual.debug_bounds("undo-save-changed").is_some(), "the key is taken again");
    rig.confirm_undo_save();
    assert!(rig.detail_error().is_some_and(|error| error.contains("could not be undone")), "{:?}", rig.detail_error());
    assert_eq!(db.sql(ITEMS_DUMP), "1:mine:1|2:b:2|3:other:0", "all of it or nothing");
    assert!(rig.can_undo_save());

    db.sql("DELETE FROM items WHERE id = 3");
    rig.open_undo_save();
    rig.confirm_undo_save();
    assert_eq!(db.sql(ITEMS_DUMP), "1:a:1|2:b:2|3:c:3");
}

#[gpui::test]
fn the_footer_offers_the_undo_only_while_nothing_is_staged(cx: &mut TestAppContext) {
    let db = SqliteDb::new(EDIT_ITEMS_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.open_table("items");
    assert!(rig.visual.debug_bounds("undo-save").is_none());
    rig.edit_cell(0, 1, "mine");
    rig.apply();
    rig.wait_apply_finished();
    rig.wait_not_running("the reload after Apply");
    assert!(rig.visual.debug_bounds("undo-save").is_some());
    assert!(rig.visual.debug_bounds("discard-edit").is_none());
    rig.edit_cell(0, 1, "more");
    settle(rig.visual);
    assert!(rig.visual.debug_bounds("undo-save").is_none());
    assert!(rig.visual.debug_bounds("discard-edit").is_some());
}

#[test]
fn a_saved_value_is_recognised_in_the_forms_servers_write_it() {
    use super::results::undo_saved::same_value;
    for (saved, held, kind) in [
        ("5", "5.00", "numeric(8,2)"),
        ("-0.50", "-.5", "decimal"),
        ("1e3", "1000", "double precision"),
        ("true", "t", "boolean"),
        ("1", "true", "bit"),
        (r#"{"a":1,"b":[2]}"#, r#"{"b": [2], "a": 1}"#, "jsonb"),
        ("2024-01-02", "2024-01-02 00:00:00", "datetime"),
        ("2024-01-02T03:04:05", "2024-01-02 03:04:05.000", "timestamp"),
        ("2024-01-02 03:04+07", "2024-01-01 20:04:00+00", "timestamp with time zone"),
        ("ab", "ab   ", "char(5)"),
        ("0xAB", "0xab", "varbinary(4)"),
        ("6F9619FF-8B86-D011-B42D-00C04FC964FF", "6f9619ff-8b86-d011-b42d-00c04fc964ff", "uuid"),
    ] {
        assert!(same_value(saved, held, kind), "{saved} and {held} ({kind})");
    }
    for (saved, held, kind) in [
        ("5", "5.01", "numeric"),
        ("007", "7", "varchar(10)"),
        ("a", "A", "text"),
        ("true", "f", "boolean"),
        ("2024-01-02", "2024-01-02 00:00:01", "datetime"),
        (r#"{"a":1}"#, r#"{"a":2}"#, "json"),
    ] {
        assert!(!same_value(saved, held, kind), "{saved} and {held} ({kind})");
    }
}

mod undo_saved_steps {
    use super::super::results::undo_saved::{documents_changed_since, mongo_steps, statement_of, steps_of, Opposite, Reversed};
    use crate::app::results::copy::SqlTarget;
    use crate::mongo_result::{PendingMongoMutation, STAGED_OPERATION_ID};
    use engine_driver_api::sql::SqlRowChange;
    use engine_driver_api::MutationRequest;
    use serde_json::{json, Map, Value};

    /// A driver that reports a key per change, not per insert: no key is taken from it, so no other row is deleted.
    #[test]
    fn keys_that_do_not_match_the_inserts_delete_nothing() {
        let key = |id: &str| json!({"_id": id}).as_object().cloned().unwrap();
        let reversed = Reversed {
            opposites: vec![Opposite::Blocked("an edit".into()), Opposite::DeleteAdded { given: Map::new() }],
            key_columns: vec![crate::catalog::CatalogColumn { name: "_id".into(), data_type: "keyword".into(), primary_key: true, ..Default::default() }],
            nulls_left_out: false,
        };
        let (steps, blocked) = steps_of(&reversed, |_| true, &[key("d1"), key("made")]);
        assert_eq!((steps.len(), blocked.len()), (0, 2));
        let (steps, blocked) = steps_of(&reversed, |_| true, &[key("made")]);
        assert_eq!((steps.len(), blocked.len()), (1, 1));
        assert_eq!(steps[0].change.key, key("made"));
    }

    fn request(kind: &str, identity: Value, payload: Value) -> MutationRequest {
        MutationRequest { operation_id: STAGED_OPERATION_ID, kind: kind.into(), database: Some("shop".into()), object: Some("orders".into()), identity, payload }
    }

    fn update(row: usize, field: &str, value: Value) -> PendingMongoMutation {
        PendingMongoMutation::Update { request: request("update", json!({"_id": row}), json!({"$set": {field: value.clone()}})), row, field: field.into(), value, display_text: String::new() }
    }

    fn unset(row: usize, field: &str) -> PendingMongoMutation {
        PendingMongoMutation::Unset { request: request("update", json!({"_id": row}), json!({"$unset": {field: ""}})), row, field: field.into() }
    }

    fn delete(row: usize) -> PendingMongoMutation {
        PendingMongoMutation::Delete { request: request("delete", json!({"_id": row}), json!({})), row }
    }

    fn documents() -> std::collections::HashMap<usize, Map<String, Value>> {
        [(1, json!({"_id": 1, "z": "old", "a": 5})), (2, json!({"_id": 2, "b": true}))].into_iter().map(|(row, document)| (row, document.as_object().unwrap().clone())).collect()
    }

    #[test]
    fn documents_go_back_to_what_they_were_the_last_change_first() {
        let insert = PendingMongoMutation::Insert { request: request("insert", json!({}), json!({"_id": 9, "n": 1})), document: json!({"n": 1}) };
        let sent = [update(1, "z", json!("one")), update(1, "z", json!("two")), update(1, "new", json!(1)), unset(1, "a"), insert, delete(2)];
        let (steps, blocked) = mongo_steps(&sent, &documents(), true);
        assert!(blocked.is_empty(), "{blocked:?}");
        let sent_back: Vec<_> = steps.iter().map(|step| (step.request.kind.as_str(), step.request.identity.clone(), step.request.payload.clone())).collect();
        assert_eq!(
            sent_back,
            [
                ("insert", json!({}), json!({"_id": 2, "b": true})),
                ("delete", json!({"_id": 9}), json!({})),
                ("update", json!({"_id": 1}), json!({"$set": {"a": 5, "z": "old"}, "$unset": {"new": ""}})),
            ]
        );
        // The fields keep their order in a document that comes back.
        let (steps, _) = mongo_steps(&[delete(1)], &documents(), true);
        assert_eq!(steps[0].request.payload.to_string(), r#"{"_id":1,"z":"old","a":5}"#);

        let now = |document: Value| document.as_object().unwrap().clone();
        let (steps, _) = mongo_steps(&[update(1, "z", json!("one")), update(1, "z", json!("two")), unset(1, "a")], &documents(), true);
        assert!(documents_changed_since(&steps, &[now(json!({"_id": 1, "z": "two"}))]).is_empty());
        assert_eq!(documents_changed_since(&steps, &[now(json!({"_id": 1, "z": "three", "a": 6}))]).len(), 2);
        assert_eq!(documents_changed_since(&steps, &[]).len(), 1);
    }

    #[test]
    fn what_the_page_did_not_hold_is_said_not_guessed() {
        let sent = [update(1, "z", json!("one")), delete(3)];
        let (steps, blocked) = mongo_steps(&sent, &documents(), true);
        assert_eq!((steps.len(), blocked.len()), (1, 1));
        let (steps, blocked) = mongo_steps(&sent, &documents(), false);
        assert_eq!((steps.len(), blocked.len()), (0, 2), "a projection may hide a field");
    }

    #[test]
    fn a_store_without_sql_says_what_is_done() {
        let change = |change: Value| serde_json::from_value::<SqlRowChange>(change).unwrap();
        let mut target = SqlTarget::POSTGRES;
        let types = |name: &str| if name == "id" { "integer".to_owned() } else { "text".to_owned() };
        let edit = change(json!({"op": "update", "key": {"id": 1}, "values": {"note": null, "name": "it's"}, "original": {"extra": "x"}, "remove": ["extra"]}));
        assert_eq!(statement_of(&edit, target, "\"t\"", &types), "UPDATE \"t\" SET \"note\" = NULL, \"name\" = 'it''s' WHERE \"id\" = 1;");
        target.dialect.partiql = true;
        assert_eq!(statement_of(&edit, target, "\"t\"", &types), "Change id = 1: note = NULL, name = it's, remove extra");
    }
}

// --- live: every kind whose rows are edited in the grid --------------------------------------
//
//   TABLEX_TEST_<KIND>_URI=… cargo nextest run -p tablex-gpui --run-ignored only live_undo_save

/// The grid's rows as `column=text`, in no order of the server's. `volatile` columns change on every write.
fn undo_rows(rig: &SqlRig<'_>, volatile: &[&str]) -> Vec<String> {
    let names: Vec<String> = rig.app.read_with(rig.visual, |this, _| (0..this.active_grid().column_count()).filter_map(|at| this.active_grid().column_name(at).map(str::to_owned)).collect());
    let mut rows: Vec<String> = rig
        .grid_rows()
        .iter()
        .map(|row| {
            let mut cells: Vec<String> = names.iter().zip(row).filter(|(name, _)| !volatile.contains(&name.as_str())).map(|(name, text)| format!("{name}={text}")).collect();
            cells.sort();
            cells.join("|")
        })
        .collect();
    rows.sort();
    rows
}

/// Edits the row whose `key` reads `1` (`edits`: column, text), adds `insert`, deletes the row whose key reads `2`, saves, and undoes
/// the save: the rows are then what they were.
fn undo_round_trip(rig: &mut SqlRig<'_>, key: &str, rows: [&str; 2], edits: &[(&str, &str)], insert: &str, volatile: &[&str]) {
    rig.visual.simulate_resize(gpui::size(gpui::px(1600.0), gpui::px(850.0)));
    let before = undo_rows(rig, volatile);
    let row_of = |rig: &SqlRig<'_>, id: &str| search_cells(rig, key).iter().position(|cell| cell == id).unwrap_or_else(|| panic!("no row {id}: {before:?}"));
    for (column, text) in edits {
        let (row, column) = (row_of(rig, rows[0]), ca_column(rig, column));
        rig.edit_cell(row, column, text);
    }
    assert_eq!(rig.staged(), (edits.len(), 0), "{:?}", rig.detail_error());
    rig.stage_insert(insert);
    assert_eq!(rig.staged(), (edits.len(), 1), "the insert: {:?}", rig.detail_error());
    let row = row_of(rig, rows[1]);
    let refused = rig.app.read_with(rig.visual, |this, _| this.prepare_sql_delete(this.active_id(), row).err().map(|error| error.to_string()));
    assert_eq!(refused, None);
    rig.delete_row(row);
    assert_eq!(rig.staged(), (edits.len(), 2), "{:?}", rig.detail_error());
    rig.apply();
    rig.wait_apply_finished_or_error();
    rig.wait_not_running("the reload after Apply");
    assert!(rig.log().is_empty(), "{:?} {:?}", rig.detail_error(), rig.log_text());
    let saved = undo_rows(rig, volatile);
    assert_ne!(saved, before);
    eprintln!("--- saved ---\n{}\n--- undo ---\n{}", saved.join("\n"), rig.undo_script());

    rig.open_undo_save();
    let told: Vec<_> = ["undo-save-changed", "undo-save-blocked"].into_iter().filter(|part| rig.visual.debug_bounds(part).is_some()).collect();
    let blocked = rig.app.read_with(rig.visual, |this, _| this.last_save(this.active_id()).map(|saved| saved.blocked.clone()));
    assert!(told.is_empty(), "nobody changed the rows, and all of it can be undone: {told:?} {blocked:?}");
    rig.confirm_undo_save();
    assert_eq!(rig.detail_error(), None, "{:?}", rig.log_text());
    assert_eq!(undo_rows(rig, volatile), before);
}

/// Generate Value on the row whose `key` reads `row`, saved and read back: a server takes the current time, the date and the ids as they
/// are written, and gives the same moment back.
fn generate_round_trip(rig: &mut SqlRig<'_>, key: &str, row: &str, times: &[&str], date: Option<&str>, text: &str) {
    use crate::app::results::context_menu::GenerateKind::{self, *};
    let mut wanted: Vec<(&str, GenerateKind)> = Vec::new();
    for time in times {
        // `name:s`: a column of whole seconds, which refuses the milliseconds.
        match time.strip_suffix(":s") {
            Some(seconds) => wanted.push((seconds, CurrentDateTime)),
            None => wanted.extend([(*time, CurrentDateTime), (*time, CurrentDateTimeMillis)]),
        }
    }
    wanted.extend(date.map(|date| (date, CurrentDate)));
    wanted.extend([UnixSeconds, UnixMillis, Uuid, UuidV7, UuidPlain, UuidV7Plain].map(|kind| (text, kind)));
    for (column, kind) in wanted {
        let at = ca_column(rig, column);
        let on = search_cells(rig, key).iter().position(|cell| cell == row).expect("the row");
        let staged = rig.app.update(rig.visual, |this, cx| {
            let tab = this.active_id();
            this.view_mut(tab).grid_ui.selection.borrow_mut().select(CellPosition { row: on, column: at });
            this.generate_context_selection(tab, kind, cx)
        });
        assert_eq!(staged, Ok((1, 0)), "{column} {kind:?}");
        let sent = rig.app.read_with(rig.visual, |this, _| this.pending_cell_text(this.active_id(), CellPosition { row: on, column: at }).unwrap().to_string());
        rig.apply();
        rig.wait_apply_finished_or_error();
        rig.wait_not_running("the reload after Apply");
        assert!(rig.log().is_empty(), "{column} {kind:?} {sent}: {:?} {:?}", rig.detail_error(), rig.log_text());
        let on = search_cells(rig, key).iter().position(|cell| cell == row).expect("the row");
        let held = search_cells(rig, column)[on].clone();
        eprintln!("generated {column} {kind:?}: sent {sent}, holds {held}");
        match kind {
            CurrentDateTime | CurrentDateTimeMillis => {
                let digits: String = held.chars().take(19).map(|c| if c == 'T' { ' ' } else { c }).collect();
                let held_at = chrono::NaiveDateTime::parse_from_str(&digits, "%Y-%m-%d %H:%M:%S").unwrap_or_else(|_| panic!("a time: {held}"));
                let off = (chrono::Utc::now().naive_utc() - held_at).num_seconds().abs();
                assert!(off < 300, "{column} {kind:?}: sent {sent}, holds {held}");
            }
            CurrentDate => assert!(held.starts_with(&sent), "{held}"),
            _ => assert_eq!(held, sent),
        }
    }
}

/// A scratch table of `types` (`(column, type, value of row 1, of row 2)`) after its key, and the round trip on it.
struct UndoTable {
    kind: ConnectionKind,
    driver: (&'static str, &'static str),
    env: &'static str,
    /// The schema the tab names; its database is the URI's.
    schema: Option<&'static str>,
    key: &'static str,
    create: &'static str,
    rows: &'static str,
    edits: &'static [(&'static str, &'static str)],
    insert: &'static str,
    volatile: &'static [&'static str],
    /// The columns Generate Value is tried on: date-time, date, text.
    generate: (&'static [&'static str], &'static str, &'static str),
}

fn live_undo(cx: &mut TestAppContext, table: &UndoTable) {
    let Some(uri) = vc_uri(table.env) else { return };
    let mut rig = nav_rig(cx, table.kind, table.driver, &uri);
    try_exec(&rig.session, "DROP TABLE undo_save_t");
    exec_confirmed(&rig.session, table.create);
    for row in table.rows.split(";;") {
        exec_confirmed(&rig.session, row);
    }
    rig.open_table_in(&vc_database(&uri), table.schema, if table.key == "ID" { "UNDO_SAVE_T" } else { "undo_save_t" });
    undo_round_trip(&mut rig, table.key, ["1", "2"], table.edits, table.insert, table.volatile);
    generate_round_trip(&mut rig, table.key, "1", table.generate.0, Some(table.generate.1), table.generate.2);
    try_exec(&rig.session, "DROP TABLE undo_save_t");
}

macro_rules! live_undo_tests {
    ($($name:ident($env:literal) $table:expr;)*) => {$(
        #[gpui::test]
        #[ignore = concat!("needs ", $env)]
        fn $name(cx: &mut TestAppContext) {
            live_undo(cx, &UndoTable { env: $env, ..$table });
        }
    )*};
}

const UNDO_MYSQL: UndoTable = UndoTable {
    kind: ConnectionKind::Mysql,
    driver: ("dbengine-mysql", "abi-v2"),
    env: "",
    schema: None,
    key: "id",
    create: "CREATE TABLE undo_save_t (id int AUTO_INCREMENT PRIMARY KEY, name varchar(40), price decimal(10,2), day date, seen datetime(3), ok tinyint(1), raw varbinary(8), doc json, twice decimal(12,2) GENERATED ALWAYS AS (price * 2) STORED)",
    rows: "INSERT INTO undo_save_t (name, price, day, seen, ok, raw, doc) VALUES ('a\\'b\\\\c', 1.50, '2024-01-31', '2024-01-31 10:20:30.125', 1, 0x00ff, '{\"a\": 1}'), ('two', NULL, NULL, '2024-02-01 00:00:00', 0, 0xdeadbeef, '[1, 2]')",
    edits: &[("name", "new"), ("price", "7.25"), ("day", "2025-02-03"), ("ok", "0"), ("raw", "0x0102"), ("doc", "{\"b\": 2}")],
    insert: r#"{"name":"added","price":3}"#,
    volatile: &[],
    generate: (&["seen"], "day", "name"),
};

live_undo_tests! {
    live_undo_save_postgres("TABLEX_TEST_PG_URI") UndoTable {
        kind: ConnectionKind::Postgres,
        edits: &[("name", "new"), ("price", "7.25"), ("day", "2025-02-03"), ("ok", "false"), ("raw", "\\x0102"), ("doc", "{\"b\": 2}"), ("tags", "{3}")],
        driver: ("dbengine-postgres", "abi-v2"),
        schema: Some("public"),
        create: "CREATE TABLE undo_save_t (id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY, name text, price numeric(10,2), day date, seen timestamptz, ok boolean, raw bytea, doc jsonb, tags int[], twice int GENERATED ALWAYS AS (id * 2) STORED)",
        rows: "INSERT INTO undo_save_t (name, price, day, seen, ok, raw, doc, tags) VALUES (E'a''b\\\\c', 1.50, '2024-01-31', '2024-01-31 10:20:30.125+00', true, '\\x00ff', '{\"a\": 1}', '{1,2}'), ('two', NULL, NULL, '2024-02-01 00:00:00+07', false, '\\xdeadbeef', '[1, 2]', '{}')",
        ..UNDO_MYSQL
    };
    live_undo_save_mysql("TABLEX_TEST_MYSQL_URI") UNDO_MYSQL;
    live_undo_save_mariadb("TABLEX_TEST_MARIADB_URI") UndoTable { kind: ConnectionKind::Mariadb, driver: ("dbengine-mariadb", "abi-v2"), ..UNDO_MYSQL };
    live_undo_save_clickhouse("TABLEX_TEST_CLICKHOUSE_URI") UndoTable {
        kind: ConnectionKind::Clickhouse,
        driver: CLICKHOUSE_DRIVER,
        create: "CREATE TABLE undo_save_t (id Int32, name String, price Nullable(Decimal(10,2)), day Nullable(Date), ok Bool, seen DateTime64(3, 'Asia/Bangkok') DEFAULT '2024-01-31 10:20:30.125', plain DateTime DEFAULT '2024-01-31 10:20:30', twice Int64 MATERIALIZED id * 2) ENGINE = MergeTree ORDER BY id",
        rows: "INSERT INTO undo_save_t (id, name, price, day, ok) VALUES (1, 'a\\'b\\\\c', 1.50, '2024-01-31', true), (2, 'two', NULL, NULL, false)",
        edits: &[("name", "new"), ("price", "7.25"), ("day", "2025-02-03"), ("ok", "false")],
        insert: r#"{"id":3,"name":"added","ok":true}"#,
        generate: (&["seen", "plain:s"], "day", "name"),
        ..UNDO_MYSQL
    };
    live_undo_save_mssql("TABLEX_TEST_MSSQL_URI") UndoTable {
        kind: ConnectionKind::Mssql,
        driver: ("dbengine-mssql", ""),
        schema: Some("dbo"),
        create: "CREATE TABLE undo_save_t (id int IDENTITY PRIMARY KEY, name nvarchar(40), price decimal(10,2), day date, seen datetime2(3), ok bit, raw varbinary(8), twice AS id * 2, version rowversion)",
        rows: "INSERT INTO undo_save_t (name, price, day, seen, ok, raw) VALUES (N'a''b\\c', 1.50, '2024-01-31', '2024-01-31 10:20:30.125', 1, 0x00ff), (N'two', NULL, NULL, '2024-02-01', 0, 0xdeadbeef)",
        edits: &[("name", "new"), ("price", "7.25"), ("day", "2025-02-03"), ("ok", "0"), ("raw", "0x0102")],
        volatile: &["version"],
        ..UNDO_MYSQL
    };
    live_undo_save_oracle("TABLEX_TEST_ORACLE_URI") UndoTable {
        kind: ConnectionKind::Oracle,
        driver: ("dbengine-oracle", ""),
        key: "ID",
        create: "CREATE TABLE undo_save_t (id NUMBER GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY, name VARCHAR2(40), price NUMBER(10,2), day DATE, seen TIMESTAMP(3), raw_ RAW(8), twice NUMBER GENERATED ALWAYS AS (price * 2) VIRTUAL)",
        rows: "INSERT INTO undo_save_t (name, price, day, seen, raw_) VALUES ('a''b\\c', 1.50, DATE '2024-01-31', TIMESTAMP '2024-01-31 10:20:30.125', HEXTORAW('00ff'));;INSERT INTO undo_save_t (name, seen, raw_) VALUES ('two', TIMESTAMP '2024-02-01 00:00:00', HEXTORAW('deadbeef'))",
        edits: &[("NAME", "new"), ("PRICE", "7.25"), ("DAY", "2025-02-03"), ("RAW_", "0x0102")],
        insert: r#"{"NAME":"added","PRICE":3}"#,
        generate: (&["SEEN"], "DAY", "NAME"),
        ..UNDO_MYSQL
    };
    live_undo_save_db2("TABLEX_TEST_DB2_URI") UndoTable {
        kind: ConnectionKind::Db2,
        driver: ("dbengine-db2", ""),
        key: "ID",
        create: "CREATE TABLE undo_save_t (id INTEGER NOT NULL GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY, name VARCHAR(40), price DECIMAL(10,2), day DATE, seen TIMESTAMP(3), raw_ VARCHAR(8) FOR BIT DATA)",
        rows: "INSERT INTO undo_save_t (name, price, day, seen, raw_) VALUES ('a''b\\c', 1.50, '2024-01-31', '2024-01-31 10:20:30.125', x'00ff'), ('two', NULL, NULL, '2024-02-01 00:00:00', x'deadbeef')",
        edits: &[("NAME", "new"), ("PRICE", "7.25"), ("DAY", "2025-02-03"), ("RAW_", "0x0102")],
        insert: r#"{"NAME":"added","PRICE":3}"#,
        generate: (&["SEEN"], "DAY", "NAME"),
        ..UNDO_MYSQL
    };
    live_undo_save_firebird("TABLEX_TEST_FIREBIRD_URI") UndoTable {
        kind: ConnectionKind::Firebird,
        driver: ("dbengine-firebird", ""),
        key: "ID",
        create: "CREATE TABLE undo_save_t (id INTEGER GENERATED ALWAYS AS IDENTITY PRIMARY KEY, name VARCHAR(40), price NUMERIC(10,2), born DATE, seen TIMESTAMP, ok BOOLEAN, twice COMPUTED BY (price * 2))",
        rows: "INSERT INTO undo_save_t (name, price, born, seen, ok) VALUES ('a''b\\c', 1.50, '2024-01-31', '2024-01-31 10:20:30.125', true);;INSERT INTO undo_save_t (name, seen, ok) VALUES ('two', '2024-02-01 00:00:00', false)",
        edits: &[("NAME", "new"), ("PRICE", "7.25"), ("BORN", "2025-02-03"), ("OK", "false")],
        insert: r#"{"NAME":"added","PRICE":3}"#,
        generate: (&["SEEN"], "BORN", "NAME"),
        ..UNDO_MYSQL
    };
}

#[gpui::test]
fn undo_save_on_a_sqlite_table_of_several_types(cx: &mut TestAppContext) {
    let db = SqliteDb::new(
        "CREATE TABLE undo_save_t (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT, price REAL, raw BLOB, any_, twice INTEGER GENERATED ALWAYS AS (id * 2) STORED);\
         INSERT INTO undo_save_t (name, price, raw, any_) VALUES ('a''b\\c', 1.5, x'00ff', 5), ('two', NULL, x'deadbeef', 'text');",
    );
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.open_table("undo_save_t");
    undo_round_trip(&mut rig, "id", ["1", "2"], &[("name", "new"), ("price", "7.25"), ("raw", "0x0102"), ("any_", "9")], r#"{"name":"added"}"#, &[]);
    assert_eq!(db.sql("SELECT group_concat(typeof(any_) || typeof(raw), '|') FROM undo_save_t"), "integerblob|textblob");
}

#[gpui::test]
fn undo_save_on_a_duckdb_table(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut rig = duckdb_rig(cx, &dir.path().join("undo.duckdb"));
    exec_confirmed(&rig.session, "CREATE SEQUENCE undo_save_s");
    exec_confirmed(&rig.session, "CREATE TABLE undo_save_t (id INTEGER PRIMARY KEY DEFAULT nextval('undo_save_s'), name VARCHAR, price DECIMAL(10,2), day DATE, seen TIMESTAMP, ok BOOLEAN)");
    exec_confirmed(&rig.session, "INSERT INTO undo_save_t (name, price, day, seen, ok) VALUES ('a''b\\c', 1.50, '2024-01-31', '2024-01-31 10:20:30.125', true), ('two', NULL, NULL, '2024-02-01', false)");
    rig.open_table_in("undo", Some("main"), "undo_save_t");
    undo_round_trip(&mut rig, "id", ["1", "2"], &[("name", "new"), ("price", "7.25"), ("day", "2025-02-03"), ("ok", "false")], r#"{"name":"added","price":3}"#, &[]);
    generate_round_trip(&mut rig, "id", "1", &["seen"], Some("day"), "name");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_CASSANDRA_URI (a node of its own that may create keyspaces)"]
fn live_undo_save_cassandra(cx: &mut TestAppContext) {
    let Some(uri) = vc_uri("TABLEX_TEST_CASSANDRA_URI") else { return };
    let ks = vc_name("cf_vca");
    let mut rig = nav_rig(cx, ConnectionKind::Cassandra, CASSANDRA_DRIVER, &uri);
    let _cleanup = CassCleanup(rig.session.clone(), ks.clone());
    for sql in [
        format!("CREATE KEYSPACE {ks} WITH replication = {{'class': 'NetworkTopologyStrategy', 'replication_factor': 1}}"),
        format!("CREATE TABLE {ks}.t (id int PRIMARY KEY, name text, ok boolean, born date, seen timestamp, price decimal, raw blob)"),
        format!("INSERT INTO {ks}.t (id, name, ok, born, seen, price, raw) VALUES (1, 'a''b\\c', true, '2024-01-31', '2024-01-31 10:20:30.125+0000', 1.50, 0x00ff)"),
        format!("INSERT INTO {ks}.t (id, name, seen, raw) VALUES (2, 'two', '2024-02-01 00:00:00+0000', 0xdeadbeef)"),
    ] {
        run_confirmed(&mut rig, &sql);
        vl_ok(&mut rig, &sql);
    }
    ca_open(&mut rig, &ks, "t");
    undo_round_trip(&mut rig, "id", ["1", "2"], &[("name", "new"), ("price", "7.25"), ("born", "2025-02-03"), ("ok", "false"), ("raw", "0x0102")], r#"{"id":3,"name":"added"}"#, &[]);
    generate_round_trip(&mut rig, "id", "1", &["seen"], Some("born"), "name");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_TRINO_URI (a Trino server of its own, a catalog whose tables take UPDATE and DELETE)"]
fn live_undo_save_trino(cx: &mut TestAppContext) {
    let Some(uri) = vc_uri("TABLEX_TEST_TRINO_URI") else { return };
    let s = vc_name("cf_vt");
    let mut rig = nav_rig(cx, ConnectionKind::Trino, TRINO_DRIVER, &uri);
    let _cleanup = TrinoCleanup(rig.session.clone(), vec![format!("DROP TABLE {s}.t"), format!("DROP SCHEMA {s}")]);
    for sql in [
        format!("CREATE SCHEMA {s}"),
        format!("CREATE TABLE {s}.t (id bigint, name varchar, ok boolean, born date, seen timestamp(6), price decimal(12,2))"),
        format!("INSERT INTO {s}.t VALUES (1, 'a''b\\c', true, DATE '2024-01-31', TIMESTAMP '2024-01-31 10:20:30.125000', 1.50), (2, 'two', NULL, NULL, TIMESTAMP '2024-02-01 00:00:00.000000', NULL)"),
    ] {
        run_confirmed(&mut rig, &sql);
        vl_ok(&mut rig, &sql);
    }
    rig.open_table_in(&tr_catalog(&uri), Some(&s), "t");
    // Trino has no primary key: the user names the columns that tell the rows apart.
    let tab = rig.tab;
    rig.app.update(rig.visual, |this, _| {
        for column in &mut this.workspace.runtime_mut(tab).unwrap().structure_columns {
            column.primary_key = column.name == "id";
        }
    });
    undo_round_trip(&mut rig, "id", ["1", "2"], &[("name", "new"), ("price", "7.25"), ("born", "2025-02-03"), ("ok", "false")], r#"{"id":3,"name":"added"}"#, &[]);
    rig.app.update(rig.visual, |this, _| {
        for column in &mut this.workspace.runtime_mut(tab).unwrap().structure_columns {
            column.primary_key = column.name == "id";
        }
    });
    generate_round_trip(&mut rig, "id", "1", &["seen"], Some("born"), "name");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_ELASTICSEARCH_URI (a cluster of its own that may create indices)"]
fn live_undo_save_elasticsearch(cx: &mut TestAppContext) {
    let Some(uri) = vc_uri("TABLEX_TEST_ELASTICSEARCH_URI") else { return };
    let index = vc_name("cf_vcs");
    let mut rig = nav_rig(cx, ConnectionKind::Elasticsearch, SEARCH_DRIVER, &uri);
    let _cleanup = SearchCleanup(rig.session.clone(), vec![index.clone()]);
    assert!(try_exec(&rig.session, &format!("PUT {index}\n{{\"mappings\":{{\"properties\":{{\"name\":{{\"type\":\"keyword\"}},\"qty\":{{\"type\":\"integer\"}},\"price\":{{\"type\":\"double\"}},\"ok\":{{\"type\":\"boolean\"}},\"at\":{{\"type\":\"date\"}}}}}}}}")));
    assert!(try_exec(&rig.session, &format!("POST {index}/_bulk?refresh=true\n{{\"index\":{{\"_id\":\"d1\"}}}}\n{{\"name\":\"one\",\"qty\":1,\"price\":1.5,\"ok\":true,\"at\":\"2024-01-31T10:20:30Z\"}}\n{{\"index\":{{\"_id\":\"d2\"}}}}\n{{\"name\":\"two\",\"qty\":2}}\n")));
    let key = rig.key.clone();
    rig.expand(&connection_node(&key));
    let cluster = rig.tree_children(&connection_node(&key))[0].clone();
    search_open(&mut rig, &cluster, &index);
    undo_round_trip(&mut rig, "_id", ["d1", "d2"], &[("name", "new"), ("qty", "7"), ("ok", "false")], r#"{"name":"added","qty":3}"#, &[]);
    generate_round_trip(&mut rig, "_id", "d1", &["at"], None, "name");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_DYNAMODB_URI (a DynamoDB Local of its own that may create tables)"]
fn live_undo_save_dynamodb(cx: &mut TestAppContext) {
    use serde_json::json;
    let Some(uri) = vc_uri("TABLEX_TEST_DYNAMODB_URI") else { return };
    let table = vc_name("cf_ddb");
    let _cleanup = DynamoCleanup(uri.clone(), table.clone());
    ddb_call(&uri, "CreateTable", &json!({"TableName": table, "BillingMode": "PAY_PER_REQUEST", "AttributeDefinitions": [{"AttributeName": "pk", "AttributeType": "S"}], "KeySchema": [{"AttributeName": "pk", "KeyType": "HASH"}]}));
    for item in [
        json!({"pk": {"S": "a"}, "name": {"S": "one"}, "n": {"N": "1.50"}, "ok": {"BOOL": true}, "tags": {"SS": ["x", "y"]}}),
        json!({"pk": {"S": "b"}, "name": {"S": "two"}, "n": {"N": "2"}, "raw": {"B": "3q2+7w=="}, "extra": {"S": "e"}}),
    ] {
        ddb_call(&uri, "PutItem", &json!({"TableName": table, "Item": item}));
    }
    let mut rig = nav_rig(cx, ConnectionKind::Dynamodb, DYNAMODB_DRIVER, &uri);
    ddb_open(&mut rig, "us-east-1", &table);
    // `extra` is an attribute the first item does not have: the undo takes it off again.
    undo_round_trip(&mut rig, "pk", ["a", "b"], &[("name", "new"), ("n", "7"), ("ok", "false"), ("extra", "given")], r#"{"pk":"c","name":"added"}"#, &[]);
    let item = ddb_call(&uri, "GetItem", &json!({"TableName": table, "Key": {"pk": {"S": "a"}}, "ConsistentRead": true}));
    assert!(item["Item"].get("extra").is_none(), "{item}");
    generate_round_trip(&mut rig, "pk", "a", &[], None, "name");
}

fn live_undo_spanner(cx: &mut TestAppContext, postgres: bool) {
    let Some(endpoint) = vc_uri("TABLEX_TEST_SPANNER_ENDPOINT") else { return };
    let database = SpannerDb::new(&endpoint, postgres);
    let mut rig = spanner_rig(cx, &database.uri());
    let (create, rows) = if postgres {
        (
            "CREATE TABLE undo_save_t (id bigint PRIMARY KEY, name character varying, price numeric, data bytea, made timestamptz, ok boolean)",
            "INSERT INTO undo_save_t (id, name, price, data, made, ok) VALUES (1, 'it''s a \\ back', 1.50, '\\x00ff'::bytea, '2024-01-31T10:00:00Z', true), (2, 'two', NULL, '\\xdeadbeef'::bytea, '2024-02-01T00:00:00.5Z', NULL)",
        )
    } else {
        (
            "CREATE TABLE undo_save_t (id INT64 NOT NULL, name STRING(MAX), price NUMERIC, data BYTES(MAX), made TIMESTAMP, ok BOOL) PRIMARY KEY (id)",
            "INSERT INTO undo_save_t (id, name, price, data, made, ok) VALUES (1, 'it\\'s a \\\\ back', NUMERIC '1.50', FROM_HEX('00ff'), '2024-01-31T10:00:00Z', true), (2, 'two', NULL, FROM_HEX('deadbeef'), '2024-02-01T00:00:00.5Z', NULL)",
        )
    };
    for sql in [create, rows] {
        exec_confirmed(&rig.session, sql);
    }
    rig.open_table_in(&database.name, Some(if postgres { "public" } else { "" }), "undo_save_t");
    undo_round_trip(&mut rig, "id", ["1", "2"], &[("name", "new"), ("price", "7.25"), ("ok", "false")], r#"{"id":3,"name":"added"}"#, &[]);
    generate_round_trip(&mut rig, "id", "1", &["made"], None, "name");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_SPANNER_ENDPOINT (a Cloud Spanner emulator of its own that may create databases)"]
fn live_undo_save_spanner_googlesql(cx: &mut TestAppContext) {
    live_undo_spanner(cx, false);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_SPANNER_ENDPOINT (a Cloud Spanner emulator of its own that may create databases)"]
fn live_undo_save_spanner_postgresql(cx: &mut TestAppContext) {
    live_undo_spanner(cx, true);
}

/// The Commit of a MongoDB tab, undone: an edited, an added and a deleted document are what they were, types and field order included.
#[gpui::test]
#[ignore = "live: needs TABLEX_TEST_MONGO_URI / TABLEX_TEST_MONGO_DYLIB"]
fn live_undo_save_mongo(cx: &mut TestAppContext) {
    use serde_json::json;
    let Some((app, visual, tab_id)) = live_mongo_tab(cx) else { return };
    let database = format!("tablex_gpui_undo_{}", std::process::id());
    let session = app.read_with(visual, |this, _| this.driver_runtime.sessions[&this.workspace.tab(tab_id).unwrap().connection_id].clone());
    let _cleanup = DropDatabase { session: session.clone(), database: database.clone() };
    for document in [
        json!({"_id": {"$numberInt": "1"}, "z": {"$numberLong": "5"}, "name": "one", "when": {"$date": {"$numberLong": "1706696430125"}}, "a": {"deep": [{"$numberDouble": "1.0"}]}}),
        json!({"_id": {"$numberInt": "2"}, "name": "two", "gone": null}),
    ] {
        let operation = session.begin_operation().expect("operation");
        let request = engine_driver_api::MutationRequest { operation_id: crate::mongo_result::STAGED_OPERATION_ID, kind: "insert".into(), database: Some(database.clone()), object: Some("docs".into()), identity: json!({}), payload: document };
        session.mutate(&operation, request).expect("the document is inserted");
    }
    let stored = || {
        let runner = session.query_runner().unwrap();
        let request = super::results::mongo::query::mongo_request(runner.operation_id(), &database, "docs", 0, 50, "{}", r#"{"_id": 1}"#, "", None);
        let page = runner.open_query(&serde_json::to_string(&request).unwrap()).unwrap();
        let documents: Vec<String> =
            (0..page.row_count).map(|row| serde_json::Value::Object(super::results::undo_saved::document_of_fields(runner.inspect_row(page.page_id, row).unwrap().fields)).to_string()).collect();
        runner.release_page(page.page_id);
        documents
    };
    let before = stored();
    app.update(visual, |this, cx| {
        let tab = this.workspace.tab_mut(tab_id).unwrap();
        tab.database = database.clone();
        tab.collection = "docs".into();
        this.run_tab_query(tab_id, cx);
    });
    let idle = |visual: &mut gpui::VisualTestContext, what: &'static str, rows: usize| {
        wait_until(visual, what, |visual| {
            app.read_with(visual, |this, _| {
                let runtime = this.workspace.runtime(tab_id).unwrap();
                !this.mongo_commit_running(tab_id) && matches!(runtime.query.status(), crate::query::QueryStatus::Ready { .. }) && runtime.grid.row_count() == rows
            })
        });
        settle(visual);
    };
    idle(visual, "the documents", 2);
    app.update(visual, |this, cx| {
        let tab = this.workspace.tab(tab_id).unwrap().clone();
        let request = |kind: &str, id: i32, payload| engine_driver_api::MutationRequest {
            operation_id: crate::mongo_result::STAGED_OPERATION_ID,
            kind: kind.into(),
            database: Some(tab.database.clone()),
            object: Some("docs".into()),
            identity: if kind == "insert" { json!({}) } else { json!({"_id": {"$numberInt": id.to_string()}}) },
            payload,
        };
        use crate::mongo_result::PendingMongoMutation as Pending;
        let set = |field: &str, value: serde_json::Value| Pending::Update { request: request("update", 1, json!({"$set": {field: value.clone()}})), row: 0, field: field.into(), value, display_text: String::new() };
        let staged = vec![
            set("name", json!("edited")),
            set("fresh", json!(true)),
            Pending::Unset { request: request("update", 1, json!({"$unset": {"z": ""}})), row: 0, field: "z".into() },
            super::results::mongo::mongo_insert_mutation(&tab, "{ name: 'added' }").unwrap(),
            Pending::Delete { request: request("delete", 2, json!({})), row: 1 },
        ];
        this.stage_mongo_mutations(tab_id, staged, cx);
        this.commit_mongo_mutations(tab_id, cx);
    });
    idle(visual, "the commit", 2);
    let after = stored();
    assert!(after != before && after.len() == 2, "{after:?}");
    let script = app.read_with(visual, |this, _| this.undo_save_script(tab_id, this.last_save(tab_id).expect("a commit to undo")).0);
    eprintln!("{script}");
    assert_eq!(script.lines().count(), 3, "{script}");

    app.update_in(visual, |this, window, cx| this.open_undo_save(tab_id, window, cx));
    wait_until(visual, "the undo dialog", |visual| visual.debug_bounds("undo-save-body").is_some());
    assert!(visual.debug_bounds("undo-save-changed").is_none() && visual.debug_bounds("undo-save-blocked").is_none());
    visual.simulate_keystrokes("enter");
    settle(visual);
    wait_until(visual, "the undo", |visual| app.read_with(visual, |this, _| !this.mongo_commit_running(tab_id)));
    idle(visual, "the reload", 2);
    let undone = stored();
    // A `$set` puts a field that was taken off back at the end; everything else is as it was.
    let fields = |documents: &[String]| documents.iter().map(|text| serde_json::from_str::<serde_json::Value>(text).unwrap()).collect::<Vec<_>>();
    assert_eq!(fields(&undone), fields(&before));
    assert_eq!(undone[1], before[1], "a document that comes back keeps the order of its fields");
    assert!(app.read_with(visual, |this, _| this.last_save(tab_id).is_none()));

    // Generate Value: a field keeps its type; one that is NULL or missing gets the type of the value.
    use crate::app::results::context_menu::GenerateKind::*;
    for (row, field, kind) in [(0, "when", CurrentDateTimeMillis), (0, "z", UnixMillis), (0, "name", UuidPlain), (1, "when", CurrentDateTime), (1, "z", UnixMillis), (1, "gone", UuidV7), (1, "a", EmptyString)] {
        let column = mr_column(&app, visual, field);
        app.update(visual, |this, cx| {
            this.view_mut(tab_id).grid_ui.selection.borrow_mut().select(CellPosition { row, column });
            cx.notify();
        });
        settle(visual);
        wait_until(visual, "the document", |visual| app.read_with(visual, |this, _| !this.mongo_row_loading(tab_id, row)));
        let staged = app.update(visual, |this, cx| {
            this.generate_context_selection(tab_id, kind, cx)
        });
        assert_eq!(staged, Ok((1, 0)), "{row} {field} {kind:?}");
    }
    app.update(visual, |this, cx| this.commit_mongo_mutations(tab_id, cx));
    wait_until(visual, "the generated values", |visual| app.read_with(visual, |this, _| !this.mongo_commit_running(tab_id)));
    idle(visual, "the reload", 2);
    let made = fields(&stored());
    eprintln!("{made:#?}");
    let now = chrono::Utc::now().timestamp_millis();
    for value in [&made[0]["when"]["$date"]["$numberLong"], &made[0]["z"]["$numberLong"], &made[1]["when"]["$date"]["$numberLong"], &made[1]["z"]["$numberLong"]] {
        let millis: i64 = value.as_str().unwrap().parse().unwrap();
        assert!((now - millis).abs() < 300_000, "{value}");
    }
    assert_eq!((made[0]["name"].as_str().unwrap().len(), made[1]["gone"].as_str().unwrap().len()), (32, 36));
    assert_eq!(made[1]["a"], json!(""));

    // Copy As insertMany of the page, read back as documents: every field with its type.
    app.update(visual, |this, cx| {
        let last = CellPosition { row: 1, column: this.display_column_count(tab_id) - 1 };
        let mut selection = this.view_mut(tab_id).grid_ui.selection.borrow_mut();
        selection.select(CellPosition { row: 0, column: 0 });
        selection.extend_to(last);
        drop(selection);
        visual_clear(cx);
        this.copy_insert_many(tab_id, cx);
    });
    wait_until(visual, "the copy", |visual| visual.cx.read_from_clipboard().and_then(|item| item.text()).is_some_and(|text| text.contains("insertMany")));
    let script = visual.cx.read_from_clipboard().and_then(|item| item.text()).unwrap();
    eprintln!("{script}");
    let array = script.trim().strip_prefix("db.getCollection(\"docs\").insertMany(").and_then(|text| text.strip_suffix(");")).expect("an insertMany of docs");
    let read = engine_mongo_script::shell_value::parse_value(array, engine_mongo_script::shell_value::NumberTyping::Mongosh).unwrap().into_canonical_extjson();
    assert_eq!(read.as_array().unwrap(), &made);
}

fn visual_clear(cx: &mut gpui::App) {
    cx.write_to_clipboard(gpui::ClipboardItem::new_string(String::new()));
}
