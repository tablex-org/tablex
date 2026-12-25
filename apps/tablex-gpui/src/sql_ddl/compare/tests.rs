use super::*;
use crate::sql_ddl::{dialect_for, TableId};
use engine_driver_api::sql::TableConstraint;

fn column(name: &str, data_type: &str, nullable: bool) -> TableColumn {
    TableColumn { name: name.into(), data_type: data_type.into(), nullable, ..TableColumn::default() }
}

fn with_default(mut column: TableColumn, default: &str) -> TableColumn {
    column.default_expression = Some(default.into());
    column
}

fn serial(name: &str, sequence: &str) -> TableColumn {
    let mut column = with_default(column(name, "integer", false), &format!("nextval('{sequence}'::regclass)"));
    column.auto_increment = Some(true);
    column.primary_key = true;
    column
}

fn pk(name: &str, columns: &[&str]) -> TableConstraint {
    TableConstraint { name: name.into(), kind: ConstraintKind::PrimaryKey, columns: columns.iter().map(|c| (*c).into()).collect(), definition: None }
}

fn index(name: &str, columns: &[&str], unique: bool) -> TableIndex {
    TableIndex { name: name.into(), columns: columns.iter().map(|c| (*c).into()).collect(), unique, primary: false, method: Some("btree".into()), definition: None }
}

fn fk(name: &str, columns: &[&str], referenced: &str, referenced_columns: &[&str], on_delete: &str) -> TableForeignKey {
    TableForeignKey {
        name: name.into(),
        table: String::new(),
        columns: columns.iter().map(|c| (*c).into()).collect(),
        referenced_table: referenced.into(),
        referenced_columns: referenced_columns.iter().map(|c| (*c).into()).collect(),
        on_update: Some("NO ACTION".into()),
        on_delete: Some(on_delete.into()),
        definition: None,
    }
}

fn tbl(columns: Vec<TableColumn>, indexes: Vec<TableIndex>, fks: Vec<TableForeignKey>) -> SnapObject {
    let key: Vec<&str> = columns.iter().filter(|c| c.primary_key).map(|c| c.name.as_str()).collect();
    let keys = (!key.is_empty()).then(|| vec![pk("t_pkey", &key)]);
    SnapObject { view: false, properties: Some(TableProperties { columns, keys, foreign_keys: Some(fks), indexes: Some(indexes), ..TableProperties::default() }) }
}

fn view(ddl: &str) -> SnapObject {
    SnapObject { view: true, properties: Some(TableProperties { ddl: Some(ddl.into()), ..TableProperties::default() }) }
}

fn snapshot(kind: ConnectionKind, qualifier: &str, objects: Vec<(&str, SnapObject)>) -> SchemaSnapshot {
    SchemaSnapshot { kind, qualifier: Some(qualifier.into()), objects: objects.into_iter().map(|(name, object)| (name.to_owned(), object)).collect() }
}

fn run(source: &SchemaSnapshot, target: &SchemaSnapshot, opts: &CompareOptions) -> SchemaDiff {
    diff(source, target, dialect_for(target.kind).unwrap(), opts)
}

fn pg(qualifier: &str, objects: Vec<(&str, SnapObject)>) -> SchemaSnapshot {
    snapshot(ConnectionKind::Postgres, qualifier, objects)
}

fn find<'a>(diff: &'a SchemaDiff, name: &str) -> &'a ObjectDiff {
    diff.objects.iter().find(|object| object.name == name).unwrap_or_else(|| panic!("{name} in {:?}", diff.objects.iter().map(|o| &o.name).collect::<Vec<_>>()))
}

fn plain_pg_table(id_sequence: &str) -> SnapObject {
    tbl(vec![serial("id", id_sequence), column("name", "text", true)], vec![index("t_name", &["name"], false)], vec![])
}

#[test]
fn the_same_schema_in_two_namespaces_is_identical_and_a_sequence_name_is_not_a_difference() {
    let source = pg("staging", vec![("t", plain_pg_table("t_id_seq"))]);
    let target = pg("public", vec![("t", plain_pg_table("renamed_seq"))]);
    let result = run(&source, &target, &CompareOptions::default());
    assert_eq!(result.objects.len(), 1);
    assert_eq!(result.objects[0].status, Status::Identical, "{:?}", result.objects[0].items);
    assert!(result.objects[0].changes.is_empty());
    assert!(!result.objects[0].default_included());
}

#[test]
fn a_serial_column_equals_an_identity_column_and_differs_from_a_plain_one() {
    let mut identity = column("id", "integer", false);
    identity.auto_increment = Some(true);
    identity.primary_key = true;
    let source = pg("a", vec![("t", tbl(vec![identity], vec![], vec![]))]);
    let target = pg("b", vec![("t", tbl(vec![serial("id", "t_id_seq")], vec![], vec![]))]);
    assert_eq!(run(&source, &target, &CompareOptions::default()).objects[0].status, Status::Identical);
    let mut plain = column("id", "integer", false);
    plain.primary_key = true;
    let plain = pg("b", vec![("t", tbl(vec![plain], vec![], vec![]))]);
    let result = run(&source, &plain, &CompareOptions::default());
    let object = &result.objects[0];
    assert_eq!(object.status, Status::Different);
    assert!(object.items[0].detail.contains("auto-increment"));
    assert!(object.changes.is_empty(), "an auto-increment change is not generated");
    assert!(object.notes[0].contains("auto-increment"));
}

#[test]
fn objects_are_grouped_by_status_and_changes_turn_the_target_into_the_source() {
    let source = pg(
        "s",
        vec![
            ("changed", tbl(vec![column("a", "integer", true), column("b", "text", true), column("added", "date", true)], vec![index("ix", &["a"], true)], vec![])),
            ("new_table", plain_pg_table("x")),
            ("same", tbl(vec![column("a", "integer", true)], vec![], vec![])),
        ],
    );
    let target = pg(
        "t",
        vec![
            ("changed", tbl(vec![column("a", "bigint", true), column("b", "text", false), column("gone", "text", true)], vec![index("ix", &["a"], false), index("old", &["b"], false)], vec![])),
            ("only_target", tbl(vec![column("a", "integer", true)], vec![], vec![])),
            ("same", tbl(vec![column("a", "integer", true)], vec![], vec![])),
        ],
    );
    let result = run(&source, &target, &CompareOptions::default());
    let order: Vec<(&str, Status)> = result.objects.iter().map(|o| (o.name.as_str(), o.status)).collect();
    assert_eq!(order, [("new_table", Status::OnlySource), ("only_target", Status::OnlyTarget), ("changed", Status::Different), ("same", Status::Identical)]);
    let changed = find(&result, "changed");
    let titles: Vec<String> = changed.changes.iter().map(Change::title).collect();
    assert_eq!(
        titles,
        [
            "Alter column t.changed.a",
            "Alter column t.changed.b",
            "Add column t.changed.added",
            "Drop index ix on t.changed",
            "Create index ix on t.changed",
            "Drop index old on t.changed",
        ]
    );
    // The column only the target has is kept, with a note, unless dropping is asked for.
    assert!(changed.notes.iter().any(|note| note.contains("t.changed.gone") && note.contains("kept")));
    assert!(find(&result, "only_target").changes.is_empty() && !find(&result, "only_target").default_included());
    let dropping = run(&source, &target, &CompareOptions { drop_target_only: true, ..CompareOptions::default() });
    assert!(find(&dropping, "changed").changes.iter().any(|change| matches!(change, Change::DropColumn { column, .. } if column == "gone")));
    assert!(matches!(find(&dropping, "only_target").changes.as_slice(), [Change::DropTable { table, .. }] if table == &TableId::new(Some("t"), "only_target")));
    assert!(find(&dropping, "only_target").default_included());
}

#[test]
fn a_new_table_is_created_in_the_target_schema_with_its_index_and_a_foreign_key_pointing_inside_the_schema() {
    let child = tbl(
        vec![serial("id", "child_id_seq"), column("parent_id", "integer", true)],
        vec![index("child_parent", &["parent_id"], false)],
        vec![fk("child_parent_fk", &["parent_id"], "staging.parent", &["id"], "CASCADE"), fk("child_other_fk", &["parent_id"], "shared.other", &["id"], "NO ACTION")],
    );
    let source = pg("staging", vec![("child", child), ("parent", plain_pg_table("parent_id_seq"))]);
    let target = pg("public", vec![]);
    let result = run(&source, &target, &CompareOptions::default());
    let child = find(&result, "child");
    let Change::CreateTable { table, columns, primary_key, .. } = &child.changes[0] else { panic!("{:?}", child.changes) };
    assert_eq!(table, &TableId::new(Some("public"), "child"));
    assert_eq!(primary_key, &["id".to_owned()]);
    // A serial column's default would name the source's sequence: it is `serial` instead.
    assert_eq!((columns[0].data_type.as_str(), columns[0].default.as_deref()), ("serial", None));
    let foreign_keys: Vec<&ForeignKeySpec> = child.changes.iter().filter_map(|c| if let Change::AddForeignKey { foreign_key, .. } = c { Some(foreign_key) } else { None }).collect();
    assert_eq!(foreign_keys[0].ref_table, TableId::new(Some("public"), "parent"), "inside the source schema: the target schema");
    assert_eq!(foreign_keys[1].ref_table, TableId::new(Some("shared"), "other"), "another schema stays");
    assert_eq!(foreign_keys[0].on_delete, Some(FkAction::Cascade));
    assert_eq!(foreign_keys[0].on_update, None);
    assert!(child.changes.iter().all(|change| change.table().is_none_or(|t| t.schema.as_deref() == Some("public"))));
    // A foreign key changed in the source is dropped and added again, to the target schema.
    let moved = pg("staging", vec![("c", tbl(vec![column("p", "integer", true)], vec![], vec![fk("f", &["p"], "staging.parent", &["id"], "CASCADE")]))]);
    let was = pg("public", vec![("c", tbl(vec![column("p", "integer", true)], vec![], vec![fk("f", &["p"], "public.parent", &["id"], "NO ACTION")]))]);
    let titles: Vec<String> = find(&run(&moved, &was, &CompareOptions::default()), "c").changes.iter().map(Change::title).collect();
    assert_eq!(titles, ["Drop foreign key f on public.c", "Add foreign key f on public.c"]);
    // The same key on both sides, each inside its own schema, is no difference.
    let same = pg("public", vec![("c", tbl(vec![column("p", "integer", true)], vec![], vec![fk("f", &["p"], "public.parent", &["id"], "CASCADE")]))]);
    assert_eq!(run(&moved, &same, &CompareOptions::default()).objects[0].status, Status::Identical);
}

#[test]
fn the_primary_key_is_replaced_with_the_name_the_target_has() {
    let mut a = column("a", "integer", false);
    a.primary_key = true;
    let mut b = column("b", "integer", false);
    b.primary_key = true;
    let source = pg("s", vec![("t", tbl(vec![a.clone(), b.clone()], vec![], vec![]))]);
    let target = pg("t", vec![("t", tbl(vec![a, column("b", "integer", false)], vec![], vec![]))]);
    let result = run(&source, &target, &CompareOptions::default());
    let [Change::SetPrimaryKey { columns, previous, .. }] = find(&result, "t").changes.as_slice() else { panic!("{:?}", find(&result, "t").changes) };
    assert_eq!(columns, &["a".to_owned(), "b".to_owned()]);
    assert_eq!(previous.as_ref().and_then(|p| p.name.as_deref()), Some("t_pkey"));
    let off = run(&source, &target, &CompareOptions { primary_keys: false, ..CompareOptions::default() });
    assert_eq!(off.objects[0].status, Status::Identical);
}

#[test]
fn options_leave_out_what_they_do_not_compare_and_case_can_be_ignored() {
    let source = pg(
        "s",
        vec![("T", tbl(vec![with_default(column("a", "integer", true), "1")], vec![index("ix", &["a"], false)], vec![fk("f", &["a"], "s.x", &["i"], "CASCADE")]))],
    );
    let mut commented = column("a", "integer", true);
    commented.comment = Some("note".into());
    let target = pg("t", vec![("t", tbl(vec![with_default(commented, "1")], vec![], vec![]))]);
    // PostgreSQL keeps `T` and `t` apart.
    let result = run(&source, &target, &CompareOptions::default());
    assert_eq!(result.count(Status::OnlySource), 1);
    assert_eq!(result.count(Status::OnlyTarget), 1);
    let ignoring = run(&source, &target, &CompareOptions { ignore_case: true, ..CompareOptions::default() });
    let object = &ignoring.objects[0];
    assert_eq!(object.status, Status::Different);
    let kinds: Vec<ItemKind> = object.items.iter().map(|i| i.kind).collect();
    assert_eq!(kinds, [ItemKind::Column, ItemKind::Index, ItemKind::ForeignKey]);
    // The change names the table as the target has it.
    assert!(object.changes.iter().all(|c| c.table().unwrap().name == "t"));
    let bare = CompareOptions { ignore_case: true, indexes: false, foreign_keys: false, column_comments: false, ..CompareOptions::default() };
    assert_eq!(run(&source, &target, &bare).objects[0].status, Status::Identical);
    let no_tables = CompareOptions { tables: false, ..CompareOptions::default() };
    assert!(run(&source, &target, &no_tables).objects.is_empty());
}

#[test]
fn column_order_is_ignored_unless_asked_for() {
    let source = pg("s", vec![("t", tbl(vec![column("a", "integer", true), column("b", "integer", true)], vec![], vec![]))]);
    let target = pg("t", vec![("t", tbl(vec![column("b", "integer", true), column("a", "integer", true)], vec![], vec![]))]);
    assert_eq!(run(&source, &target, &CompareOptions::default()).objects[0].status, Status::Identical);
    let strict = run(&source, &target, &CompareOptions { ignore_column_order: false, ..CompareOptions::default() });
    assert_eq!(strict.objects[0].items[0].kind, ItemKind::ColumnOrder);
    assert!(strict.objects[0].changes.is_empty());
}

#[test]
fn mysql_and_mariadb_print_the_same_column_differently_and_it_is_no_difference() {
    let mysql = |c: Vec<TableColumn>| snapshot(ConnectionKind::Mysql, "shop", vec![("t", tbl(c, vec![], vec![]))]);
    let mariadb = |c: Vec<TableColumn>| snapshot(ConnectionKind::Mariadb, "shop", vec![("t", tbl(c, vec![], vec![]))]);
    let mut id8 = column("id", "int", false);
    id8.auto_increment = Some(true);
    id8.primary_key = true;
    let mut id10 = column("id", "int(11)", false);
    id10.auto_increment = Some(true);
    id10.primary_key = true;
    let m8 = mysql(vec![id8, with_default(column("at", "timestamp", false), "CURRENT_TIMESTAMP"), with_default(column("s", "varchar(10)", true), "abc"), column("n", "text", true)]);
    let ma = mariadb(vec![id10, with_default(column("at", "timestamp", false), "current_timestamp()"), with_default(column("s", "varchar(10)", true), "'abc'"), with_default(column("n", "text", true), "NULL")]);
    // The script is planned for the target's dialect either way.
    assert_eq!(run(&m8, &ma, &CompareOptions::default()).objects[0].status, Status::Identical);
    assert_eq!(run(&ma, &m8, &CompareOptions::default()).objects[0].status, Status::Identical);
    // A real difference is found, and `tinyint(1)` keeps its width.
    let boolean = mysql(vec![column("b", "tinyint(1)", true)]);
    let tiny = mariadb(vec![column("b", "tinyint(4)", true)]);
    assert_eq!(run(&boolean, &tiny, &CompareOptions::default()).objects[0].status, Status::Different);
    // MySQL folds names, so `Shop` and `shop` are the same table without the option.
    let upper = snapshot(ConnectionKind::Mysql, "shop", vec![("Orders", tbl(vec![column("a", "int", true)], vec![], vec![]))]);
    let lower = snapshot(ConnectionKind::Mariadb, "shop", vec![("orders", tbl(vec![column("A", "int", true)], vec![], vec![]))]);
    assert_eq!(run(&upper, &lower, &CompareOptions::default()).objects[0].status, Status::Identical);
}

#[test]
fn views_are_listed_compared_by_definition_and_written_as_comments() {
    let source = pg("s", vec![("v", view("SELECT s.t.a FROM s.t")), ("w", view("SELECT 1")), ("t", plain_pg_table("x"))]);
    let target = pg("p", vec![("v", view("SELECT p.t.a FROM p.t")), ("w", view("SELECT 2")), ("old", view("SELECT 3"))]);
    let result = run(&source, &target, &CompareOptions::default());
    assert_eq!(find(&result, "v").status, Status::Identical, "a schema qualifier is not a difference");
    assert_eq!(find(&result, "w").status, Status::Different);
    assert!(find(&result, "w").changes.is_empty());
    let included: Vec<bool> = result.objects.iter().map(ObjectDiff::default_included).collect();
    let dialect = dialect_for(ConnectionKind::Postgres).unwrap();
    let script = assemble(&result, &included, &source, &target, dialect).script(dialect, ("src", "tgt"));
    assert!(script.text.contains("-- NOT GENERATED: view w (review manually)"), "{}", script.text);
    assert!(script.text.contains("-- SELECT 1"), "{}", script.text);
    assert!(!script.text.contains("DROP"), "a view only the target has stays unless asked: {}", script.text);
    let dropping = run(&source, &target, &CompareOptions { drop_target_only: true, ..CompareOptions::default() });
    let included: Vec<bool> = dropping.objects.iter().map(ObjectDiff::default_included).collect();
    let script = assemble(&dropping, &included, &source, &target, dialect).script(dialect, ("src", "tgt"));
    assert!(script.text.contains("DROP VIEW \"p\".\"old\";"), "{}", script.text);
    assert_eq!(script.destructive, 1);
}

#[test]
fn the_script_orders_the_statements_wraps_a_transaction_and_comments_what_it_cannot_write() {
    let child = tbl(vec![serial("id", "c_seq"), column("p", "integer", true)], vec![], vec![fk("c_p_fk", &["p"], "s.parent", &["id"], "CASCADE")]);
    let mut generated = column("g", "integer", true);
    generated.is_generated = Some(true);
    generated.default_expression = Some("a * 2".into());
    let source = pg("s", vec![("child", child), ("parent", plain_pg_table("p_seq")), ("gen", tbl(vec![column("a", "integer", true), generated], vec![], vec![]))]);
    let target = pg("t", vec![]);
    let result = run(&source, &target, &CompareOptions::default());
    let included: Vec<bool> = result.objects.iter().map(ObjectDiff::default_included).collect();
    let dialect = dialect_for(ConnectionKind::Postgres).unwrap();
    let assembly = assemble(&result, &included, &source, &target, dialect);
    let script = assembly.script(dialect, ("Source · s", "Target · t"));
    let text = &script.text;
    assert!(text.starts_with("-- tablex schema compare"), "{text}");
    assert!(text.contains("\nBEGIN;\n") && text.trim_end().ends_with("COMMIT;"), "{text}");
    let create_parent = text.find("CREATE TABLE \"t\".\"parent\"").expect(text);
    let add_fk = text.find("ADD CONSTRAINT \"c_p_fk\" FOREIGN KEY (\"p\") REFERENCES \"t\".\"parent\"").expect(text);
    assert!(create_parent < add_fk, "a table is created before a foreign key that points at it");
    assert!(text.contains("\"id\" serial NOT NULL"), "{text}");
    assert!(text.contains("-- NOT GENERATED: Generated column t.gen.g"), "{text}");
    assert_eq!((script.not_generated, script.destructive), (1, 0));
    assert_eq!(assembly.executable_changes().len(), assembly.changes.len());
    // Only the checked objects are in it.
    let none = assemble(&result, &vec![false; included.len()], &source, &target, dialect).script(dialect, ("s", "t"));
    assert!(!none.text.contains("BEGIN;") && none.statements == 0, "{}", none.text);
    // MySQL has no transactional DDL: no BEGIN.
    let mysql_source = snapshot(ConnectionKind::Mysql, "a", vec![("t", tbl(vec![column("a", "int", true)], vec![], vec![]))]);
    let mysql_target = snapshot(ConnectionKind::Mysql, "b", vec![]);
    let result = run(&mysql_source, &mysql_target, &CompareOptions::default());
    let mysql = dialect_for(ConnectionKind::Mysql).unwrap();
    let script = assemble(&result, &[true], &mysql_source, &mysql_target, mysql).script(mysql, ("a", "b"));
    assert!(script.text.contains("CREATE TABLE `b`.`t`") && !script.text.contains("BEGIN"), "{}", script.text);
}

#[test]
fn a_dialect_that_cannot_do_it_gets_a_not_generated_line_and_the_rest_is_kept() {
    let source = snapshot(ConnectionKind::Sqlite, "main", vec![("t", tbl(vec![column("a", "INTEGER", true), column("b", "TEXT", true)], vec![], vec![]))]);
    let target = snapshot(ConnectionKind::Sqlite, "main", vec![("t", tbl(vec![column("a", "TEXT", true)], vec![], vec![]))]);
    let result = run(&source, &target, &CompareOptions::default());
    let dialect = dialect_for(ConnectionKind::Sqlite).unwrap();
    let assembly = assemble(&result, &[true], &source, &target, dialect);
    let script = assembly.script(dialect, ("a", "b"));
    assert!(script.text.contains("ADD COLUMN"), "{}", script.text);
    assert!(script.text.contains("-- NOT GENERATED: Alter column"), "{}", script.text);
    assert!(assembly.executable_changes().iter().all(|change| !matches!(change, Change::AlterColumn { .. })));
}

#[test]
fn the_ddl_of_each_side_has_no_schema_name_and_follows_the_ignored_column_order() {
    let a = tbl(vec![column("b", "integer", true), column("a", "text", true)], vec![index("ix", &["a"], false)], vec![]);
    let dialect = dialect_for(ConnectionKind::Postgres).unwrap();
    let text = ddl_text(&a, "t", Some("s"), dialect, &CompareOptions::default());
    assert!(text.starts_with("CREATE TABLE \"t\" ("), "{text}");
    assert!(text.find("\"a\" text").unwrap() < text.find("\"b\" integer").unwrap(), "sorted by name: {text}");
    assert!(text.contains("CREATE INDEX \"ix\" ON \"t\" (\"a\");"), "{text}");
    let ordered = ddl_text(&a, "t", Some("s"), dialect, &CompareOptions { ignore_column_order: false, ..CompareOptions::default() });
    assert!(ordered.find("\"b\" integer").unwrap() < ordered.find("\"a\" text").unwrap(), "{ordered}");
}

/// 5 000 tables of 30 columns on both sides, 1 in 10 changed: the time of `diff`, and of the script of everything.
#[test]
#[ignore = "measurement: cargo test --release -p tablex-gpui sql_ddl::compare -- --ignored --nocapture"]
fn bench_five_thousand_tables_of_thirty_columns() {
    let build = |changed: bool| {
        let objects = (0..5000)
            .map(|n| {
                let columns: Vec<TableColumn> = (0..30)
                    .map(|c| {
                        let kind = if changed && n % 10 == 0 && c == 5 { "bigint" } else { "integer" };
                        let mut column = column(&format!("col{c}"), kind, c != 0);
                        column.primary_key = c == 0;
                        column.comment = (c % 7 == 0).then(|| format!("comment {c}"));
                        column
                    })
                    .collect();
                (format!("table_{n:05}"), tbl(columns, vec![index("ix_a", &["col1"], false)], vec![fk("fk_a", &["col2"], "public.other", &["id"], "CASCADE")]))
            })
            .collect();
        SchemaSnapshot { kind: ConnectionKind::Postgres, qualifier: Some("public".into()), objects }
    };
    let (source, target) = (build(true), build(false));
    let dialect = dialect_for(ConnectionKind::Postgres).unwrap();
    let started = std::time::Instant::now();
    let result = diff(&source, &target, dialect, &CompareOptions::default());
    let diffed = started.elapsed();
    assert_eq!(result.count(Status::Different), 500);
    let included: Vec<bool> = result.objects.iter().map(ObjectDiff::default_included).collect();
    let started = std::time::Instant::now();
    let script = assemble(&result, &included, &source, &target, dialect).script(dialect, ("source", "target"));
    let scripted = started.elapsed();
    eprintln!("compare bench: diff of 5000 x 30 columns {diffed:?}, script of 500 changed tables ({} statements) {scripted:?}", script.statements);
}

#[test]
fn a_mariadb_null_default_and_restrict_action_are_not_written_into_the_script() {
    let mut nullable = with_default(column("name", "varchar(50)", true), "NULL");
    nullable.attributes = Some(engine_driver_api::sql::ColumnAttributes { character_set: Some("utf8mb4".into()), collation: Some("utf8mb4_general_ci".into()), extra: String::new(), generation_expression: None });
    let mut restrict = fk("f", &["name"], "parent", &["id"], "CASCADE");
    restrict.on_update = Some("RESTRICT".into());
    let source = snapshot(ConnectionKind::Mariadb, "a", vec![("t", tbl(vec![with_default(column("name", "varchar(50)", false), "NULL"), with_default(column("extra", "date", true), "NULL")], vec![], vec![restrict]))]);
    let target = snapshot(ConnectionKind::Mariadb, "b", vec![("t", tbl(vec![nullable], vec![], vec![]))]);
    let result = run(&source, &target, &CompareOptions::default());
    let dialect = dialect_for(ConnectionKind::Mariadb).unwrap();
    let script = assemble(&result, &[true], &source, &target, dialect).script(dialect, ("a", "b")).text;
    assert!(script.contains("`name` varchar(50)") && !script.contains("DEFAULT NULL"), "{script}");
    assert!(script.contains("ADD COLUMN `extra` date NULL;"), "{script}");
    assert!(script.contains("ON DELETE CASCADE;") && !script.contains("RESTRICT"), "{script}");
}

// ---- review fixes ----------------------------------------------------------------------------------------------------------

fn script_of(source: &SchemaSnapshot, target: &SchemaSnapshot, opts: &CompareOptions) -> Script {
    let dialect = dialect_for(target.kind).unwrap();
    let result = diff(source, target, dialect, opts);
    let included: Vec<bool> = result.objects.iter().map(|_| true).collect();
    assemble(&result, &included, source, target, dialect).script(dialect, ("src", "tgt"))
}

#[test]
fn a_name_or_a_definition_with_line_breaks_cannot_start_a_statement_from_a_comment() {
    let evil = "x\nDROP TABLE victim; --";
    let source = pg(
        "s",
        vec![
            (evil, view("SELECT 1\rDROP TABLE victim;\r\nDROP TABLE victim2;\u{2028}DROP TABLE victim3;")),
            ("carriage\rDROP TABLE victim4;", view("SELECT 2")),
            ("t", tbl(vec![column("a", "int; DROP TABLE victim5", true)], vec![], vec![])),
        ],
    );
    let target = pg("t", vec![]);
    let script = script_of(&source, &target, &CompareOptions::default()).text;
    for line in script.split(['\n', '\r', '\u{2028}', '\u{85}']) {
        assert!(!line.trim_start().to_ascii_uppercase().starts_with("DROP TABLE VICTIM"), "an executable line out of a name or a definition: {line:?}\n{script:?}");
    }
    assert!(script.contains("-- NOT GENERATED: view x DROP TABLE victim; -- (review manually)"), "{script}");
    // The refused statement's title, with its table's name, is a comment too.
    assert!(script.lines().filter(|line| line.contains("victim5")).all(|line| line.starts_with("--")), "{script}");
}

#[test]
fn names_with_quotes_backticks_and_dots_are_quoted_in_the_statements() {
    let columns = || vec![column("we\"ird", "integer", true), column("back`tick", "integer", true)];
    let source = pg("s", vec![("dot.ted", tbl(columns(), vec![], vec![])), ("quo\"te", tbl(columns(), vec![], vec![]))]);
    let script = script_of(&source, &pg("t", vec![]), &CompareOptions::default()).text;
    assert!(script.contains("CREATE TABLE \"t\".\"dot.ted\"") && script.contains("CREATE TABLE \"t\".\"quo\"\"te\""), "{script}");
    assert!(script.contains("\"we\"\"ird\" integer") && script.contains("\"back`tick\" integer"), "{script}");
    let mysql_source = snapshot(ConnectionKind::Mysql, "a", vec![("dot.ted", tbl(columns(), vec![], vec![])), ("back`tick", tbl(columns(), vec![], vec![]))]);
    let script = script_of(&mysql_source, &snapshot(ConnectionKind::Mysql, "b", vec![]), &CompareOptions::default()).text;
    assert!(script.contains("CREATE TABLE `b`.`dot.ted`") && script.contains("CREATE TABLE `b`.`back``tick`"), "{script}");
}

#[test]
fn a_user_type_outside_the_default_schema_is_the_same_type_in_another_schema_and_is_written_for_the_target() {
    // `app.status` is how PostgreSQL prints a type that is not in the search path; in the target schema `public` it is `status`.
    let enum_column = |type_name: &str, default: &str| with_default(column("state", type_name, true), default);
    let source = pg("app", vec![("t", tbl(vec![enum_column("app.status", "'new'::app.status")], vec![], vec![])), ("u", tbl(vec![column("a", "integer", true)], vec![], vec![]))]);
    let target = pg("public", vec![("t", tbl(vec![enum_column("status", "'new'::status")], vec![], vec![])), ("u", tbl(vec![column("a", "integer", true)], vec![], vec![]))]);
    let result = run(&source, &target, &CompareOptions::default());
    assert!(result.objects.iter().all(|object| object.status == Status::Identical), "{:?}", result.objects);
    // A table created in the target names the type in the target's schema.
    let only = pg("app", vec![("v", tbl(vec![enum_column("app.status", "'new'::app.status")], vec![], vec![]))]);
    let created = run(&only, &pg("public", vec![]), &CompareOptions::default());
    let Change::CreateTable { columns, .. } = &created.objects[0].changes[0] else { panic!() };
    assert_eq!((columns[0].data_type.as_str(), columns[0].default.as_deref()), ("public.status", Some("'new'::public.status")));
    // An altered column too.
    let changed = pg("app", vec![("t", tbl(vec![enum_column("app.status", "'new'::app.status")], vec![], vec![]))]);
    let was = pg("public", vec![("t", tbl(vec![column("state", "text", true)], vec![], vec![]))]);
    let altered = run(&changed, &was, &CompareOptions::default());
    let [Change::AlterColumn { to, .. }] = altered.objects[0].changes.as_slice() else { panic!("{:?}", altered.objects[0].changes) };
    assert_eq!(to.data_type, "public.status");
}

#[test]
fn a_schema_name_is_stripped_only_where_it_qualifies_an_identifier() {
    // `data.id` is a column of `data`, not `dat` + `id`; a literal and a quoted identifier of another name stay as they are.
    assert_eq!(strip_namespace("SELECT data.id, a.t.x, \"a\".t.y, `a`.t.z, 'a.b' FROM a.t JOIN \"A\".u ON x.a.b", Some("a")), "SELECT data.id, t.x, t.y, t.z, 'a.b' FROM t JOIN \"A\".u ON x.a.b");
    assert_eq!(strip_namespace("SELECT a.1, a.", Some("a")), "SELECT a.1, a.");
    assert_eq!(requalify("x::app.status, myapp.status, 'app.status'", Some("app"), Some("public")), "x::public.status, myapp.status, 'app.status'");
    assert_eq!(requalify("app.t", Some("app"), Some("My Schema")), "\"My Schema\".t");
    // A view that differs only by such a qualifier is the same view.
    let source = pg("a", vec![("v", view("SELECT data.id FROM a.t"))]);
    let target = pg("b", vec![("v", view("SELECT data.id FROM b.t"))]);
    assert_eq!(run(&source, &target, &CompareOptions::default()).objects[0].status, Status::Identical);
}

fn my_column(name: &str, extra: &str) -> TableColumn {
    let mut column = with_default(column(name, "timestamp", false), "CURRENT_TIMESTAMP");
    column.attributes = Some(engine_driver_api::sql::ColumnAttributes { character_set: None, collation: None, extra: extra.into(), generation_expression: None });
    column
}

#[test]
fn mysql_on_update_and_invisible_are_compared_and_written() {
    let mysql = |name: &str, column: TableColumn| snapshot(ConnectionKind::Mysql, name, vec![("t", tbl(vec![column], vec![], vec![]))]);
    let source = mysql("a", my_column("at", "DEFAULT_GENERATED on update CURRENT_TIMESTAMP"));
    let target = mysql("b", my_column("at", "DEFAULT_GENERATED"));
    let result = run(&source, &target, &CompareOptions::default());
    assert_eq!(result.objects[0].status, Status::Different);
    assert!(result.objects[0].items[0].detail.contains("on update none \u{2192} CURRENT_TIMESTAMP"), "{:?}", result.objects[0].items);
    let script = script_of(&source, &target, &CompareOptions::default()).text;
    assert!(script.contains("MODIFY COLUMN `at` timestamp NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP"), "{script}");
    // MariaDB writes the same thing differently: not a difference.
    let mariadb = snapshot(ConnectionKind::Mariadb, "b", vec![("t", tbl(vec![my_column("at", "on update current_timestamp()")], vec![], vec![]))]);
    assert_eq!(run(&source, &mariadb, &CompareOptions::default()).objects[0].status, Status::Identical);
    // A new table or column keeps them.
    let created = script_of(&source, &snapshot(ConnectionKind::Mysql, "b", vec![]), &CompareOptions::default()).text;
    assert!(created.contains("`at` timestamp NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP"), "{created}");
    // Invisible.
    let hidden = mysql("a", my_column("at", "INVISIBLE"));
    let visible = mysql("b", my_column("at", ""));
    assert!(script_of(&hidden, &visible, &CompareOptions::default()).text.contains(" INVISIBLE"));
}

#[test]
fn an_index_with_a_sort_order_an_include_list_or_an_operator_class_is_not_a_plain_index() {
    let with_definition = |name: &str, definition: &str| TableIndex { definition: Some(definition.into()), ..index(name, &["a"], false) };
    for (definition, plain) in [
        ("CREATE INDEX i ON s.t USING btree (a)", true),
        ("CREATE INDEX i ON s.t USING btree (\"a\")", true),
        ("CREATE INDEX i ON s.t USING btree (a DESC)", false),
        ("CREATE INDEX i ON s.t USING btree (a) INCLUDE (b)", false),
        ("CREATE INDEX i ON s.t USING btree (a text_pattern_ops)", false),
        ("CREATE INDEX i ON s.t USING btree (a COLLATE \"C\")", false),
        ("CREATE INDEX i ON s.t USING btree (a NULLS FIRST)", false),
        ("CREATE INDEX i ON s.t USING btree (lower(a))", false),
        ("CREATE INDEX i ON s.t USING btree (a) WHERE a > 1", false),
    ] {
        let source = pg("s", vec![("t", tbl(vec![column("a", "text", true)], vec![with_definition("i", definition)], vec![]))]);
        let target = pg("t", vec![("t", tbl(vec![column("a", "text", true)], vec![], vec![]))]);
        let result = run(&source, &target, &CompareOptions::default());
        let object = &result.objects[0];
        assert_eq!(object.changes.iter().any(|c| matches!(c, Change::CreateIndex { .. })), plain, "{definition}");
        assert_eq!(object.notes.iter().any(|note| note.contains("not a plain index")), !plain, "{definition}: {:?}", object.notes);
    }
}

#[test]
fn a_sql_server_nonclustered_index_is_a_plain_index_unless_it_has_more_than_columns() {
    let mssql_index = |method: &str, definition: &str| TableIndex { method: Some(method.into()), definition: Some(definition.into()), ..index("ix", &["a"], false) };
    for (method, definition, plain) in [
        ("NONCLUSTERED", "CREATE NONCLUSTERED INDEX [ix] ON [dbo].[t] ([a])", true),
        ("NONCLUSTERED", "CREATE UNIQUE NONCLUSTERED INDEX [ix] ON [dbo].[t] ([a])", true),
        ("nonclustered", "CREATE NONCLUSTERED INDEX [ix] ON [dbo].[t] ([a])", true),
        ("NONCLUSTERED", "CREATE NONCLUSTERED INDEX [ix] ON [dbo].[t] ([a] DESC)", false),
        ("NONCLUSTERED", "CREATE NONCLUSTERED INDEX [ix] ON [dbo].[t] ([a]) INCLUDE ([b])", false),
        ("NONCLUSTERED", "CREATE NONCLUSTERED INDEX [ix] ON [dbo].[t] ([a]) WHERE ([a] IS NOT NULL)", false),
        ("NONCLUSTERED", "CREATE NONCLUSTERED INDEX [ix] ON [dbo].[t] (lower([a]))", false),
        ("CLUSTERED", "CREATE CLUSTERED INDEX [ix] ON [dbo].[t] ([a])", false),
        ("NONCLUSTERED COLUMNSTORE", "CREATE NONCLUSTERED COLUMNSTORE INDEX [ix] ON [dbo].[t] ([a])", false),
        ("CLUSTERED COLUMNSTORE", "CREATE CLUSTERED COLUMNSTORE INDEX [ix] ON [dbo].[t] ([a])", false),
        ("XML", "CREATE XML INDEX [ix] ON [dbo].[t] ([a])", false),
        ("SPATIAL", "CREATE SPATIAL INDEX [ix] ON [dbo].[t] ([a])", false),
        ("NONCLUSTERED HASH", "CREATE NONCLUSTERED HASH INDEX [ix] ON [dbo].[t] ([a])", false),
    ] {
        let source = snapshot(ConnectionKind::Mssql, "dbo", vec![("t", tbl(vec![column("a", "int", true)], vec![mssql_index(method, definition)], vec![]))]);
        let target = snapshot(ConnectionKind::Mssql, "dbo2", vec![("t", tbl(vec![column("a", "int", true)], vec![], vec![]))]);
        let result = run(&source, &target, &CompareOptions::default());
        let object = &result.objects[0];
        assert_eq!(object.changes.iter().any(|c| matches!(c, Change::CreateIndex { .. })), plain, "{method}: {definition}");
        assert_eq!(object.notes.iter().any(|note| note.contains("not a plain index")), !plain, "{method}: {definition}: {:?}", object.notes);
    }
    // A bracketed name that holds a `]`, a `,` or a `(` is still one plain column.
    for name in ["we]]ird", "a,b", "(x)"] {
        let definition = format!("CREATE NONCLUSTERED INDEX [ix] ON [dbo].[t] ([{}])", name.replace(']', "]]"));
        let source = snapshot(ConnectionKind::Mssql, "dbo", vec![("t", tbl(vec![column("a", "int", true)], vec![TableIndex { columns: vec!["a".into()], ..mssql_index("NONCLUSTERED", &definition) }], vec![]))]);
        let target = snapshot(ConnectionKind::Mssql, "dbo2", vec![("t", tbl(vec![column("a", "int", true)], vec![], vec![]))]);
        assert!(run(&source, &target, &CompareOptions::default()).objects[0].changes.iter().any(|c| matches!(c, Change::CreateIndex { .. })), "{definition}");
    }
    // The word is SQL Server's: another dialect's index called NONCLUSTERED is not a btree it can write.
    let source = pg("s", vec![("t", tbl(vec![column("a", "int", true)], vec![mssql_index("NONCLUSTERED", "CREATE INDEX i ON s.t (a)")], vec![]))]);
    let target = pg("t", vec![("t", tbl(vec![column("a", "int", true)], vec![], vec![]))]);
    assert!(run(&source, &target, &CompareOptions::default()).objects[0].notes.iter().any(|note| note.contains("not a plain index")));
}

#[test]
fn the_other_dialects_index_methods_keep_their_meaning() {
    for (kind, method, plain) in [
        (ConnectionKind::Postgres, "btree", true),
        (ConnectionKind::Postgres, "hash", false),
        (ConnectionKind::Postgres, "gin", false),
        (ConnectionKind::Postgres, "gist", false),
        (ConnectionKind::Mysql, "btree", true),
        (ConnectionKind::Mysql, "hash", false),
        (ConnectionKind::Mysql, "fulltext", false),
        (ConnectionKind::Mysql, "spatial", false),
        (ConnectionKind::Sqlite, "btree", true),
        (ConnectionKind::Duckdb, "art", true),
        (ConnectionKind::Clickhouse, "minmax", false),
    ] {
        let source = snapshot(kind, "s", vec![("t", tbl(vec![column("a", "int", true)], vec![TableIndex { method: Some(method.into()), ..index("ix", &["a"], false) }], vec![]))]);
        let mut target = snapshot(kind, "t", vec![("t", tbl(vec![column("a", "int", true)], vec![], vec![]))]);
        target.qualifier = Some("t".into());
        let result = run(&source, &target, &CompareOptions::default());
        let object = &result.objects[0];
        let created = object.changes.iter().any(|c| matches!(c, Change::CreateIndex { .. }));
        // ClickHouse cannot write an index at all; the rest write one exactly when it is a btree.
        assert_eq!(created, plain && kind != ConnectionKind::Clickhouse, "{kind:?} {method}: {:?}", object.notes);
    }
}

#[test]
fn narrowing_a_column_is_marked_may_lose_data_and_not_checked_by_default() {
    let source = pg("s", vec![("t", tbl(vec![column("a", "character varying(50)", true), column("b", "integer", true), column("c", "integer", false)], vec![], vec![])), ("w", tbl(vec![column("a", "bigint", true)], vec![], vec![]))]);
    let target = pg("t", vec![("t", tbl(vec![column("a", "character varying(255)", true), column("b", "text", true), column("c", "integer", true)], vec![], vec![])), ("w", tbl(vec![column("a", "integer", true)], vec![], vec![]))]);
    let result = run(&source, &target, &CompareOptions::default());
    let narrowed = find(&result, "t");
    assert!(narrowed.risky && !narrowed.default_included());
    // varchar(255) -> varchar(50), text -> integer and NULL -> NOT NULL.
    assert!(narrowed.items.iter().filter(|item| item.detail.contains("may lose data")).count() == 3, "{:?}", narrowed.items);
    // integer -> bigint is.
    let widened = find(&result, "w");
    assert!(!widened.risky && widened.default_included());
}

#[test]
fn a_table_that_cannot_be_created_takes_its_indexes_and_foreign_keys_and_the_keys_pointing_at_it_out_of_what_runs() {
    let bad = tbl(vec![column("id", "int; DROP TABLE victim", true)], vec![index("bad_ix", &["id"], false)], vec![]);
    let child = tbl(vec![column("p", "integer", true)], vec![], vec![fk("child_fk", &["p"], "s.bad", &["id"], "CASCADE")]);
    let good = tbl(vec![column("a", "integer", true)], vec![index("good_ix", &["a"], false)], vec![]);
    let source = pg("s", vec![("bad", bad), ("child", child), ("good", good)]);
    let target = pg("t", vec![]);
    let dialect = dialect_for(ConnectionKind::Postgres).unwrap();
    let result = run(&source, &target, &CompareOptions::default());
    let included = vec![true; result.objects.len()];
    let assembly = assemble(&result, &included, &source, &target, dialect);
    let titles: Vec<String> = assembly.executable_changes().iter().map(Change::title).collect();
    assert_eq!(titles, ["Create table t.child", "Create table t.good", "Create index good_ix on t.good"], "{titles:?}");
}

#[test]
fn names_that_differ_only_in_case_stop_a_case_folding_compare() {
    let mysql = |objects: Vec<(&str, SnapObject)>| snapshot(ConnectionKind::Mysql, "a", objects);
    let both = mysql(vec![("Orders", tbl(vec![column("a", "int", true)], vec![], vec![])), ("orders", tbl(vec![column("a", "int", true)], vec![], vec![]))]);
    let dialect = dialect_for(ConnectionKind::Mysql).unwrap();
    let error = check_names(&both, &mysql(vec![]), dialect, &CompareOptions::default()).unwrap_err();
    assert!(error.contains("source") && error.contains("Orders") && error.contains("orders"), "{error}");
    // PostgreSQL keeps them apart, unless the option folds them.
    let pg_dialect = dialect_for(ConnectionKind::Postgres).unwrap();
    let pg_both = pg("a", vec![("Orders", tbl(vec![column("a", "int", true)], vec![], vec![])), ("orders", tbl(vec![column("a", "int", true)], vec![], vec![]))]);
    assert!(check_names(&pg_both, &pg("b", vec![]), pg_dialect, &CompareOptions::default()).is_ok());
    assert!(check_names(&pg_both, &pg("b", vec![]), pg_dialect, &CompareOptions { ignore_case: true, ..CompareOptions::default() }).is_err());
}

#[test]
fn a_foreign_key_to_a_table_with_a_dot_in_its_name_keeps_the_name_whole() {
    let source = pg("s", vec![("c", tbl(vec![column("p", "integer", true)], vec![], vec![fk("f", &["p"], "s.we.ird", &["id"], "CASCADE")]))]);
    let created = run(&source, &pg("t", vec![]), &CompareOptions::default());
    let fks: Vec<&ForeignKeySpec> = created.objects[0].changes.iter().filter_map(|c| if let Change::AddForeignKey { foreign_key, .. } = c { Some(foreign_key) } else { None }).collect();
    assert_eq!(fks[0].ref_table, TableId::new(Some("t"), "we.ird"));
}

#[test]
fn the_ddl_pane_finds_each_side_by_the_name_the_compare_matched() {
    // `Orders` in the source is `orders` in the target (names folded): the diff says which.
    let source = snapshot(ConnectionKind::Mysql, "a", vec![("Orders", tbl(vec![column("a", "int", true)], vec![], vec![]))]);
    let target = snapshot(ConnectionKind::Mysql, "b", vec![("orders", tbl(vec![column("a", "bigint", true)], vec![], vec![]))]);
    let result = run(&source, &target, &CompareOptions::default());
    assert_eq!((result.objects[0].name.as_str(), result.objects[0].target_name.as_deref()), ("Orders", Some("orders")));
}

#[test]
fn a_reference_with_a_leading_dot_is_a_table_of_the_schema_with_no_name() {
    assert_eq!(split_reference(".p", Some("app")), (false, None, "p"));
    assert_eq!(split_reference("p", Some("app")), (true, None, "p"));
    assert_eq!(split_reference("app.p", Some("app")), (true, None, "p"));
    assert_eq!(split_reference("crm.p", Some("app")), (false, Some("crm"), "p"));
}
