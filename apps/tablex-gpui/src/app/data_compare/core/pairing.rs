//! Many tables in one run: which table of a source schema goes with which of a target schema, and the order a script writes them in.
//!
//! Pure functions over names, tested with no driver. The order follows the foreign keys of the target (the side that is written to):
//! a table comes after the tables it refers to, so its inserts find their parents; the deletes go the other way round.

use std::collections::HashMap;

use super::Tally;

/// A table on each side that goes by the same name; a side that has none is `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct Pair {
    pub(in crate::app) source: Option<String>,
    pub(in crate::app) target: Option<String>,
}

impl Pair {
    /// Both sides are there: the pair can be compared.
    pub(in crate::app) fn both(&self) -> bool {
        self.source.is_some() && self.target.is_some()
    }

    /// The name the list shows (the source's, else the target's).
    pub(in crate::app) fn name(&self) -> &str {
        self.source.as_deref().or(self.target.as_deref()).unwrap_or_default()
    }
}

/// Pairs the tables by name: exactly, else ignoring case when a name has one candidate on the other side. Sorted by name, the pairs
/// with a table on both sides and the ones with only one all in the one list.
pub(in crate::app) fn pair_tables(source: &[String], target: &[String]) -> Vec<Pair> {
    let mut by_lower: HashMap<String, Vec<usize>> = HashMap::new();
    for (at, name) in target.iter().enumerate() {
        by_lower.entry(name.to_lowercase()).or_default().push(at);
    }
    let mut taken = vec![false; target.len()];
    let mut pairs = Vec::with_capacity(source.len().max(target.len()));
    // Exact names first, so `Orders` and `orders` on one side find their own twins before any fallback.
    let mut matched: Vec<Option<usize>> = source.iter().map(|name| target.iter().position(|other| other == name)).collect();
    for at in matched.iter().flatten() {
        taken[*at] = true;
    }
    for (index, name) in source.iter().enumerate() {
        if matched[index].is_none() {
            let free: Vec<usize> = by_lower.get(&name.to_lowercase()).map(|list| list.iter().copied().filter(|at| !taken[*at]).collect()).unwrap_or_default();
            if let [only] = free.as_slice() {
                taken[*only] = true;
                matched[index] = Some(*only);
            }
        }
    }
    for (name, found) in source.iter().zip(matched) {
        pairs.push(Pair { source: Some(name.clone()), target: found.map(|at| target[at].clone()) });
    }
    for (at, name) in target.iter().enumerate() {
        if !taken[at] {
            pairs.push(Pair { source: None, target: Some(name.clone()) });
        }
    }
    pairs.sort_by_cached_key(|pair| (pair.name().to_lowercase(), pair.name().to_owned()));
    pairs
}

/// The name a foreign key's `referenced_table` stands for: the part after the last dot, unquoted.
pub(in crate::app) fn bare_table(reference: &str) -> String {
    reference.rsplit('.').next().unwrap_or(reference).trim_matches(|c| matches!(c, '"' | '`' | '[' | ']')).to_owned()
}

/// The order of `tables` (each with the tables it refers to) with every table after its parents; the indexes of `tables`. Ties go by
/// name. A cycle (or a self reference) cannot be ordered: the tables of it come last, by name, and the script is not wrong by it for
/// the rows whose references are met.
pub(in crate::app) fn parents_first(tables: &[(String, Vec<String>)]) -> Vec<usize> {
    let index: HashMap<String, usize> = tables.iter().enumerate().map(|(at, (name, _))| (name.to_lowercase(), at)).collect();
    let parents: Vec<Vec<usize>> = tables
        .iter()
        .enumerate()
        .map(|(at, (_, refers))| {
            let mut found: Vec<usize> = refers.iter().filter_map(|name| index.get(&bare_table(name).to_lowercase()).copied()).filter(|parent| *parent != at).collect();
            found.sort_unstable();
            found.dedup();
            found
        })
        .collect();
    let mut remaining: Vec<usize> = (0..tables.len()).collect();
    remaining.sort_by_cached_key(|at| tables[*at].0.to_lowercase());
    let mut done = vec![false; tables.len()];
    let mut order = Vec::with_capacity(tables.len());
    loop {
        let ready: Vec<usize> = remaining.iter().copied().filter(|at| parents[*at].iter().all(|parent| done[*parent])).collect();
        if ready.is_empty() {
            break;
        }
        // One level at a time keeps unrelated tables together and the order stable.
        for at in &ready {
            done[*at] = true;
        }
        remaining.retain(|at| !done[*at]);
        order.extend(ready);
    }
    order.extend(remaining);
    order
}

/// Where a pair stands in a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) enum PairStatus {
    /// Not compared yet.
    Pending,
    Running,
    Identical,
    /// The rows that differ.
    Differs(u64),
    Error(String),
}

impl PairStatus {
    /// What a finished compare of the pair found.
    pub(in crate::app) fn of(tally: &Tally) -> Self {
        match tally.differences() {
            0 => Self::Identical,
            n => Self::Differs(n),
        }
    }
}

/// The counts a run of many pairs ends with, for the summary line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(in crate::app) struct Summary {
    pub(in crate::app) identical: usize,
    pub(in crate::app) differs: usize,
    pub(in crate::app) only_source: usize,
    pub(in crate::app) only_target: usize,
    pub(in crate::app) errors: usize,
}

pub(in crate::app) fn summarize<'a>(rows: impl Iterator<Item = (&'a Pair, &'a PairStatus)>) -> Summary {
    let mut summary = Summary::default();
    for (pair, status) in rows {
        match (pair.source.is_some(), pair.target.is_some(), status) {
            (true, false, _) => summary.only_source += 1,
            (false, true, _) => summary.only_target += 1,
            (_, _, PairStatus::Identical) => summary.identical += 1,
            (_, _, PairStatus::Differs(_)) => summary.differs += 1,
            (_, _, PairStatus::Error(_)) => summary.errors += 1,
            _ => {}
        }
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn tables_pair_by_name_exactly_then_ignoring_case_and_the_unmatched_stay_listed() {
        let pairs = pair_tables(&names(&["orders", "Users", "audit", "Items"]), &names(&["items", "orders", "users", "archive"]));
        let view: Vec<(Option<&str>, Option<&str>)> = pairs.iter().map(|pair| (pair.source.as_deref(), pair.target.as_deref())).collect();
        assert_eq!(
            view,
            [(None, Some("archive")), (Some("audit"), None), (Some("Items"), Some("items")), (Some("orders"), Some("orders")), (Some("Users"), Some("users"))]
        );
        assert!(!pairs[0].both() && pairs[3].both());
    }

    #[test]
    fn two_names_that_differ_only_in_case_do_not_steal_each_others_twin() {
        let pairs = pair_tables(&names(&["Orders", "orders"]), &names(&["orders"]));
        let found: Vec<(&str, Option<&str>)> = pairs.iter().map(|pair| (pair.source.as_deref().unwrap(), pair.target.as_deref())).collect();
        assert!(found.contains(&("orders", Some("orders"))) && found.contains(&("Orders", None)), "{found:?}");
        // Two candidates for one name: no guess.
        let pairs = pair_tables(&names(&["ORDERS"]), &names(&["orders", "Orders"]));
        assert_eq!(pairs.iter().filter(|pair| pair.both()).count(), 0);
        assert_eq!(pairs.len(), 3);
    }

    #[test]
    fn a_table_comes_after_the_tables_it_refers_to() {
        let tables = vec![
            ("order_items".to_owned(), vec!["orders".to_owned(), "products".to_owned()]),
            ("orders".to_owned(), vec!["public.customers".to_owned()]),
            ("customers".to_owned(), vec![]),
            ("products".to_owned(), vec!["\"public\".\"categories\"".to_owned()]),
            ("categories".to_owned(), vec!["categories".to_owned()]),
            ("audit".to_owned(), vec![]),
        ];
        let order = parents_first(&tables);
        let position = |name: &str| order.iter().position(|at| tables[*at].0 == name).unwrap();
        assert_eq!(order.len(), tables.len());
        assert!(position("customers") < position("orders") && position("orders") < position("order_items"));
        assert!(position("categories") < position("products") && position("products") < position("order_items"));
        // The same input always gives the same order.
        assert_eq!(order, parents_first(&tables));
    }

    #[test]
    fn a_cycle_is_ordered_last_by_name_instead_of_looping() {
        let tables = vec![("b".to_owned(), vec!["a".to_owned()]), ("a".to_owned(), vec!["b".to_owned()]), ("z".to_owned(), vec![])];
        let order = parents_first(&tables);
        assert_eq!(order.iter().map(|at| tables[*at].0.as_str()).collect::<Vec<_>>(), ["z", "a", "b"]);
    }

    #[test]
    fn the_summary_counts_each_kind_of_pair() {
        let pair = |source: Option<&str>, target: Option<&str>| Pair { source: source.map(str::to_owned), target: target.map(str::to_owned) };
        let rows = [
            (pair(Some("a"), Some("a")), PairStatus::Identical),
            (pair(Some("b"), Some("b")), PairStatus::Differs(3)),
            (pair(Some("c"), None), PairStatus::Pending),
            (pair(None, Some("d")), PairStatus::Pending),
            (pair(Some("e"), Some("e")), PairStatus::Error("x".into())),
            (pair(Some("f"), Some("f")), PairStatus::Pending),
        ];
        let summary = summarize(rows.iter().map(|(pair, status)| (pair, status)));
        assert_eq!(summary, Summary { identical: 1, differs: 1, only_source: 1, only_target: 1, errors: 1 });
        assert_eq!(PairStatus::of(&Tally { same: 4, ..Tally::default() }), PairStatus::Identical);
        assert_eq!(PairStatus::of(&Tally { different: 1, only_target: 2, ..Tally::default() }), PairStatus::Differs(3));
    }
}
