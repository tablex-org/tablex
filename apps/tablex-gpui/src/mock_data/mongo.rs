//! Test data for a MongoDB collection: the generators make text, and this turns each cell into the BSON value of the field's kind
//! (the kind the sample of the collection found), and a row into a document.

use bson::{oid::ObjectId, Bson, Document};
use serde_json::{Map, Value};

/// The type the generators' inference reads a field of BSON type `bson_type` as (it knows SQL types, not BSON ones).
pub fn inference_type(bson_type: &str) -> &'static str {
    match bson_type {
        "string" => "text",
        "int" => "int",
        "long" => "bigint",
        "double" => "double precision",
        "decimal" => "decimal(20,4)",
        "bool" => "boolean",
        "date" => "timestamp",
        // The 32 hex digits of a UUID make an ObjectId (`value_of`).
        "objectId" => "uuid",
        "object" | "array" => "json",
        "binData" => "bytea",
        _ => "unsupported",
    }
}

/// The BSON value that `text`, made by a generator, is in a field of type `bson_type`.
pub fn value_of(bson_type: &str, text: &str) -> Result<Bson, String> {
    let trimmed = text.trim();
    let bad = |what: &str| format!("\"{text}\" is not {what}");
    Ok(match bson_type {
        "int" => Bson::Int32(trimmed.parse().map_err(|_| bad("an int"))?),
        "long" => Bson::Int64(trimmed.parse().map_err(|_| bad("a long"))?),
        "double" => Bson::Double(trimmed.parse().map_err(|_| bad("a double"))?),
        "decimal" => Bson::Decimal128(trimmed.parse().map_err(|_| bad("a decimal"))?),
        "bool" => Bson::Boolean(match trimmed {
            "true" | "1" => true,
            "false" | "0" => false,
            _ => return Err(bad("a bool")),
        }),
        "date" => {
            let moment = chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S")
                .or_else(|_| chrono::NaiveDate::parse_from_str(trimmed, "%Y-%m-%d").map(|day| day.and_time(chrono::NaiveTime::MIN)))
                .map_err(|_| bad("a date"))?;
            Bson::DateTime(bson::DateTime::from_millis(moment.and_utc().timestamp_millis()))
        }
        "objectId" => {
            let digits: String = trimmed.chars().filter(|c| *c != '-').take(24).collect();
            Bson::ObjectId(ObjectId::parse_str(&digits).map_err(|_| bad("an ObjectId"))?)
        }
        "object" | "array" => {
            let json: Value = serde_json::from_str(trimmed).map_err(|_| bad("JSON"))?;
            match (Bson::try_from(json).map_err(|_| bad("JSON"))?, bson_type) {
                // The JSON generator makes an object: an array field holds it as its one element.
                (object @ Bson::Document(_), "array") => Bson::Array(vec![object]),
                (value @ Bson::Document(_), _) | (value @ Bson::Array(_), "array") => value,
                _ => return Err(bad(if bson_type == "array" { "an array" } else { "an object" })),
            }
        }
        "binData" => {
            let digits = trimmed.strip_prefix("0x").ok_or_else(|| bad("bytes"))?;
            let bytes = (0..digits.len() / 2).map(|at| u8::from_str_radix(digits.get(at * 2..at * 2 + 2)?, 16).ok()).collect::<Option<Vec<u8>>>().ok_or_else(|| bad("bytes"))?;
            Bson::Binary(bson::Binary { subtype: bson::spec::BinarySubtype::Generic, bytes })
        }
        _ => Bson::String(text.to_owned()),
    })
}

/// The document of a generated row: the fields of `kinds` (`(name, BSON type)`, in the order of the sample) that the row has, then
/// a new ObjectId as `_id` first when `mint_id` (the generated cells are strings or null).
pub fn document_of(row: &Map<String, Value>, kinds: &[(String, String)], mint_id: bool) -> Result<Document, String> {
    let mut document = Document::new();
    if mint_id {
        document.insert("_id", ObjectId::new());
    }
    for (name, bson_type) in kinds {
        let value = match row.get(name) {
            None => continue,
            Some(Value::Null) => Bson::Null,
            Some(Value::String(text)) => value_of(bson_type, text).map_err(|message| format!("{name}: {message}"))?,
            Some(_) => return Err(format!("{name}: the generated value is not text")),
        };
        document.insert(name.as_str(), value);
    }
    Ok(document)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_cell_becomes_the_value_of_the_fields_kind() {
        assert_eq!(value_of("int", " 42 "), Ok(Bson::Int32(42)));
        assert_eq!(value_of("long", "9000000000"), Ok(Bson::Int64(9_000_000_000)));
        assert_eq!(value_of("double", "12.5"), Ok(Bson::Double(12.5)));
        assert_eq!(value_of("bool", "false"), Ok(Bson::Boolean(false)));
        assert_eq!(value_of("string", "O'Neil"), Ok(Bson::String("O'Neil".into())));
        assert_eq!(value_of("date", "2024-03-01 10:20:30"), Ok(Bson::DateTime(bson::DateTime::from_millis(1_709_288_430_000))));
        assert_eq!(value_of("date", "2024-03-01"), Ok(Bson::DateTime(bson::DateTime::from_millis(1_709_251_200_000))));
        assert!(matches!(value_of("decimal", "12.34"), Ok(Bson::Decimal128(_))));
        assert!(matches!(value_of("objectId", "123e4567-e89b-42d3-a456-426614174000"), Ok(Bson::ObjectId(_))));
        assert_eq!(value_of("binData", "0x00ff"), Ok(Bson::Binary(bson::Binary { subtype: bson::spec::BinarySubtype::Generic, bytes: vec![0, 255] })));
        assert!(matches!(value_of("object", r#"{"id": 1}"#), Ok(Bson::Document(_))));
        assert!(matches!(value_of("array", r#"{"id": 1}"#), Ok(Bson::Array(items)) if items.len() == 1));
    }

    #[test]
    fn a_cell_the_kind_cannot_hold_is_named() {
        assert_eq!(value_of("int", "12.5"), Err("\"12.5\" is not an int".into()));
        assert_eq!(value_of("int", "3000000000"), Err("\"3000000000\" is not an int".into()));
        assert!(value_of("object", "[1]").is_err() && value_of("date", "soon").is_err() && value_of("bool", "maybe").is_err());
    }

    #[test]
    fn a_row_is_a_document_with_a_new_id_in_the_order_of_the_sample() {
        let kinds = vec![("name".to_owned(), "string".to_owned()), ("qty".to_owned(), "int".to_owned()), ("note".to_owned(), "string".to_owned())];
        let row = json!({ "qty": "7", "note": null, "name": "Ann" });
        let document = document_of(row.as_object().unwrap(), &kinds, true).unwrap();
        assert_eq!(document.keys().collect::<Vec<_>>(), ["_id", "name", "qty", "note"]);
        assert!(matches!(document.get("_id"), Some(Bson::ObjectId(_))));
        assert_eq!((document.get("qty"), document.get("note")), (Some(&Bson::Int32(7)), Some(&Bson::Null)));
        let without = document_of(row.as_object().unwrap(), &kinds, false).unwrap();
        assert!(without.get("_id").is_none());
        assert_eq!(document_of(json!({ "qty": "x" }).as_object().unwrap(), &kinds, false), Err("qty: \"x\" is not an int".into()));
    }
}
