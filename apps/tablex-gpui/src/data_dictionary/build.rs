//! A [`DictObject`] from what a SQL driver describes (`describe_object`, or a page of the schema-wide properties listing).

use engine_driver_api::sql::{ConstraintKind, TableProperties};

use super::{DictColumn, DictForeignKey, DictIndex, DictKey, DictObject, KeyKind, ObjectKind};

/// What the user asked the file to hold besides the columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Include {
    pub indexes: bool,
    pub foreign_keys: bool,
    pub definitions: bool,
    pub row_estimates: bool,
}

impl Default for Include {
    fn default() -> Self {
        Self { indexes: true, foreign_keys: true, definitions: true, row_estimates: true }
    }
}

/// What the server's catalog says of the object besides its columns (see `table_stats`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CatalogNote {
    pub rows: Option<u64>,
    pub comment: Option<String>,
}

/// The entry of a table or view `name`.
pub fn object_from(name: &str, kind: ObjectKind, properties: &TableProperties, note: Option<&CatalogNote>, include: Include) -> DictObject {
    let table = kind == ObjectKind::Table;
    let mut object = DictObject::new(name, kind);
    object.comment = note.and_then(|note| note.comment.clone()).filter(|comment| !comment.trim().is_empty());
    if include.row_estimates && kind != ObjectKind::View {
        object.rows = note.and_then(|note| note.rows);
    }
    object.columns = properties
        .columns
        .iter()
        .map(|column| DictColumn {
            name: column.name.clone(),
            data_type: column.data_type.clone(),
            nullable: column.nullable,
            default: column.default_expression.clone().filter(|default| !default.is_empty()),
            primary_key: column.primary_key,
            comment: column.comment.clone().filter(|comment| !comment.trim().is_empty()),
        })
        .collect();
    if table {
        object.keys = properties
            .keys
            .iter()
            .flatten()
            .filter_map(|key| {
                let kind = match key.kind {
                    ConstraintKind::PrimaryKey => KeyKind::Primary,
                    ConstraintKind::Unique => KeyKind::Unique,
                    _ => return None,
                };
                Some(DictKey { name: key.name.clone(), kind, columns: key.columns.clone() })
            })
            .collect();
        // A driver that reports no constraints still flags the columns of the primary key.
        if !object.keys.iter().any(|key| key.kind == KeyKind::Primary) {
            let columns: Vec<String> = properties.columns.iter().filter(|column| column.primary_key).map(|column| column.name.clone()).collect();
            if !columns.is_empty() {
                object.keys.insert(0, DictKey { name: String::new(), kind: KeyKind::Primary, columns });
            }
        }
    }
    if include.foreign_keys && table {
        object.foreign_keys = properties
            .foreign_keys
            .iter()
            .flatten()
            .map(|key| DictForeignKey {
                name: key.name.clone(),
                columns: key.columns.clone(),
                parent: crate::sql_table::shown_reference(&key.referenced_table).into_owned(),
                parent_columns: key.referenced_columns.clone(),
                on_delete: key.on_delete.clone().filter(|action| !action.is_empty()),
                on_update: key.on_update.clone().filter(|action| !action.is_empty()),
            })
            .collect();
    }
    if include.indexes {
        // The primary key is listed with the keys.
        object.indexes = properties
            .indexes
            .iter()
            .flatten()
            .filter(|index| !index.primary)
            .map(|index| DictIndex { name: index.name.clone(), columns: index.columns.clone(), unique: index.unique, method: index.method.clone().filter(|method| !method.is_empty()) })
            .collect();
    }
    if include.definitions && !table {
        object.definition = properties.ddl.clone().filter(|ddl| !ddl.trim().is_empty());
    }
    object
}

/// The entry of a MongoDB collection from a sample of its documents: a column per field path (`_id` is the key; a field some of the
/// documents lack is nullable), the indexes the server lists, and a note that says it is a sample. `present` words "80% of the
/// documents"; `note` is "Sampled, 100 documents".
pub fn collection_from(name: &str, sample: &crate::mongo_sample::Sample, indexes: Vec<DictIndex>, validator: Option<String>, present: &dyn Fn(u8) -> String, note: String) -> DictObject {
    let mut object = DictObject::new(name, ObjectKind::Collection);
    object.columns = sample
        .fields
        .iter()
        .map(|field| DictColumn {
            name: field.path.clone(),
            data_type: field.types.join(", "),
            nullable: field.percent < 100 || field.types.contains(&"null"),
            default: None,
            primary_key: field.path == "_id",
            comment: Some(present(field.percent)),
        })
        .collect();
    if sample.fields.iter().any(|field| field.path == "_id") {
        object.keys = vec![DictKey { name: "_id".into(), kind: KeyKind::Primary, columns: vec!["_id".into()] }];
    }
    object.indexes = indexes;
    object.definition = validator;
    object.note = Some(note);
    object
}
