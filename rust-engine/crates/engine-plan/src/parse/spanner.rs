//! Cloud Spanner `queryMode: PLAN` / `PROFILE`, as the driver's one cell holds it: the reply's `ResultSetStats`,
//! `{"queryPlan": {"planNodes": [...]}, "queryStats": {...}}` (REST reference, `QueryPlan` and `PlanNode`).
//!
//! `planNodes` is a list whose `childLinks` name children by index; node 0 is the root. REST leaves a zero value out of the
//! JSON, so a missing `index` or `childIndex` is 0 and a missing text is empty. A `SCALAR` node is an expression of
//! the relational node above it: it is not drawn, a link that says what it is for (`Condition`, `Seek Condition`, ...) puts
//! its text in that node's detail, and a subquery under it hangs from that node. A profiled node has `executionStats`
//! (`rows` and `latency` are totals over its executions). Spanner gives no cost and no row estimate.

use std::collections::HashSet;

use serde_json::{Map, Value};

use super::json;
use crate::plan::{Parsed, PlanNode, Tree};
use crate::value::{field_text, join_nonempty, number, prop_string};
use crate::ExplainError;

pub(crate) fn parse(raw: &str) -> Result<Parsed, ExplainError> {
    let doc = json(raw)?;
    let nodes = doc
        .pointer("/queryPlan/planNodes")
        .and_then(Value::as_array)
        .filter(|nodes| !nodes.is_empty())
        .ok_or(ExplainError::UnexpectedShape("no \"queryPlan.planNodes\" in the Spanner output"))?;

    let mut tree = Tree::default();
    // Each node is drawn once: a plan that links back to one is not followed twice.
    let mut seen = HashSet::from([0usize]);
    let mut stack: Vec<(usize, Option<usize>, Option<&str>)> = vec![(0, None, None)];
    while let Some((at, parent, role)) = stack.pop() {
        let Some(object) = nodes.get(at).and_then(Value::as_object) else {
            return Err(ExplainError::UnexpectedShape("a Spanner plan links to a node it does not have"));
        };
        let mut node = node(object, role);
        let mut children = Vec::new();
        let mut predicates = Vec::new();
        // The expressions under this node, walked for the subqueries they hold.
        let mut scalars = vec![object];
        while let Some(of) = scalars.pop() {
            for link in of.get("childLinks").and_then(Value::as_array).into_iter().flatten() {
                let index = link.get("childIndex").and_then(number).map_or(0, |index| index as usize);
                let Some(child) = nodes.get(index).and_then(Value::as_object) else {
                    return Err(ExplainError::UnexpectedShape("a Spanner plan links to a node it does not have"));
                };
                if !seen.insert(index) {
                    continue;
                }
                let kind = link.get("type").and_then(Value::as_str).filter(|kind| !kind.is_empty());
                if field_text(child, "kind") == Some("SCALAR") {
                    if let (Some(kind), Some(text)) = (kind, description(child)) {
                        predicates.push((kind.to_owned(), text.to_owned()));
                    }
                    scalars.push(child);
                } else {
                    children.push((index, kind));
                }
            }
        }
        node.detail = join_nonempty(node.detail.take().into_iter().chain(predicates.iter().map(|(kind, text)| format!("{kind}: {text}"))), "; ");
        node.props.extend(predicates);
        let id = tree.push(parent, node)?;
        // Scalars are walked last in, first out: the server's order of the children is their index.
        children.sort_unstable_by_key(|(index, _)| *index);
        stack.extend(children.into_iter().rev().map(|(index, kind)| (index, Some(id), kind)));
    }

    let execution_ms = doc.pointer("/queryStats/elapsed_time").and_then(Value::as_str).and_then(duration_ms);
    Ok(Parsed { nodes: tree.nodes, execution_ms, ..Parsed::default() })
}

fn description(node: &Map<String, Value>) -> Option<&str> {
    node.get("shortRepresentation").and_then(|short| short.get("description")).and_then(Value::as_str).filter(|text| !text.is_empty())
}

fn node(o: &Map<String, Value>, role: Option<&str>) -> PlanNode {
    let metadata = o.get("metadata").and_then(Value::as_object);
    let meta = |key: &str| metadata.and_then(|metadata| metadata.get(key)).and_then(Value::as_str);
    let name = field_text(o, "displayName").unwrap_or("Unknown");
    // A scan says what it reads and how: `TableScan`, `IndexScan`, `BatchScan`.
    let operation = match meta("scan_type") {
        Some(scan) if name == "Scan" => scan.strip_suffix("Scan").map_or_else(|| scan.to_owned(), |how| format!("{how} Scan")),
        _ => name.to_owned(),
    };
    let object = meta("scan_target").map(str::to_owned);

    let stats = o.get("executionStats").and_then(Value::as_object);
    let total = |name: &str| stats.and_then(|stats| stats.get(name)).and_then(|stat| stat.get("total")).and_then(number);
    let unit = |name: &str| stats.and_then(|stats| stats.get(name)).and_then(|stat| stat.get("unit")).and_then(Value::as_str);
    let loops = stats
        .and_then(|stats| stats.get("execution_summary"))
        .and_then(|summary| summary.get("num_executions"))
        .and_then(number)
        .map(|executions| executions.max(0.0) as u64);
    let actual_rows = total("rows").map(|rows| rows / loops.unwrap_or(1).max(1) as f64);
    let actual_time_ms = total("latency").zip(unit("latency")).and_then(|(value, unit)| milliseconds(value, unit));

    let mut props: Vec<(String, String)> = Vec::new();
    if let Some(role) = role {
        props.push(("link".to_owned(), role.to_owned()));
    }
    for (key, value) in metadata.into_iter().flatten() {
        if let Some(text) = prop_string(value) {
            props.push((key.clone(), text));
        }
    }
    for (key, value) in stats.into_iter().flatten() {
        // `{"total": "2", "unit": "rows"}` reads as `2 rows`; the histogram and summary as they are.
        let text = match (value.get("total").and_then(Value::as_str), value.get("unit").and_then(Value::as_str)) {
            (Some(total), Some(unit)) => Some(format!("{total} {unit}")),
            _ => prop_string(value),
        };
        if let Some(text) = text {
            props.push((key.clone(), text));
        }
    }

    PlanNode { operation, object, detail: None, actual_rows, actual_time_ms, loops, props, ..PlanNode::default() }
}

fn milliseconds(value: f64, unit: &str) -> Option<f64> {
    match unit.trim() {
        "usecs" | "us" => Some(value / 1000.0),
        "msecs" | "ms" => Some(value),
        "secs" | "s" => Some(value * 1000.0),
        _ => None,
    }
}

/// `"1.22 msecs"`, as `queryStats` writes a time.
fn duration_ms(text: &str) -> Option<f64> {
    let (value, unit) = text.trim().split_once(' ')?;
    milliseconds(value.parse().ok().filter(|value: &f64| value.is_finite())?, unit)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::{ExplainDialect, ExplainMode, Plan, PlanRows};

    fn parse(mode: ExplainMode, document: serde_json::Value) -> Result<Plan, crate::ExplainError> {
        let rows = PlanRows { columns: vec!["QUERY PLAN".into()], rows: vec![vec![Some(document.to_string())]] };
        Plan::parse(ExplainDialect::Spanner, mode, &rows)
    }

    /// Built by hand from the REST reference's `QueryPlan` and `PlanNode`; no real Spanner answered it.
    fn synthetic_profile() -> serde_json::Value {
        json!({
            "queryPlan": { "planNodes": [
                { "kind": "RELATIONAL", "displayName": "Distributed Union", "childLinks": [{ "childIndex": 1 }, { "childIndex": 4, "type": "Split Range" }],
                  "metadata": { "execution_method": "Row" },
                  "executionStats": { "rows": { "total": "6", "unit": "rows" }, "latency": { "total": "1.2", "unit": "msecs" }, "execution_summary": { "num_executions": "1" } } },
                { "index": 1, "kind": "RELATIONAL", "displayName": "Cross Apply", "childLinks": [{ "childIndex": 2, "type": "Input" }, { "childIndex": 3, "type": "Map" }] },
                { "index": 2, "kind": "RELATIONAL", "displayName": "Scan", "metadata": { "scan_type": "IndexScan", "scan_target": "SingersByName" },
                  "childLinks": [{ "childIndex": 5, "type": "Seek Condition" }, { "childIndex": 7, "variable": "SingerId" }],
                  "executionStats": { "rows": { "total": "4", "unit": "rows" }, "latency": { "total": "500", "unit": "usecs" }, "execution_summary": { "num_executions": "2" } } },
                { "index": 3, "kind": "RELATIONAL", "displayName": "Scan", "metadata": { "scan_type": "TableScan", "scan_target": "Albums" } },
                { "index": 4, "kind": "SCALAR", "displayName": "Constant", "shortRepresentation": { "description": "true" } },
                { "index": 5, "kind": "SCALAR", "displayName": "Function", "shortRepresentation": { "description": "($Name = 'O\\'Brien')" },
                  "childLinks": [{ "childIndex": 6 }] },
                { "index": 6, "kind": "RELATIONAL", "displayName": "Scalar Subquery" },
                { "index": 7, "kind": "SCALAR", "displayName": "Reference", "shortRepresentation": { "description": "SingerId" } }
            ] },
            "queryStats": { "rows_returned": "6", "elapsed_time": "1.22 msecs" }
        })
    }

    #[test]
    fn a_tree_comes_from_the_child_links_with_scalars_folded_into_their_operator() {
        let plan = parse(ExplainMode::Analyze, synthetic_profile()).unwrap();
        let shape: Vec<(u16, &str, Option<&str>)> = plan.nodes.iter().map(|node| (node.depth, node.operation.as_str(), node.object.as_deref())).collect();
        assert_eq!(
            shape,
            [
                (0, "Distributed Union", None),
                (1, "Cross Apply", None),
                (2, "Index Scan", Some("SingersByName")),
                // A subquery inside an expression hangs from the operator the expression belongs to.
                (3, "Scalar Subquery", None),
                (2, "Table Scan", Some("Albums")),
            ]
        );
        assert_eq!(plan.nodes[0].detail.as_deref(), Some("Split Range: true"));
        assert_eq!(plan.nodes[2].detail.as_deref(), Some("Seek Condition: ($Name = 'O\\'Brien')"));
        let scan = &plan.nodes[2];
        assert_eq!((scan.actual_rows, scan.loops, scan.actual_time_ms, scan.est_rows, scan.total_cost), (Some(2.0), Some(2), Some(0.5), None, None));
        assert!(plan.nodes[0].props.contains(&("rows".to_owned(), "6 rows".to_owned())));
        assert!(plan.nodes[4].props.contains(&("link".to_owned(), "Map".to_owned())));
        assert_eq!((plan.execution_ms, plan.warnings.len()), (Some(1.22), 0));
    }

    #[test]
    fn an_estimate_has_no_statistics_and_a_bad_plan_is_an_error() {
        let plan = parse(ExplainMode::Estimate, json!({ "queryPlan": { "planNodes": [{ "kind": "RELATIONAL", "displayName": "Serialize Result" }] } })).unwrap();
        assert_eq!((plan.nodes.len(), plan.nodes[0].actual_rows, plan.execution_ms), (1, None, None));
        assert!(parse(ExplainMode::Estimate, json!({ "queryPlan": { "planNodes": [] } })).is_err());
        assert!(parse(ExplainMode::Estimate, json!({ "queryStats": {} })).is_err());
        assert!(parse(ExplainMode::Estimate, json!({ "queryPlan": { "planNodes": [{ "childLinks": [{ "childIndex": 9 }] }] } })).is_err());
        // A `childIndex` left out is 0, the root, which is drawn already.
        let unnamed = json!({ "queryPlan": { "planNodes": [{ "displayName": "A", "childLinks": [{}, { "childIndex": 1 }] }, { "index": 1, "displayName": "B", "childLinks": [{ "type": "Input" }] }] } });
        assert_eq!(parse(ExplainMode::Estimate, unnamed).unwrap().nodes.len(), 2);
        // A link back to a node already drawn ends there.
        let looped = json!({ "queryPlan": { "planNodes": [{ "displayName": "A", "childLinks": [{ "childIndex": 1 }] }, { "displayName": "B", "childLinks": [{ "childIndex": 1 }, { "childIndex": 0 }] }] } });
        assert_eq!(parse(ExplainMode::Estimate, looped).unwrap().nodes.len(), 2);
    }
}
