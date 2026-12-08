//! Oracle `EXPLAIN PLAN`: the rows of `PLAN_TABLE` (`id`, `parent_id`, `operation`, `options`,
//! `object_owner`, `object_name`, `cost`, `cardinality`, `bytes`, `access_predicates`,
//! `filter_predicates`), read as the table has them, not as `DBMS_XPLAN` prints them.
//! A node's cost includes its children's; `parent_id` is empty for the root (`id` 0).
//! Db2's rows (the `SELECT` of `explain_sql`, over its `EXPLAIN_*` tables) have the same shape, without the optional `options` and
//! `bytes`, and are read here too.

use std::collections::HashMap;

use crate::plan::{Parsed, PlanNode, PlanRows, Tree};
use crate::ExplainError;

pub(crate) fn parse(rows: &PlanRows) -> Result<(String, Parsed), ExplainError> {
    if rows.rows.is_empty() {
        return Err(ExplainError::EmptyOutput);
    }
    if rows.rows.len() > crate::MAX_NODES {
        return Err(ExplainError::TooManyNodes { limit: crate::MAX_NODES });
    }
    let col = |name: &'static str| rows.columns.iter().position(|c| c.eq_ignore_ascii_case(name)).ok_or(ExplainError::MissingColumn(name));
    let (id_col, parent_col, operation_col) = (col("id")?, col("parent_id")?, col("operation")?);
    let optional = |name: &str| rows.columns.iter().position(|c| c.eq_ignore_ascii_case(name));
    let (options_col, owner_col, name_col) = (optional("options"), optional("object_owner"), optional("object_name"));
    let (cost_col, cardinality_col, bytes_col) = (optional("cost"), optional("cardinality"), optional("bytes"));
    let (access_col, filter_col) = (optional("access_predicates"), optional("filter_predicates"));

    fn cell(row: &[Option<String>], c: usize) -> Option<&str> {
        row.get(c).and_then(|v| v.as_deref()).map(str::trim).filter(|v| !v.is_empty())
    }
    fn text(row: &[Option<String>], c: Option<usize>) -> Option<&str> {
        c.and_then(|c| cell(row, c))
    }
    fn number(row: &[Option<String>], c: Option<usize>) -> Option<f64> {
        text(row, c).and_then(|v| v.parse::<f64>().ok())
    }

    let mut ids = Vec::with_capacity(rows.rows.len());
    let mut by_id: HashMap<i64, usize> = HashMap::with_capacity(rows.rows.len());
    for (n, row) in rows.rows.iter().enumerate() {
        let id = cell(row, id_col).and_then(|v| v.parse::<f64>().ok()).filter(|v| v.fract() == 0.0).map(|v| v as i64);
        let id = id.ok_or(ExplainError::InvalidRow { row: n, reason: "`id` is not an integer" })?;
        if by_id.insert(id, n).is_some() {
            return Err(ExplainError::InvalidRow { row: n, reason: "duplicate `id`" });
        }
        ids.push(id);
    }
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); rows.rows.len()];
    let mut roots = Vec::new();
    for (n, row) in rows.rows.iter().enumerate() {
        match cell(row, parent_col) {
            None => roots.push(n),
            Some(parent) => {
                let parent = parent
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.fract() == 0.0)
                    .ok_or(ExplainError::InvalidRow { row: n, reason: "`parent_id` is not an integer" })?;
                let &p = by_id.get(&(parent as i64)).ok_or(ExplainError::InvalidRow { row: n, reason: "`parent_id` refers to no row" })?;
                children[p].push(n);
            }
        }
    }
    // Children in the order of their ids: the order the plan prints them in.
    for list in &mut children {
        list.sort_by_key(|&child| ids[child]);
    }

    // Pre-order walk; rows never reached sit on a parent cycle.
    let mut tree = Tree::default();
    let mut stack: Vec<(usize, Option<usize>)> = roots.iter().rev().map(|&r| (r, None)).collect();
    while let Some((n, parent)) = stack.pop() {
        let row = &rows.rows[n];
        let mut operation = text(row, Some(operation_col)).unwrap_or_default().to_owned();
        if let Some(options) = text(row, options_col) {
            operation.push(' ');
            operation.push_str(options);
        }
        let object = text(row, name_col).map(|name| match text(row, owner_col) {
            Some(owner) => format!("{owner}.{name}"),
            None => name.to_owned(),
        });
        let (access, filter) = (text(row, access_col), text(row, filter_col));
        let detail = match (access, filter) {
            (None, None) => None,
            (Some(access), None) => Some(format!("access: {access}")),
            (None, Some(filter)) => Some(format!("filter: {filter}")),
            (Some(access), Some(filter)) => Some(format!("access: {access}; filter: {filter}")),
        };
        let mut props = Vec::new();
        if let Some(bytes) = text(row, bytes_col) {
            props.push(("Bytes".to_owned(), bytes.to_owned()));
        }
        if let Some(access) = access {
            props.push(("Access predicates".to_owned(), access.to_owned()));
        }
        if let Some(filter) = filter {
            props.push(("Filter predicates".to_owned(), filter.to_owned()));
        }
        let cost = number(row, cost_col);
        let idx = tree.push(
            parent,
            PlanNode {
                operation,
                object,
                detail,
                total_cost: cost,
                est_rows: number(row, cardinality_col),
                props,
                ..PlanNode::default()
            },
        )?;
        stack.extend(children[n].iter().rev().map(|&c| (c, Some(idx))));
    }
    if tree.nodes.len() != rows.rows.len() {
        return Err(ExplainError::CyclicPlan);
    }

    let raw = rows
        .rows
        .iter()
        .map(|r| r.iter().map(|c| c.as_deref().unwrap_or("")).collect::<Vec<_>>().join("\t"))
        .collect::<Vec<_>>()
        .join("\n");
    Ok((raw, Parsed { nodes: tree.nodes, cumulative_cost: true, ..Parsed::default() }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ExplainDialect, ExplainMode, Plan};

    const COLUMNS: [&str; 11] =
        ["ID", "PARENT_ID", "OPERATION", "OPTIONS", "OBJECT_OWNER", "OBJECT_NAME", "COST", "CARDINALITY", "BYTES", "ACCESS_PREDICATES", "FILTER_PREDICATES"];

    fn rows(lines: &[[&str; 11]]) -> PlanRows {
        PlanRows {
            columns: COLUMNS.map(String::from).to_vec(),
            rows: lines.iter().map(|line| line.iter().map(|cell| (!cell.is_empty()).then(|| cell.to_string())).collect()).collect(),
        }
    }

    fn join() -> PlanRows {
        rows(&[
            ["0", "", "SELECT STATEMENT", "", "", "", "9", "5", "400", "", ""],
            ["1", "0", "HASH JOIN", "", "", "", "9", "5", "400", "\"O\".\"CUSTOMER_ID\"=\"C\".\"ID\"", ""],
            ["2", "1", "TABLE ACCESS", "FULL", "SHOP", "CUSTOMERS", "3", "10", "200", "", "\"C\".\"REGION\"='EU'"],
            ["3", "1", "INDEX", "RANGE SCAN", "SHOP", "IX_ORDERS", "2", "50", "100", "\"O\".\"CUSTOMER_ID\">5", ""],
        ])
    }

    #[test]
    fn plan_table_rows_become_a_tree_with_costs_objects_and_predicates() {
        let plan = Plan::parse(ExplainDialect::Oracle, ExplainMode::Estimate, &join()).expect("plan");
        let ops: Vec<(&str, u16)> = plan.nodes.iter().map(|n| (n.operation.as_str(), n.depth)).collect();
        assert_eq!(ops, [("SELECT STATEMENT", 0), ("HASH JOIN", 1), ("TABLE ACCESS FULL", 2), ("INDEX RANGE SCAN", 2)]);
        assert_eq!(plan.total_cost, Some(9.0));
        let scan = &plan.nodes[2];
        assert_eq!(scan.object.as_deref(), Some("SHOP.CUSTOMERS"));
        assert_eq!(scan.est_rows, Some(10.0));
        assert_eq!(scan.total_cost, Some(3.0));
        assert_eq!(scan.detail.as_deref(), Some("filter: \"C\".\"REGION\"='EU'"));
        assert_eq!(plan.nodes[1].detail.as_deref(), Some("access: \"O\".\"CUSTOMER_ID\"=\"C\".\"ID\""));
        assert!(scan.props.contains(&("Bytes".to_owned(), "200".to_owned())));
        // Costs are cumulative: the join's own share is what its inputs do not account for.
        assert_eq!(plan.nodes[1].self_cost, Some(4.0));
        assert!(plan.raw.starts_with("0\t\tSELECT STATEMENT"));
    }

    #[test]
    fn a_missing_column_a_bad_id_and_a_cycle_are_errors() {
        let mut no_parent = join();
        no_parent.columns[1] = "OTHER".into();
        assert_eq!(parse(&no_parent).unwrap_err(), ExplainError::MissingColumn("parent_id"));
        let mut bad_id = join();
        bad_id.rows[2][0] = Some("x".into());
        assert!(matches!(parse(&bad_id).unwrap_err(), ExplainError::InvalidRow { row: 2, .. }));
        let cyclic = rows(&[["0", "", "SELECT STATEMENT", "", "", "", "", "", "", "", ""], ["1", "2", "A", "", "", "", "", "", "", "", ""], ["2", "1", "B", "", "", "", "", "", "", "", ""]]);
        assert_eq!(parse(&cyclic).unwrap_err(), ExplainError::CyclicPlan);
        assert_eq!(parse(&PlanRows { columns: COLUMNS.map(String::from).to_vec(), rows: vec![] }).unwrap_err(), ExplainError::EmptyOutput);
    }

    #[test]
    fn the_statement_writes_the_plan_then_reads_its_newest_rows() {
        let lex = ExplainDialect::Oracle.default_lex_options();
        let statement = crate::explain_sql(ExplainDialect::Oracle, ExplainMode::Estimate, "select * from t where a = ';';", true, &lex).unwrap();
        assert!(statement.sql.starts_with("EXPLAIN PLAN SET STATEMENT_ID = 'tablex_plan' FOR select * from t where a = ';';\nSELECT id, parent_id"), "{}", statement.sql);
        assert!(statement.sql.contains("MAX(plan_id)"));
        assert_eq!(statement.format, crate::PlanFormat::Rows);
        assert_eq!(crate::explain_sql(ExplainDialect::Oracle, ExplainMode::Analyze, "select 1 from dual", true, &lex), Err(ExplainError::AnalyzeUnsupported(ExplainDialect::Oracle)));
        assert_eq!(
            crate::explain_sql(ExplainDialect::Oracle, ExplainMode::Estimate, "select 1 from dual; select 2 from dual", true, &lex),
            Err(ExplainError::MultipleStatements)
        );
    }
}
