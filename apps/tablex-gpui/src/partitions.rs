//! The partitions of a table as the server's catalog says them (no GPUI): the statements that read them, one per question, and
//! the parsers of the answers. The app runs them on a session of its own, off the UI thread (`app::partitions`).
//!
//! * PostgreSQL (declarative partitioning, 10+): `pg_class.relispartition` and `pg_inherits`; a partition is a table of its own,
//!   and one with `relkind = 'p'` is partitioned again (sub-partitions).
//! * MySQL and MariaDB: `information_schema.PARTITIONS`; a partition is a name inside its table, and sub-partitions are rows of
//!   the same view.
//!
//! The statements carry the names as string literals of the dialect, so a hostile name is data.

use crate::connections::ConnectionKind;
use crate::sql_account::catalog::TextRows;
use crate::sql_ddl::{dialect_for, literal};

/// Whether the kind has partitions this module reads.
pub fn supported(kind: ConnectionKind) -> bool {
    matches!(kind, ConnectionKind::Postgres | ConnectionKind::Mysql | ConnectionKind::Mariadb)
}

/// The namespace the statements ask about: the schema of PostgreSQL, the database of MySQL and MariaDB.
fn place<'a>(database: &'a str, schema: &'a str) -> &'a str {
    Some(schema).filter(|schema| !schema.is_empty()).unwrap_or(database)
}

/// A PostgreSQL name for `to_regclass`: the quoted, qualified name as a string literal of the dialect.
fn regclass_literal(dialect: &dyn crate::sql_ddl::DdlDialect, schema: &str, table: &str) -> String {
    let qualified = if schema.is_empty() { dialect.quote(table) } else { format!("{}.{}", dialect.quote(schema), dialect.quote(table)) };
    literal(dialect, &qualified)
}

/// The partitioned tables of a namespace (one statement per namespace, read when a table of it is first opened).
pub fn partitioned_tables_sql(kind: ConnectionKind, database: &str, schema: &str) -> Option<String> {
    let dialect = dialect_for(kind).filter(|_| supported(kind))?;
    let place = literal(dialect, place(database, schema));
    Some(match kind {
        ConnectionKind::Postgres => format!(
            "SELECT c.relname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = {place} AND c.relkind = 'p'"
        ),
        _ => format!("SELECT DISTINCT TABLE_NAME FROM information_schema.PARTITIONS WHERE TABLE_SCHEMA = {place} AND PARTITION_NAME IS NOT NULL"),
    })
}

/// The partitions of one table, ordered as the catalog numbers them. The first column(s) are named in [`parse_postgres`] and
/// [`parse_mysql`]. `inhdetachpending` (14+) is read through `to_jsonb`, so older servers answer NULL and need no other statement.
pub fn partitions_sql(kind: ConnectionKind, database: &str, schema: &str, table: &str) -> Option<String> {
    let dialect = dialect_for(kind).filter(|_| supported(kind))?;
    Some(match kind {
        ConnectionKind::Postgres => format!(
            "SELECT n.nspname, c.relname, c.relkind::text, COALESCE(pg_get_expr(c.relpartbound, c.oid), ''), c.reltuples::bigint::text, \
             pg_total_relation_size(c.oid)::text, COALESCE(to_jsonb(i)->>'inhdetachpending', 'false') \
             FROM pg_inherits i JOIN pg_class c ON c.oid = i.inhrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE i.inhparent = to_regclass({}) ORDER BY c.relname",
            regclass_literal(dialect, schema, table)
        ),
        _ => format!(
            "SELECT PARTITION_NAME, COALESCE(SUBPARTITION_NAME, ''), COALESCE(PARTITION_METHOD, ''), COALESCE(PARTITION_EXPRESSION, ''), \
             COALESCE(PARTITION_DESCRIPTION, ''), CAST(TABLE_ROWS AS CHAR), CAST(DATA_LENGTH AS CHAR), CAST(INDEX_LENGTH AS CHAR), \
             COALESCE(CAST(CREATE_TIME AS CHAR), ''), COALESCE(SUBPARTITION_METHOD, '') \
             FROM information_schema.PARTITIONS WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {} AND PARTITION_NAME IS NOT NULL \
             ORDER BY PARTITION_ORDINAL_POSITION, SUBPARTITION_ORDINAL_POSITION",
            literal(dialect, place(database, schema)),
            literal(dialect, table)
        ),
    })
}

/// PostgreSQL's partition key of a table (`RANGE (created_at)`): the folder's tooltip. MySQL has it in the rows of
/// [`partitions_sql`].
pub fn partition_key_sql(kind: ConnectionKind, schema: &str, table: &str) -> Option<String> {
    let dialect = dialect_for(kind).filter(|_| kind == ConnectionKind::Postgres)?;
    Some(format!("SELECT pg_get_partkeydef(to_regclass({}))", regclass_literal(dialect, schema, table)))
}

/// One partition (or, for MySQL and MariaDB, one sub-partition of one) with what the catalog knows of it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PartitionRow {
    /// PostgreSQL: the schema the partition's own table is in. Empty for MySQL and MariaDB.
    pub schema: String,
    pub name: String,
    /// MySQL and MariaDB: the sub-partition, when the row is one.
    pub subpartition: String,
    /// `RANGE`, `LIST`, `HASH`, `KEY` (and `RANGE COLUMNS`, `LIST COLUMNS`) of the partitions of the table.
    pub method: String,
    /// MySQL and MariaDB: how the partition is divided into sub-partitions (`HASH`, `KEY`); empty without any.
    pub sub_method: String,
    /// The expression the table is partitioned by (MySQL, MariaDB).
    pub expression: String,
    /// The bound as the server says it (PostgreSQL: `FOR VALUES FROM (1) TO (10)` or `DEFAULT`; MySQL: `LESS THAN (2024)`, `IN (1,2)`;
    /// empty for HASH and KEY).
    pub bound: String,
    /// PostgreSQL: the partition is partitioned again.
    pub partitioned: bool,
    /// PostgreSQL 14+: a `DETACH ... CONCURRENTLY` has not finished.
    pub detaching: bool,
    pub rows: Option<u64>,
    /// PostgreSQL: the total size of the partition's table and its indexes. MySQL: the data.
    pub data: Option<u64>,
    pub index: Option<u64>,
    pub created: String,
}

impl PartitionRow {
    /// PostgreSQL: the default partition (`DEFAULT`).
    pub fn is_default(&self) -> bool {
        self.bound.eq_ignore_ascii_case("default")
    }

    /// The method a row of a list shows: a sub-partition's own.
    pub fn shown_method(&self) -> &str {
        if self.subpartition.is_empty() || self.sub_method.is_empty() {
            &self.method
        } else {
            &self.sub_method
        }
    }

    /// The text a row of a list shows for the bound: the bound, else what the table is partitioned by.
    pub fn bound_or_expression(&self) -> &str {
        if self.bound.is_empty() {
            &self.expression
        } else {
            &self.bound
        }
    }

    /// The bound without the `FOR VALUES` PostgreSQL prints before it.
    pub fn short_bound(&self) -> &str {
        self.bound.strip_prefix("FOR VALUES ").unwrap_or(&self.bound)
    }
}

/// A count as the catalog prints it (`12`, `12.0`); a negative one (PostgreSQL's `reltuples = -1` before the first analyze), an empty
/// one and an unreadable one are unknown.
fn count(text: Option<&Option<String>>) -> Option<u64> {
    let value: f64 = text?.as_deref()?.trim().parse().ok()?;
    (value.is_finite() && value >= 0.0).then_some(value as u64)
}

fn text(row: &[Option<String>], index: usize) -> String {
    row.get(index).and_then(|cell| cell.as_deref()).unwrap_or_default().to_owned()
}

/// The names of the first column of `rows`: the partitioned tables of a namespace.
pub fn parse_names(rows: &TextRows) -> Vec<String> {
    rows.iter().filter_map(|row| row.first().cloned().flatten()).collect()
}

/// The method of a PostgreSQL key (`RANGE (created_at)` -> `RANGE`).
pub fn key_method(key: &str) -> &str {
    key.split_once(' ').map_or(key, |(method, _)| method)
}

/// The partitions of an answer of [`partitions_sql`] for PostgreSQL; `method` is the table's (see [`key_method`]).
pub fn parse_postgres(rows: &TextRows, method: &str) -> Vec<PartitionRow> {
    rows.iter()
        .filter_map(|row| {
            let name = text(row, 1);
            (!name.is_empty()).then(|| PartitionRow {
                schema: text(row, 0),
                name,
                method: method.to_owned(),
                bound: text(row, 3),
                partitioned: text(row, 2) == "p",
                detaching: text(row, 6) == "true",
                rows: count(row.get(4)),
                data: count(row.get(5)),
                ..Default::default()
            })
        })
        .collect()
}

/// The partitions and sub-partitions of an answer of [`partitions_sql`] for MySQL and MariaDB, in the catalog's order.
pub fn parse_mysql(rows: &TextRows) -> Vec<PartitionRow> {
    rows.iter()
        .filter_map(|row| {
            let name = text(row, 0);
            if name.is_empty() {
                return None;
            }
            let subpartition = text(row, 1);
            let partition_method = text(row, 2);
            let description = text(row, 4);
            let bound = match partition_method.as_str() {
                "RANGE" | "RANGE COLUMNS" if !description.is_empty() => format!("LESS THAN ({description})"),
                "LIST" | "LIST COLUMNS" if !description.is_empty() => format!("IN ({description})"),
                _ => String::new(),
            };
            Some(PartitionRow {
                method: partition_method,
                sub_method: text(row, 9),
                expression: text(row, 3),
                bound,
                name,
                subpartition,
                rows: count(row.get(5)),
                data: count(row.get(6)),
                index: count(row.get(7)),
                created: text(row, 8),
                ..Default::default()
            })
        })
        .collect()
}

/// `RANGE (YEAR(d))`: how a MySQL or MariaDB table is partitioned, from the first row of [`parse_mysql`] (`None` when the rows
/// are empty).
pub fn mysql_key(rows: &TextRows) -> Option<String> {
    let first = rows.first()?;
    let (method, expression) = (text(first, 2), text(first, 3));
    Some(if expression.is_empty() { method } else { format!("{method} ({expression})") })
}

/// The partitions one level of the tree lists: PostgreSQL's as they are, MySQL's and MariaDB's one per partition, the rows,
/// sizes of its sub-partitions added up.
pub fn folder_rows(rows: &[PartitionRow]) -> Vec<PartitionRow> {
    let mut folder: Vec<PartitionRow> = Vec::with_capacity(rows.len());
    for row in rows {
        match folder.last_mut().filter(|last| !row.subpartition.is_empty() && last.name == row.name) {
            Some(last) => {
                let add = |total: &mut Option<u64>, part: Option<u64>| *total = total.zip(part).map(|(a, b)| a + b).or(*total).or(part);
                add(&mut last.rows, row.rows);
                add(&mut last.data, row.data);
                add(&mut last.index, row.index);
            }
            None => {
                folder.push(PartitionRow { subpartition: String::new(), sub_method: String::new(), ..row.clone() });
            }
        }
    }
    folder
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(lines: &[&[Option<&str>]]) -> TextRows {
        lines.iter().map(|line| line.iter().map(|cell| cell.map(str::to_owned)).collect()).collect()
    }

    #[test]
    fn the_statements_carry_hostile_names_as_literals() {
        let sql = partitioned_tables_sql(ConnectionKind::Postgres, "db", "we'ird").unwrap();
        assert!(sql.contains("n.nspname = 'we''ird'") && sql.contains("c.relkind = 'p'"), "{sql}");
        let sql = partitioned_tables_sql(ConnectionKind::Mysql, "sh'op", "").unwrap();
        assert!(sql.contains("TABLE_SCHEMA = 'sh''op'") && sql.contains("PARTITION_NAME IS NOT NULL"), "{sql}");
        // A MySQL schema is the database; a PostgreSQL table is a quoted name inside a literal.
        let sql = partitions_sql(ConnectionKind::Postgres, "db", "pub'lic", "ev\"ents").unwrap();
        assert!(sql.contains(r#"to_regclass('"pub''lic"."ev""ents"')"#) && sql.contains("inhdetachpending"), "{sql}");
        let sql = partitions_sql(ConnectionKind::Mariadb, "shop", "shop", "or'ders").unwrap();
        assert!(sql.contains("TABLE_NAME = 'or''ders'") && sql.contains("TABLE_SCHEMA = 'shop'") && sql.contains("SUBPARTITION_ORDINAL_POSITION"), "{sql}");
        let sql = partition_key_sql(ConnectionKind::Postgres, "public", "t").unwrap();
        assert_eq!(sql, r#"SELECT pg_get_partkeydef(to_regclass('"public"."t"'))"#);
        for kind in [ConnectionKind::Sqlite, ConnectionKind::Duckdb, ConnectionKind::Clickhouse, ConnectionKind::Mssql, ConnectionKind::Mongodb, ConnectionKind::Redis] {
            assert!(partitioned_tables_sql(kind, "d", "s").is_none() && partitions_sql(kind, "d", "s", "t").is_none(), "{kind:?}");
        }
        assert!(partition_key_sql(ConnectionKind::Mysql, "s", "t").is_none());
    }

    #[test]
    fn postgres_rows_know_their_bound_size_unknown_rows_sub_partitions_and_a_pending_detach() {
        let answer = rows(&[
            &[Some("public"), Some("events_2024"), Some("r"), Some("FOR VALUES FROM ('2024-01-01') TO ('2025-01-01')"), Some("1200000"), Some("47185920"), Some("false")],
            &[Some("public"), Some("events_old"), Some("p"), Some("FOR VALUES FROM (MINVALUE) TO ('2024-01-01')"), Some("-1"), Some("8192"), Some("true")],
            &[Some("archive"), Some("events_default"), Some("r"), Some("DEFAULT"), None, None, None],
            &[None, None, None, None, None, None, None],
        ]);
        let parsed = parse_postgres(&answer, "RANGE");
        assert_eq!(parsed.len(), 3, "a row without a name is no partition");
        assert_eq!((parsed[0].schema.as_str(), parsed[0].name.as_str(), parsed[0].method.as_str()), ("public", "events_2024", "RANGE"));
        assert_eq!((parsed[0].rows, parsed[0].data, parsed[0].partitioned, parsed[0].detaching), (Some(1_200_000), Some(47_185_920), false, false));
        assert_eq!(parsed[0].short_bound(), "FROM ('2024-01-01') TO ('2025-01-01')");
        // reltuples = -1 is unknown, the size is still known; relkind p is partitioned again; a pending detach is flagged.
        assert_eq!((parsed[1].rows, parsed[1].data, parsed[1].partitioned, parsed[1].detaching), (None, Some(8192), true, true));
        // A schema other than the parent's, the default partition and cells that are NULL.
        assert_eq!((parsed[2].schema.as_str(), parsed[2].is_default(), parsed[2].rows, parsed[2].data), ("archive", true, None, None));
        assert_eq!(key_method("RANGE (created_at)"), "RANGE");
        assert_eq!(key_method("HASH"), "HASH");
        assert_eq!(parse_names(&rows(&[&[Some("events")], &[None], &[Some("logs")]])), ["events", "logs"]);
    }

    #[test]
    fn mysql_rows_build_the_bound_from_the_method_and_group_sub_partitions_into_their_partition() {
        let row = |name: &str, sub: &str, method: &str, expression: &str, description: &str, rows: &str, data: &str| {
            let cell = |text: &str| Some(text.to_owned());
            vec![cell(name), cell(sub), cell(method), cell(expression), cell(description), cell(rows), cell(data), cell("16384"), None, cell(if sub.is_empty() { "" } else { "HASH" })]
        };
        let answer: TextRows = vec![
            row("p2023", "p2023sp0", "RANGE", "YEAR(d)", "2024", "10", "100"),
            row("p2023", "p2023sp1", "RANGE", "YEAR(d)", "2024", "5", "50"),
            row("pmax", "pmaxsp0", "RANGE", "YEAR(d)", "MAXVALUE", "1", "10"),
        ];
        let all = parse_mysql(&answer);
        assert_eq!(all.len(), 3);
        assert_eq!((all[0].name.as_str(), all[0].subpartition.as_str(), all[0].method.as_str(), all[0].shown_method()), ("p2023", "p2023sp0", "RANGE", "HASH"), "a sub-partition shows its own method");
        assert_eq!(all[0].bound, "LESS THAN (2024)");
        assert_eq!(all[2].bound, "LESS THAN (MAXVALUE)");
        assert_eq!(all[0].bound_or_expression(), "LESS THAN (2024)");
        let folder = folder_rows(&all);
        assert_eq!(folder.iter().map(|row| row.name.as_str()).collect::<Vec<_>>(), ["p2023", "pmax"]);
        assert_eq!((folder[0].rows, folder[0].data, folder[0].index, folder[0].subpartition.as_str()), (Some(15), Some(150), Some(32768), ""));
        assert_eq!(folder[0].shown_method(), "RANGE", "the partition's own method, not its sub-partitions'");
        assert_eq!(mysql_key(&answer).as_deref(), Some("RANGE (YEAR(d))"));
        assert_eq!(mysql_key(&Vec::new()), None);
        // LIST has its values, HASH and KEY only the expression; TABLE_ROWS may be NULL.
        let list = parse_mysql(&vec![vec![Some("pa".into()), Some(String::new()), Some("LIST".into()), Some("region".into()), Some("1,2".into()), None, None, None, None, Some(String::new())]]);
        assert_eq!((list[0].bound.as_str(), list[0].rows, list[0].method.as_str()), ("IN (1,2)", None, "LIST"));
        let hash = parse_mysql(&vec![vec![Some("p0".into()), Some(String::new()), Some("HASH".into()), Some("id".into()), Some(String::new()), Some("3".into()), None, None, None, Some(String::new())]]);
        assert_eq!((hash[0].bound.as_str(), hash[0].bound_or_expression(), hash[0].rows), ("", "id", Some(3)));
    }
}
