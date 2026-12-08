use super::*;
use ConnectionKind::*;

fn column(name: &str, data_type: &str, nullable: bool, comment: Option<&str>) -> Column {
    Column { name: name.into(), data_type: data_type.into(), nullable, primary_key: name == "id", comment: comment.map(str::to_owned) }
}

fn orders() -> Table {
    Table {
        schema: "public".into(),
        name: "orders".into(),
        comment: Some("Customer orders".into()),
        columns: vec![
            column("id", "bigint", false, Some("Primary key")),
            column("customer_name", "character varying(255)", false, None),
            column("total", "numeric(10,2)", true, None),
            column("created_at", "timestamp with time zone", false, None),
            column("type", "text", true, None),
            column("meta", "jsonb", true, None),
            column("tags", "text[]", true, None),
        ],
    }
}

fn default_of(language: Language, naming: Naming, table: &Table) -> String {
    render(table, PostgreSql, language, naming, template_for(language)).expect("the shipped template is valid")
}

#[test]
fn rust_is_a_serde_struct_with_option_for_nullable_columns_and_a_rename_for_a_raw_field() {
    assert_eq!(
        default_of(Language::Rust, Naming::Language, &orders()),
        "use serde::{Deserialize, Serialize};

/// Customer orders
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Orders {
    /// Primary key
    pub id: i64,
    pub customer_name: String,
    pub total: Option<rust_decimal::Decimal>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    #[serde(rename = \"type\")]
    pub r#type: Option<String>,
    pub meta: Option<serde_json::Value>,
    pub tags: Option<Vec<String>>,
}
"
    );
}

#[test]
fn go_is_a_struct_with_db_and_json_tags_and_pointers_for_nullable_columns() {
    assert_eq!(
        default_of(Language::Go, Naming::Language, &orders()),
        "package model

import \"encoding/json\"
import \"time\"

// Orders Customer orders
type Orders struct {
	// Primary key
	Id int64 `db:\"id\" json:\"id\"`
	CustomerName string `db:\"customer_name\" json:\"customer_name\"`
	Total *string `db:\"total\" json:\"total\"`
	CreatedAt time.Time `db:\"created_at\" json:\"created_at\"`
	Type *string `db:\"type\" json:\"type\"`
	Meta json.RawMessage `db:\"meta\" json:\"meta\"`
	Tags []string `db:\"tags\" json:\"tags\"`
}
"
    );
}

#[test]
fn typescript_is_an_interface_with_null_unions_and_keeps_the_database_names() {
    assert_eq!(
        default_of(Language::TypeScript, Naming::Language, &orders()),
        "/** Customer orders */
export interface Orders {
  /** Primary key */
  id: number;
  customer_name: string;
  total: string | null;
  created_at: string;
  type: string | null;
  meta: unknown | null;
  tags: string[] | null;
}
"
    );
}

#[test]
fn python_has_a_dataclass_and_a_pydantic_model_with_their_imports_merged_and_sorted() {
    assert_eq!(
        default_of(Language::PythonDataclass, Naming::Language, &orders()),
        "from dataclasses import dataclass
from datetime import datetime
from decimal import Decimal
from typing import Any, Optional


@dataclass
class Orders:
    \"\"\"Customer orders\"\"\"

    # Primary key
    id: int
    customer_name: str
    total: Optional[Decimal]
    created_at: datetime
    type: Optional[str]
    meta: Optional[Any]
    tags: Optional[list[str]]
"
    );
    let pydantic = default_of(Language::PythonPydantic, Naming::Language, &orders());
    assert!(pydantic.starts_with("from datetime import datetime\nfrom decimal import Decimal\nfrom pydantic import BaseModel\nfrom typing import Any, Optional\n\n\nclass Orders(BaseModel):\n"), "{pydantic}");
    assert!(pydantic.contains("    total: Optional[Decimal] = None\n") && pydantic.contains("    id: int\n") && !pydantic.contains("id: int ="), "{pydantic}");
}

#[test]
fn java_and_kotlin_and_csharp_write_a_record_with_commas_between_the_components_only() {
    assert_eq!(
        default_of(Language::Java, Naming::Language, &orders()),
        "import java.math.BigDecimal;
import java.time.OffsetDateTime;
import java.util.List;

/** Customer orders */
public record Orders(
    /** Primary key */
    long id,
    String customerName,
    BigDecimal total,
    OffsetDateTime createdAt,
    String type,
    String meta,
    List<String> tags
) {}
"
    );
    assert_eq!(
        default_of(Language::Kotlin, Naming::Language, &orders()),
        "import java.math.BigDecimal
import java.time.OffsetDateTime

/** Customer orders */
data class Orders(
    /** Primary key */
    val id: Long,
    val customerName: String,
    val total: BigDecimal?,
    val createdAt: OffsetDateTime,
    val type: String?,
    val meta: String?,
    val tags: List<String>?
)
"
    );
    assert_eq!(
        default_of(Language::CSharp, Naming::Language, &orders()),
        "using System;
using System.Collections.Generic;

/// <summary>Customer orders</summary>
public record Orders(
    /// <summary>Primary key</summary>
    long Id,
    string CustomerName,
    decimal? Total,
    DateTimeOffset CreatedAt,
    string? Type,
    string? Meta,
    List<string>? Tags
);
"
    );
}

#[test]
fn the_naming_option_changes_the_fields_and_the_rename_follows() {
    let table = Table { schema: String::new(), name: "order_items".into(), comment: None, columns: vec![column("itemId", "integer", false, None), column("unit_price", "numeric", false, None)] };
    let camel = default_of(Language::Rust, Naming::Camel, &table);
    assert!(!camel.contains("rename = \"itemId\"") && camel.contains("    pub itemId: i32,\n"), "{camel}");
    assert!(camel.contains("    #[serde(rename = \"unit_price\")]\n    pub unitPrice: rust_decimal::Decimal,\n"), "{camel}");
    assert!(camel.contains("pub struct OrderItems {"), "{camel}");
    let as_is = default_of(Language::Rust, Naming::AsIs, &table);
    assert!(!as_is.contains("serde(rename"), "{as_is}");
    let pascal = default_of(Language::TypeScript, Naming::Pascal, &table);
    assert!(pascal.contains("  ItemId: number;\n  UnitPrice: string;\n"), "{pascal}");
}

#[test]
fn two_columns_that_write_the_same_field_get_distinct_names() {
    let table = Table { schema: String::new(), name: "t".into(), comment: None, columns: vec![column("a b", "text", false, None), column("a_b", "text", false, None), column("a-b", "text", false, None)] };
    let out = default_of(Language::Rust, Naming::Language, &table);
    assert!(out.contains("    #[serde(rename = \"a b\")]\n    pub a_b: String,\n    #[serde(rename = \"a_b\")]\n    pub a_b_2: String,\n"), "{out}");
    assert!(out.contains("    #[serde(rename = \"a-b\")]\n    pub a_b_3: String,\n"), "{out}");
}

#[test]
fn a_table_without_columns_and_without_a_comment_is_still_valid_text() {
    let table = Table { schema: String::new(), name: "empty".into(), comment: None, columns: Vec::new() };
    assert_eq!(default_of(Language::PythonDataclass, Naming::Language, &table), "from dataclasses import dataclass\n\n\n@dataclass\nclass Empty:\n    pass\n");
    assert_eq!(default_of(Language::Rust, Naming::Language, &table), "use serde::{Deserialize, Serialize};\n\n#[derive(Debug, Clone, Serialize, Deserialize)]\npub struct Empty {\n}\n");
}

#[test]
fn a_clickhouse_nullable_type_makes_the_field_optional_and_a_comment_stays_on_one_line() {
    let table = Table {
        schema: String::new(),
        name: "events".into(),
        comment: Some("two\nlines */ here".into()),
        columns: vec![column("note", "Nullable(String)", false, Some("a\n  b"))],
    };
    let out = render(&table, ClickHouse, Language::Kotlin, Naming::Language, template_for(Language::Kotlin)).unwrap();
    assert!(out.contains("val note: String?\n") && out.contains("/** two lines * / here */") && out.contains("    /** a b */\n"), "{out}");
}

#[test]
fn a_user_template_can_use_every_name_and_a_bad_one_says_where() {
    let template = "{{table}}/{{schema}}/{{table_snake}}/{{table_camel}}/{{table_pascal}}/{{type_name}}\n{{#columns}}{{index}}:{{column}}:{{name}}:{{type}}:{{base_type}}:{{nullable}}:{{primary_key}}:{{first}}:{{last}}\n{{/columns}}";
    let table = Table { schema: "s".into(), name: "My Table".into(), comment: None, columns: vec![column("id", "integer", false, None), column("x", "text", true, None)] };
    assert_eq!(
        render(&table, Sqlite, Language::Rust, Naming::Language, template).unwrap(),
        "My Table/s/my_table/myTable/MyTable/MyTable\n1:id:id:i64:i64:false:true:true:false\n2:x:x:Option<String>:String:true:false:false:true\n"
    );
    assert_eq!(render(&table, Sqlite, Language::Rust, Naming::Language, "{{#columns}}").unwrap_err().line, 1);
}

#[test]
fn every_language_has_a_template_that_parses_an_extension_and_an_id_that_finds_it_again() {
    for language in Language::ALL {
        assert!(Template::parse(template_for(language)).is_ok(), "{language:?}");
        assert_eq!(Language::from_id(language.id()), Some(language));
        assert!(!language.extension().is_empty() && !language.label().is_empty());
    }
    assert_eq!(Language::from_id("cobol"), None);
    assert_eq!(Naming::ALL.len(), 5);
}
