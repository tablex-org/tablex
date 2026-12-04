//! Whole rows: the generators of every column, the foreign keys that pick a tuple of the parent's keys together, and the unique
//! keys (a column, or several together) whose repeats are dropped.

use std::collections::HashSet;
use std::sync::Arc;

use super::generators::{ColumnGen, ColumnSpec, GenError, Problem};
use super::rng::Rng;

/// Draws of a row that may be repeats of a unique key before the run gives up.
const RETRY_BUDGET: u32 = 200;

/// A foreign key: the columns (by position among the generated ones) take one tuple of the parent's keys.
#[derive(Debug, Clone)]
pub struct Reference {
    pub columns: Vec<usize>,
    /// The parent's distinct keys, each tuple in the order of `columns`.
    pub keys: Arc<Vec<Vec<String>>>,
    pub parent: String,
    /// Every column of the key takes NULL.
    pub nullable: bool,
}

/// The table's generated columns (the ones left out of the INSERT are not here) and how they relate.
#[derive(Debug, Clone)]
pub struct TableSpec {
    pub columns: Vec<ColumnSpec>,
    pub references: Vec<Reference>,
    /// Each unique key (a primary key, a unique index) as the positions of its columns.
    pub uniques: Vec<Vec<usize>>,
    pub seed: u64,
}

pub struct RowMaker {
    names: Vec<String>,
    gens: Vec<ColumnGen>,
    references: Vec<(Reference, Rng)>,
    uniques: Vec<(Vec<usize>, HashSet<u64>)>,
    row: u64,
}

fn fingerprint(cells: &[Option<String>], key: &[usize]) -> Option<u64> {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for &index in key {
        // A NULL in a unique key repeats nothing: the databases allow many.
        for byte in cells[index].as_deref()?.bytes().chain(std::iter::once(0)) {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    Some(hash)
}

impl RowMaker {
    pub fn new(spec: TableSpec) -> Result<Self, GenError> {
        let gens = spec.columns.iter().map(|column| ColumnGen::new(column, spec.seed)).collect::<Result<Vec<_>, _>>()?;
        let mut references = Vec::new();
        for reference in spec.references {
            let Some(&first) = reference.columns.first() else { continue };
            let first = &spec.columns[first];
            // A parent with no rows: a column that takes NULL goes on with NULL, any other cannot.
            if reference.keys.is_empty() && !reference.nullable {
                return Err(GenError { column: first.name.clone(), problem: Problem::NoParent(reference.parent.clone()) });
            }
            let rng = Rng::for_column(spec.seed, &format!("{}\0ref", first.name));
            references.push((reference, rng));
        }
        let uniques = spec.uniques.into_iter().map(|key| (key, HashSet::new())).collect();
        Ok(Self { names: spec.columns.iter().map(|column| column.name.clone()).collect(), gens, references, uniques, row: 0 })
    }

    /// The cells of the next row, one per generated column; `None` is NULL.
    pub fn next_row(&mut self) -> Result<Vec<Option<String>>, GenError> {
        for _ in 0..RETRY_BUDGET {
            let mut cells: Vec<Option<String>> = self.gens.iter_mut().map(|generator| generator.next(self.row)).collect();
            for (reference, rng) in &mut self.references {
                if reference.columns.first().is_none_or(|&first| cells[first].is_none()) || reference.keys.is_empty() {
                    for &column in &reference.columns {
                        cells[column] = None;
                    }
                    continue;
                }
                let tuple = &reference.keys[rng.below(reference.keys.len() as u64) as usize];
                for (&column, key) in reference.columns.iter().zip(tuple) {
                    cells[column] = Some(key.clone());
                }
            }
            let repeat = self.uniques.iter().any(|(key, seen)| fingerprint(&cells, key).is_some_and(|print| seen.contains(&print)));
            if repeat {
                continue;
            }
            for (key, seen) in &mut self.uniques {
                if let Some(print) = fingerprint(&cells, key) {
                    seen.insert(print);
                }
            }
            self.row += 1;
            return Ok(cells);
        }
        let key = self.uniques.iter().find(|(key, _)| key.len() == 1).or_else(|| self.uniques.first()).map(|(key, _)| key.iter().map(|&index| self.names[index].as_str()).collect::<Vec<_>>().join(", ")).unwrap_or_default();
        Err(GenError { column: key, problem: Problem::Exhausted })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_data::generators::{limits, Kind};

    fn column(name: &str, kind: Kind, params: &str, data_type: &str) -> ColumnSpec {
        ColumnSpec { name: name.into(), kind, params: params.into(), null_percent: 0.0, limits: limits(data_type), unique: false }
    }

    fn rows(spec: TableSpec, count: usize) -> Vec<Vec<Option<String>>> {
        let mut maker = RowMaker::new(spec).unwrap();
        (0..count).map(|_| maker.next_row().unwrap()).collect()
    }

    fn table(seed: u64) -> TableSpec {
        TableSpec { columns: vec![column("id", Kind::Sequence, "1,1", "int"), column("name", Kind::FullName, "", "text")], references: vec![], uniques: vec![vec![0]], seed }
    }

    #[test]
    fn the_same_seed_gives_the_same_rows_and_another_seed_other_ones() {
        assert_eq!(rows(table(5), 100), rows(table(5), 100));
        assert_ne!(rows(table(5), 100), rows(table(6), 100));
    }

    #[test]
    fn a_foreign_key_with_no_columns_is_left_out() {
        let mut spec = table(5);
        spec.references.push(Reference { columns: vec![], keys: Default::default(), parent: "parent".into(), nullable: false });
        assert_eq!(rows(spec, 10), rows(table(5), 10));
    }

    #[test]
    fn adding_a_column_leaves_the_others_as_they_were() {
        let mut wider = table(5);
        wider.columns.push(column("city", Kind::City, "", "text"));
        let (narrow, wide) = (rows(table(5), 50), rows(wider, 50));
        assert!(narrow.iter().zip(&wide).all(|(a, b)| a[..] == b[..2]));
    }

    #[test]
    fn a_foreign_key_picks_a_whole_tuple_of_the_parents_keys() {
        let keys: Vec<Vec<String>> = (1..=5).map(|n| vec![n.to_string(), format!("k{n}")]).collect();
        let spec = TableSpec {
            columns: vec![column("a", Kind::Reference, "", "int"), column("b", Kind::Reference, "", "text")],
            references: vec![Reference { columns: vec![0, 1], keys: Arc::new(keys.clone()), parent: "p".into(), nullable: false }],
            uniques: vec![],
            seed: 1,
        };
        for row in rows(spec, 200) {
            let tuple = vec![row[0].clone().unwrap(), row[1].clone().unwrap()];
            assert!(keys.contains(&tuple), "{tuple:?}");
        }
    }

    #[test]
    fn a_parent_without_rows_is_an_error_unless_the_column_takes_null() {
        let mut spec = TableSpec { columns: vec![column("a", Kind::Reference, "", "int")], references: vec![Reference { columns: vec![0], keys: Arc::new(Vec::new()), parent: "p".into(), nullable: false }], uniques: vec![], seed: 1 };
        let error = RowMaker::new(spec.clone()).err().unwrap();
        assert_eq!(error, GenError { column: "a".into(), problem: Problem::NoParent("p".into()) });
        spec.references[0].nullable = true;
        assert!(rows(spec, 5).iter().all(|row| row[0].is_none()));
    }

    #[test]
    fn repeats_of_a_unique_key_are_dropped_until_the_budget_runs_out() {
        let spec = TableSpec { columns: vec![column("n", Kind::Integer, "1..50", "int")], references: vec![], uniques: vec![vec![0]], seed: 3 };
        let mut maker = RowMaker::new(spec).unwrap();
        let mut seen = HashSet::new();
        let mut failure = None;
        for _ in 0..60 {
            match maker.next_row() {
                Ok(row) => assert!(seen.insert(row[0].clone()), "a repeat got through"),
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            }
        }
        // 50 values exist: the 51st row cannot be found, and the error names the column.
        assert_eq!(seen.len(), 50);
        assert_eq!(failure, Some(GenError { column: "n".into(), problem: Problem::Exhausted }));
    }

    #[test]
    fn a_unique_key_of_two_columns_repeats_only_as_a_pair() {
        let spec = TableSpec { columns: vec![column("a", Kind::Integer, "1..3", "int"), column("b", Kind::Integer, "1..3", "int")], references: vec![], uniques: vec![vec![0, 1]], seed: 2 };
        let all: HashSet<_> = rows(spec, 9).into_iter().collect();
        assert_eq!(all.len(), 9);
    }
}
