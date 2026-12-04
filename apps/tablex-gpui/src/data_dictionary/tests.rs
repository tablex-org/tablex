use engine_driver_api::sql::{ConstraintKind, TableColumn, TableConstraint, TableForeignKey, TableIndex, TableProperties};

use super::*;

fn labels() -> Labels {
    let words = |text: &str| text.to_owned();
    Labels {
        lang: words("en"),
        title: words("Data dictionary"),
        connection: words("Connection"),
        scope: words("Schema"),
        generated: words("Generated"),
        contents: words("Contents"),
        empty: words("No tables or views"),
        table: words("Table"),
        view: words("View"),
        materialized_view: words("Materialized view"),
        collection: words("Collection"),
        rows: words("Rows (estimate)"),
        columns: words("Columns"),
        number: words("#"),
        name: words("Name"),
        data_type: words("Type"),
        nullable: words("Nullable"),
        default: words("Default"),
        primary_key: words("PK"),
        comment: words("Comment"),
        keys: words("Keys"),
        foreign_keys: words("Foreign keys"),
        indexes: words("Indexes"),
        unique: words("Unique"),
        method: words("Method"),
        on_delete: words("on delete"),
        on_update: words("on update"),
        definition: words("Definition"),
        validator: words("Validator"),
        error: words("Could not be read"),
        yes: words("yes"),
        no: words("no"),
        key_primary: words("Primary key"),
        key_unique: words("Unique key"),
    }
}

fn column(name: &str, data_type: &str, nullable: bool) -> TableColumn {
    TableColumn { name: name.into(), data_type: data_type.into(), nullable, ..TableColumn::default() }
}

/// customers and orders (a table each, with keys, a foreign key and an index) and a view over them, plus one that failed.
fn three_tables() -> Dictionary {
    let mut id = column("id", "integer", false);
    id.primary_key = true;
    id.default_expression = Some("nextval('customers_id_seq'::regclass)".into());
    let mut email = column("email", "text", false);
    email.comment = Some("Login | contact".into());
    let customers = TableProperties {
        columns: vec![id.clone(), email],
        keys: Some(vec![
            TableConstraint { name: "customers_pkey".into(), kind: ConstraintKind::PrimaryKey, columns: vec!["id".into()], definition: None },
            TableConstraint { name: "customers_email_key".into(), kind: ConstraintKind::Unique, columns: vec!["email".into()], definition: None },
            TableConstraint { name: "customers_email_check".into(), kind: ConstraintKind::Check, columns: Vec::new(), definition: Some("email <> ''".into()) },
        ]),
        indexes: Some(vec![
            TableIndex { name: "customers_pkey".into(), columns: vec!["id".into()], unique: true, primary: true, method: Some("btree".into()), definition: None },
            TableIndex { name: "customers_email_key".into(), columns: vec!["email".into()], unique: true, primary: false, method: Some("btree".into()), definition: None },
        ]),
        ..TableProperties::default()
    };
    let mut note = column("note", "text", true);
    note.comment = Some("Free text.\nLine two with `code` and <b>tags</b>".into());
    let orders = TableProperties {
        columns: vec![id, column("customer_id", "integer", false), note],
        foreign_keys: Some(vec![TableForeignKey {
            name: "orders_customer_fk".into(),
            table: "orders".into(),
            columns: vec!["customer_id".into()],
            referenced_table: "customers".into(),
            referenced_columns: vec!["id".into()],
            on_update: Some("NO ACTION".into()),
            on_delete: Some("CASCADE".into()),
            definition: None,
        }]),
        indexes: Some(vec![TableIndex { name: "orders_customer_idx".into(), columns: vec!["customer_id".into()], unique: false, primary: false, method: Some("btree".into()), definition: None }]),
        ..TableProperties::default()
    };
    let view = TableProperties { columns: vec![column("name", "text", true)], ddl: Some("CREATE VIEW recent AS\nSELECT email AS name FROM customers".into()), ..TableProperties::default() };
    let stats = |rows, comment: &str| CatalogNote { rows: Some(rows), comment: Some(comment.into()) };
    let mut broken = DictObject::new("ledger", ObjectKind::Table);
    broken.error = Some("permission denied for table ledger".into());
    Dictionary {
        connection: "Shop (staging)".into(),
        scope: "shop.public".into(),
        generated: "2026-12-02 09:30".into(),
        tool: "tablex 0.1.16".into(),
        objects: vec![
            object_from("customers", ObjectKind::Table, &customers, Some(&stats(1_234_567, "People who buy")), Include::default()),
            object_from("orders", ObjectKind::Table, &orders, Some(&stats(42, "")), Include::default()),
            object_from("recent", ObjectKind::View, &view, None, Include::default()),
            broken,
        ],
        labels: labels(),
    }
}

fn golden(name: &str, actual: &str) {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/data_dictionary/golden").join(name);
    if std::env::var_os("TABLEX_BLESS_GOLDEN").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, actual).unwrap();
    }
    let expected = std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error} (TABLEX_BLESS_GOLDEN=1 writes it)", path.display()));
    assert_eq!(actual, expected, "{name} differs from its golden file (TABLEX_BLESS_GOLDEN=1 rewrites it)");
}

#[test]
fn markdown_of_three_tables_matches_its_golden_file() {
    golden("three_tables.md", &Format::Markdown.render(&three_tables()));
}

#[test]
fn html_of_three_tables_matches_its_golden_file() {
    golden("three_tables.html", &Format::Html.render(&three_tables()));
}

#[test]
fn what_the_user_left_out_is_not_in_the_object() {
    let dictionary = three_tables();
    let none = Include { indexes: false, foreign_keys: false, definitions: false, row_estimates: false };
    let customers = object_from("customers", ObjectKind::Table, &TableProperties { columns: vec![column("id", "integer", false)], indexes: Some(vec![TableIndex { name: "i".into(), columns: vec!["id".into()], unique: false, primary: false, method: None, definition: None }]), ..TableProperties::default() }, Some(&CatalogNote { rows: Some(5), comment: None }), none);
    assert!(customers.indexes.is_empty() && customers.rows.is_none() && customers.foreign_keys.is_empty());
    let view = object_from("v", ObjectKind::View, &TableProperties { ddl: Some("CREATE VIEW v AS SELECT 1".into()), ..TableProperties::default() }, None, none);
    assert!(view.definition.is_none());
    // The primary key's own index is not listed twice; a constraint that is not a key (a check) is not a key.
    let listed = &dictionary.objects[0];
    assert_eq!(listed.indexes.iter().map(|index| index.name.as_str()).collect::<Vec<_>>(), ["customers_email_key"]);
    assert_eq!(listed.keys.iter().map(|key| key.name.as_str()).collect::<Vec<_>>(), ["customers_pkey", "customers_email_key"]);
}

#[test]
fn a_primary_key_the_driver_only_flags_on_the_columns_is_still_a_key() {
    let mut id = column("id", "integer", false);
    id.primary_key = true;
    let object = object_from("t", ObjectKind::Table, &TableProperties { columns: vec![id], ..TableProperties::default() }, None, Include::default());
    assert_eq!(object.keys, [DictKey { name: String::new(), kind: KeyKind::Primary, columns: vec!["id".into()] }]);
    let text = Format::Markdown.render(&Dictionary { objects: vec![object], ..three_tables() });
    assert!(text.contains("- Primary key: `id`"), "{text}");
}

#[test]
fn markdown_escapes_pipes_line_breaks_backticks_and_markup_in_a_comment() {
    let mut object = DictObject::new("odd`name", ObjectKind::Table);
    object.comment = Some("a | b\nsecond `line` <script>alert(1)</script> *bold* [x](y) # not a heading".into());
    object.columns = vec![DictColumn { name: "a|b".into(), data_type: "text".into(), nullable: true, default: Some("'x|y'".into()), primary_key: false, comment: Some("1 | 2\n3".into()) }];
    let text = Format::Markdown.render(&Dictionary { objects: vec![object], ..three_tables() });
    // The title is a code span with a longer fence than the backtick it holds.
    assert!(text.contains("## ``odd`name``"), "{text}");
    assert!(text.contains("> a | b<br>second \\`line\\` \\<script\\>alert(1)\\</script\\> \\*bold\\* \\[x\\](y) \\# not a heading"), "{text}");
    // A pipe in a cell is escaped, in a code span too, so the row keeps its cells; a line break is `<br>`.
    let row = text.lines().find(|line| line.starts_with("| 1 |")).unwrap();
    assert_eq!(row, "| 1 | `a\\|b` | `text` | yes | `'x\\|y'` |  | 1 \\| 2<br>3 |");
    assert!(!text.contains("<script>"), "no raw tag reaches the file");
}

#[test]
fn markdown_fences_a_definition_with_more_backticks_than_it_holds() {
    let mut view = DictObject::new("v", ObjectKind::View);
    view.definition = Some("SELECT '```' AS fence".into());
    let text = Format::Markdown.render(&Dictionary { objects: vec![view], ..three_tables() });
    assert!(text.contains("````sql\nSELECT '```' AS fence\n````"), "{text}");
}

#[test]
fn html_escapes_a_script_in_a_comment_and_has_no_script_of_its_own() {
    let mut object = DictObject::new("<img src=x onerror=alert(1)>", ObjectKind::Table);
    object.comment = Some("<script>alert('x')</script> & \"quoted\"\nsecond".into());
    object.definition = Some("SELECT '<b>' FROM t".into());
    let html = Format::Html.render(&Dictionary { objects: vec![object], ..three_tables() });
    assert!(!html.contains("<script") && !html.contains("<img"), "{html}");
    assert!(html.contains("&lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt; &amp; &quot;quoted&quot;<br>second"), "{html}");
    assert!(html.contains("<details>") && html.contains("SELECT &#39;&lt;b&gt;&#39; FROM t"), "a definition is collapsed and escaped");
    assert!(html.contains("prefers-color-scheme:dark") && html.contains("position:sticky"), "light and dark, a sticky contents column");
    assert!(html.contains("default-src 'none'"), "the page allows no script, image or font");
}

#[test]
fn no_host_or_user_name_is_part_of_what_a_file_says() {
    // The header is the connection's name, the scope, the time and the version: nothing else is in a `Dictionary` to leak.
    let text = Format::Markdown.render(&three_tables());
    let header: Vec<&str> = text.lines().take(7).collect();
    assert_eq!(header, ["# Data dictionary: shop.public", "", "- **Connection:** Shop (staging)", "- **Schema:** shop.public", "- **Generated:** 2026-12-02 09:30", "- tablex 0.1.16", ""]);
}

#[test]
fn an_empty_dictionary_says_so_and_has_no_contents() {
    let text = Format::Markdown.render(&Dictionary { objects: Vec::new(), ..three_tables() });
    assert!(text.contains("No tables or views") && !text.contains("## Contents"));
    assert!(Format::Html.render(&Dictionary { objects: Vec::new(), ..three_tables() }).contains("<p>No tables or views</p>"));
}

#[test]
fn row_estimates_are_grouped_and_say_they_are_estimates() {
    let text = Format::Markdown.render(&three_tables());
    assert!(text.contains("*Table* \u{b7} Rows (estimate): ~1,234,567"), "{text}");
}

#[test]
fn a_materialized_view_has_columns_indexes_a_definition_and_an_estimate_but_no_keys() {
    let properties = TableProperties {
        columns: vec![column("day", "date", true)],
        keys: Some(vec![TableConstraint { name: "k".into(), kind: ConstraintKind::Unique, columns: vec!["day".into()], definition: None }]),
        indexes: Some(vec![TableIndex { name: "daily_day_idx".into(), columns: vec!["day".into()], unique: true, primary: false, method: Some("btree".into()), definition: None }]),
        ddl: Some("SELECT day FROM t".into()),
        ..TableProperties::default()
    };
    let object = object_from("daily", ObjectKind::MaterializedView, &properties, Some(&CatalogNote { rows: Some(30), comment: None }), Include::default());
    assert_eq!((object.rows, object.keys.len(), object.indexes.len(), object.definition.as_deref()), (Some(30), 0, 1, Some("SELECT day FROM t")));
    let text = Format::Markdown.render(&Dictionary { objects: vec![object], ..three_tables() });
    assert!(text.contains("*Materialized view* \u{b7} Rows (estimate): ~30") && text.contains("`daily_day_idx`") && text.contains("**Definition**"), "{text}");
}

#[test]
fn an_underscore_inside_a_word_is_left_alone_and_one_that_could_be_emphasis_is_escaped() {
    assert_eq!(super::markdown::text("user_id and _lead_ and a__b"), "user_id and \\_lead\\_ and a\\_\\_b");
}
