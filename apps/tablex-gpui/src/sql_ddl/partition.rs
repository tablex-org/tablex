//! The DDL of partitions, as one [`PartitionChange`] each: what the navigator's Partitions folder offers on a partition
//! and on a partitioned table (PostgreSQL's declarative partitioning, MySQL's and MariaDB's `ALTER TABLE ... PARTITION`).
//!
//! The statements are plain `ALTER TABLE` / `CREATE TABLE` ones, one per change. A bound or a partition's value list is free
//! text the user typed (`FROM ('2024-01-01') TO ('2025-01-01')`, `LESS THAN (2025)`): it is spliced as typed after the same
//! lexing the column fields get (one expression, no `;`, no comments).
//!
//! `DETACH PARTITION ... CONCURRENTLY` (PostgreSQL 14+) cannot run inside a transaction block, so a change-set that has one
//! runs statement by statement ([`PartitionChange::needs_autocommit`]).

use serde::{Deserialize, Serialize};

use super::{ident, table_sql, text, Change, DdlDialect, DdlError, TableId};

/// One edit of a table's partitions. A PostgreSQL partition is a table of its own (`child`), a MySQL / MariaDB one a name
/// inside its table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum PartitionChange {
    /// PostgreSQL: `ALTER TABLE parent DETACH PARTITION child [CONCURRENTLY]`; the child stays, as a table of its own.
    Detach { parent: TableId, child: TableId, concurrently: bool },
    /// PostgreSQL: `ALTER TABLE parent ATTACH PARTITION child FOR VALUES bound` (`bound` empty or `DEFAULT`: the default partition).
    Attach { parent: TableId, child: TableId, bound: String },
    /// PostgreSQL: `CREATE TABLE child PARTITION OF parent FOR VALUES bound`.
    Create { parent: TableId, child: TableId, bound: String },
    /// MySQL, MariaDB: `ALTER TABLE t TRUNCATE PARTITION p`.
    Truncate { table: TableId, partition: String },
    /// MySQL, MariaDB: `ALTER TABLE t DROP PARTITION p` (RANGE and LIST only; the rows go with it).
    Drop { table: TableId, partition: String },
    /// MySQL, MariaDB: `ALTER TABLE t ADD PARTITION (PARTITION p VALUES LESS THAN (...) | IN (...))`.
    Add { table: TableId, partition: String, values: String },
    /// MariaDB 10.7+: `ALTER TABLE t CONVERT PARTITION p TO TABLE to`.
    Convert { table: TableId, partition: String, to: TableId },
}

impl PartitionChange {
    /// The statement cannot run inside a transaction block.
    pub fn needs_autocommit(&self) -> bool {
        matches!(self, Self::Detach { concurrently: true, .. })
    }

    /// One line for a list of changes.
    pub fn title(&self) -> String {
        match self {
            Self::Detach { parent, child, .. } => t!("ddl.title_detach_partition", child = child, parent = parent).into_owned(),
            Self::Attach { parent, child, .. } => t!("ddl.title_attach_partition", child = child, parent = parent).into_owned(),
            Self::Create { parent, child, .. } => t!("ddl.title_create_partition", child = child, parent = parent).into_owned(),
            Self::Truncate { table, partition } => t!("ddl.title_truncate_partition", partition = partition, table = table).into_owned(),
            Self::Drop { table, partition } => t!("ddl.title_drop_partition", partition = partition, table = table).into_owned(),
            Self::Add { table, partition, .. } => t!("ddl.title_add_partition", partition = partition, table = table).into_owned(),
            Self::Convert { table, partition, to } => t!("ddl.title_convert_partition", partition = partition, table = table, to = to).into_owned(),
        }
    }

    /// What the change does to data, as `(destructive, message)` lines for the review.
    pub fn warnings(&self) -> Vec<(super::Severity, String)> {
        use super::Severity::{Caution, Destructive};
        match self {
            Self::Detach { child, parent, .. } => vec![(Caution, t!("ddl.warn_detach_partition", child = child, parent = parent).into_owned())],
            Self::Attach { child, .. } => vec![(Caution, t!("ddl.warn_attach_partition", child = child).into_owned())],
            Self::Truncate { table, partition } => vec![(Destructive, t!("ddl.warn_truncate_partition", partition = partition, table = table).into_owned())],
            Self::Drop { table, partition } => vec![(Destructive, t!("ddl.warn_drop_partition", partition = partition, table = table).into_owned())],
            Self::Convert { table, partition, .. } => vec![(Caution, t!("ddl.warn_convert_partition", partition = partition, table = table).into_owned())],
            Self::Create { .. } | Self::Add { .. } => Vec::new(),
        }
    }
}

/// `FOR VALUES <bound>` as the user's text says it; `DEFAULT` (or nothing) is the default partition.
fn postgres_bound(d: &dyn DdlDialect, text: &str) -> Result<String, DdlError> {
    let text = text.trim();
    let body = match text.get(..10) {
        Some(head) if head.eq_ignore_ascii_case("for values") => text[10..].trim(),
        _ => text,
    };
    if body.is_empty() || body.eq_ignore_ascii_case("default") {
        return Ok("DEFAULT".to_owned());
    }
    text::check_bound(d.quoting(), body).map_err(DdlError::Invalid)?;
    Ok(format!("FOR VALUES {body}"))
}

/// `VALUES LESS THAN (...)` / `VALUES IN (...)` from what the user typed with or without `VALUES`.
fn mysql_values(d: &dyn DdlDialect, text: &str) -> Result<String, DdlError> {
    let body = text.trim();
    let body = match body.get(..6) {
        Some(head) if head.eq_ignore_ascii_case("values") => body[6..].trim(),
        _ => body,
    };
    if body.is_empty() {
        return Err(DdlError::Invalid("A partition needs its values: LESS THAN (...) or IN (...).".into()));
    }
    text::check_bound(d.quoting(), body).map_err(DdlError::Invalid)?;
    Ok(format!("VALUES {body}"))
}

/// The statements of `change` for PostgreSQL.
pub(super) fn postgres_statements(d: &dyn DdlDialect, change: &PartitionChange) -> Result<Vec<String>, DdlError> {
    Ok(match change {
        PartitionChange::Detach { parent, child, concurrently } => vec![format!(
            "ALTER TABLE {} DETACH PARTITION {}{}",
            table_sql(d, parent)?,
            table_sql(d, child)?,
            if *concurrently { " CONCURRENTLY" } else { "" }
        )],
        PartitionChange::Attach { parent, child, bound } => {
            vec![format!("ALTER TABLE {} ATTACH PARTITION {} {}", table_sql(d, parent)?, table_sql(d, child)?, postgres_bound(d, bound)?)]
        }
        PartitionChange::Create { parent, child, bound } => {
            vec![format!("CREATE TABLE {} PARTITION OF {} {}", table_sql(d, child)?, table_sql(d, parent)?, postgres_bound(d, bound)?)]
        }
        _ => return Err(DdlError::Unsupported(format!("{} partitions are tables: use Detach, Attach, Create or Drop.", d.label()))),
    })
}

/// The statements of `change` for MySQL (`mariadb` false) or MariaDB.
pub(super) fn mysql_statements(d: &dyn DdlDialect, change: &PartitionChange, mariadb: bool) -> Result<Vec<String>, DdlError> {
    Ok(match change {
        PartitionChange::Truncate { table, partition } => {
            vec![format!("ALTER TABLE {} TRUNCATE PARTITION {}", table_sql(d, table)?, ident(d, "partition", partition)?)]
        }
        PartitionChange::Drop { table, partition } => {
            vec![format!("ALTER TABLE {} DROP PARTITION {}", table_sql(d, table)?, ident(d, "partition", partition)?)]
        }
        PartitionChange::Add { table, partition, values } => vec![format!(
            "ALTER TABLE {} ADD PARTITION (PARTITION {} {})",
            table_sql(d, table)?,
            ident(d, "partition", partition)?,
            mysql_values(d, values)?
        )],
        PartitionChange::Convert { table, partition, to } if mariadb => vec![format!(
            "ALTER TABLE {} CONVERT PARTITION {} TO TABLE {}",
            table_sql(d, table)?,
            ident(d, "partition", partition)?,
            table_sql(d, to)?
        )],
        PartitionChange::Convert { .. } => {
            return Err(DdlError::Unsupported("MySQL cannot turn a partition into a table: only MariaDB 10.7 and later can.".into()))
        }
        _ => return Err(DdlError::Unsupported(format!("{} has no such partition change.", d.label()))),
    })
}

impl From<PartitionChange> for Change {
    fn from(change: PartitionChange) -> Self {
        Self::Partition(change)
    }
}

#[cfg(test)]
mod tests {
    use super::super::dialect_for;
    use super::*;
    use crate::connections::ConnectionKind;

    fn id(schema: &str, name: &str) -> TableId {
        TableId::new(Some(schema), name)
    }

    fn sql(kind: ConnectionKind, change: PartitionChange) -> Result<Vec<String>, String> {
        dialect_for(kind).unwrap().statements(&Change::Partition(change), &[]).map_err(|error| error.to_string())
    }

    #[test]
    fn postgres_partitions_detach_attach_and_create_with_the_bound_as_typed() {
        let pg = ConnectionKind::Postgres;
        let (parent, child) = (id("public", "events"), id("public", "events_2024"));
        assert_eq!(
            sql(pg, PartitionChange::Detach { parent: parent.clone(), child: child.clone(), concurrently: false }).unwrap(),
            [r#"ALTER TABLE "public"."events" DETACH PARTITION "public"."events_2024""#]
        );
        assert_eq!(
            sql(pg, PartitionChange::Detach { parent: parent.clone(), child: child.clone(), concurrently: true }).unwrap(),
            [r#"ALTER TABLE "public"."events" DETACH PARTITION "public"."events_2024" CONCURRENTLY"#]
        );
        let attach = |bound: &str| sql(pg, PartitionChange::Attach { parent: parent.clone(), child: child.clone(), bound: bound.into() });
        assert_eq!(
            attach("FROM ('2024-01-01') TO ('2025-01-01')").unwrap(),
            [r#"ALTER TABLE "public"."events" ATTACH PARTITION "public"."events_2024" FOR VALUES FROM ('2024-01-01') TO ('2025-01-01')"#]
        );
        // `FOR VALUES` typed anyway is not said twice; DEFAULT and nothing are the default partition; a hash bound has a comma in parentheses.
        assert!(attach("for values IN ('a', 'b')").unwrap()[0].ends_with(r#"FOR VALUES IN ('a', 'b')"#));
        assert!(attach("  Default ").unwrap()[0].ends_with(r#""events_2024" DEFAULT"#));
        assert!(attach("").unwrap()[0].ends_with(r#""events_2024" DEFAULT"#));
        assert!(attach("WITH (MODULUS 4, REMAINDER 1)").unwrap()[0].ends_with("FOR VALUES WITH (MODULUS 4, REMAINDER 1)"));
        assert_eq!(
            sql(pg, PartitionChange::Create { parent, child, bound: "FROM (1) TO (10)".into() }).unwrap(),
            [r#"CREATE TABLE "public"."events_2024" PARTITION OF "public"."events" FOR VALUES FROM (1) TO (10)"#]
        );
    }

    #[test]
    fn a_bound_is_one_expression_and_names_are_quoted() {
        let pg = ConnectionKind::Postgres;
        let (parent, child) = (id("we\"ird", "ev;ents"), id("public", "c`h"));
        for bound in ["FROM (1) TO (2); DROP TABLE x", "FROM (1) TO (2) -- c", "FROM (1 TO (2)", "FROM ('1) TO (2)", "IN (1), (2)"] {
            let error = sql(pg, PartitionChange::Attach { parent: parent.clone(), child: child.clone(), bound: bound.into() }).unwrap_err();
            assert!(error.starts_with("Bound:"), "{bound}: {error}");
        }
        let statement = &sql(pg, PartitionChange::Detach { parent, child, concurrently: false }).unwrap()[0];
        assert_eq!(statement, r#"ALTER TABLE "we""ird"."ev;ents" DETACH PARTITION "public"."c`h""#);
        assert!(sql(pg, PartitionChange::Truncate { table: id("a", "b"), partition: "p".into() }).is_err(), "PostgreSQL has no named partitions of a table");
    }

    #[test]
    fn mysql_and_mariadb_truncate_drop_and_add_a_partition_and_only_mariadb_converts_one() {
        for kind in [ConnectionKind::Mysql, ConnectionKind::Mariadb] {
            let table = TableId::new(Some("shop"), "orders");
            assert_eq!(
                sql(kind, PartitionChange::Truncate { table: table.clone(), partition: "p2024".into() }).unwrap(),
                ["ALTER TABLE `shop`.`orders` TRUNCATE PARTITION `p2024`"]
            );
            assert_eq!(sql(kind, PartitionChange::Drop { table: table.clone(), partition: "we`ird".into() }).unwrap(), ["ALTER TABLE `shop`.`orders` DROP PARTITION `we``ird`"]);
            let add = |values: &str| sql(kind, PartitionChange::Add { table: table.clone(), partition: "p2026".into(), values: values.into() });
            assert_eq!(add("LESS THAN (2027)").unwrap(), ["ALTER TABLE `shop`.`orders` ADD PARTITION (PARTITION `p2026` VALUES LESS THAN (2027))"]);
            assert_eq!(add("values in (1, 2)").unwrap(), ["ALTER TABLE `shop`.`orders` ADD PARTITION (PARTITION `p2026` VALUES in (1, 2))"]);
            assert!(add("").is_err() && add("LESS THAN (1); DROP TABLE x").is_err());
        }
        let convert = PartitionChange::Convert { table: TableId::new(Some("shop"), "orders"), partition: "p1".into(), to: TableId::new(Some("shop"), "orders_p1") };
        assert_eq!(sql(ConnectionKind::Mariadb, convert.clone()).unwrap(), ["ALTER TABLE `shop`.`orders` CONVERT PARTITION `p1` TO TABLE `shop`.`orders_p1`"]);
        assert!(sql(ConnectionKind::Mysql, convert).unwrap_err().contains("MariaDB"));
    }

    #[test]
    fn the_other_dialects_refuse_partition_changes_and_only_a_concurrent_detach_leaves_the_transaction() {
        let change = PartitionChange::Truncate { table: id("a", "b"), partition: "p".into() };
        for kind in [ConnectionKind::Sqlite, ConnectionKind::Duckdb, ConnectionKind::Clickhouse, ConnectionKind::Mssql] {
            assert!(sql(kind, change.clone()).unwrap_err().contains("partition"), "{kind:?}");
        }
        let detach = |concurrently| PartitionChange::Detach { parent: id("a", "b"), child: id("a", "c"), concurrently };
        assert!(detach(true).needs_autocommit() && !detach(false).needs_autocommit() && !change.needs_autocommit());
        // The plan of a concurrent detach runs statement by statement; any other runs in the dialect's transaction.
        let pg = dialect_for(ConnectionKind::Postgres).unwrap();
        assert!(!super::super::plan(pg, &[Change::Partition(detach(true))]).transactional);
        assert!(super::super::plan(pg, &[Change::Partition(detach(false))]).transactional);
    }

    #[test]
    fn the_review_names_the_change_and_warns_about_data() {
        let table = TableId::new(Some("shop"), "orders");
        let drop = PartitionChange::Drop { table: table.clone(), partition: "p1".into() };
        assert_eq!(drop.title(), "Drop partition p1 of shop.orders");
        assert_eq!(drop.warnings()[0].0, super::super::Severity::Destructive);
        let dialect = dialect_for(ConnectionKind::Mysql).unwrap();
        let warnings = super::super::warnings(dialect, &[Change::Partition(drop)]);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].message.contains("p1"), "{}", warnings[0].message);
        assert!(PartitionChange::Add { table, partition: "p9".into(), values: "LESS THAN (9)".into() }.warnings().is_empty());
    }
}
