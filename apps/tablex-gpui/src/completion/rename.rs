//! Where the table alias or the CTE under the caret is written in its statement, for Rename.
//!
//! The statement is read as query blocks: itself, each subquery in parentheses, and each side of a `UNION`. A name before a dot belongs to
//! the innermost block that gives it to a table, so an alias two subqueries both use is renamed only where the caret's one is meant. A CTE is
//! known from its definition to the end of the parentheses it is in, inside its own body too when it may be recursive.
//!
//! The names of result columns (`count(*) AS total`) are not renamed: a query outside can use them in ways the text does not tell apart.

use std::ops::Range;

use super::sql::{Source, TableRef};
use super::sql_data::is_reserved_identifier;
use super::sql_lex::{lex, statement_bounds, Tok, Token};
use super::{SqlEditor, SqlFlavor};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Named {
    Alias,
    Cte,
}

/// The name under the caret and every place it is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rename {
    pub named: Named,
    /// As it is written, without its quotes.
    pub name: String,
    /// In the order of the text, quotes included.
    pub places: Vec<Range<usize>>,
    /// The other names its queries know their tables by.
    taken: Vec<String>,
}

impl Rename {
    /// Whether a table of the same queries is known as `name` already.
    pub fn is_taken(&self, name: &str) -> bool {
        self.taken.iter().any(|taken| taken.eq_ignore_ascii_case(name))
    }
}

/// A part of the statement where the aliases of its tables are known (token indexes).
struct Block<'a> {
    range: Range<usize>,
    /// The block of a subquery is inside this one.
    parent: Option<usize>,
    /// The parentheses it is in (a `UNION` puts several blocks in one).
    region: Range<usize>,
    refs: Vec<TableRef<'a>>,
}

struct Cte {
    name: usize,
    /// Where the name means it.
    scope: Range<usize>,
}

/// What a token is a use of.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Meaning {
    /// The alias at this token.
    Alias(usize),
    /// The CTE of this number.
    Cte(usize),
}

struct Reader<'a, 't> {
    source: Source<'a, 't>,
    blocks: Vec<Block<'a>>,
    ctes: Vec<Cte>,
    flavor: SqlFlavor,
}

/// The alias or CTE the caret at byte `cursor` of `text` is on; `None` for any other word.
pub fn rename_at(editor: &SqlEditor<'_>, text: &str, cursor: usize) -> Option<Rename> {
    if editor.fragment_of.is_some() || !text.is_char_boundary(cursor) {
        return None;
    }
    let mut tokens = lex(text, statement_bounds(text, cursor, editor.flavor), editor.flavor);
    tokens.retain(|token| token.kind != Tok::Comment);
    let named = |token: &Token| matches!(token.kind, Tok::Word | Tok::Quoted) && token.terminated;
    let at = tokens
        .iter()
        .position(|token| named(token) && token.start <= cursor && cursor < token.end)
        .or_else(|| tokens.iter().position(|token| named(token) && token.end == cursor))?;
    let reader = Reader::new(Source { text, tokens: &tokens }, editor.flavor);
    let uses: Vec<(usize, Meaning)> = (0..tokens.len()).filter_map(|index| Some((index, reader.meaning(index)?))).collect();
    let meant = uses.iter().find(|(index, _)| *index == at)?.1;
    let places: Vec<usize> = uses.iter().filter(|(_, meaning)| *meaning == meant).map(|(index, _)| *index).collect();
    let name = reader.source.ident(at)?.to_owned();
    let mut taken = Vec::new();
    for (number, block) in reader.blocks.iter().enumerate() {
        // The queries it is used in, and those between them and it.
        let used = |mut inner: usize| loop {
            if inner == number {
                return true;
            }
            match reader.blocks[inner].parent {
                Some(parent) => inner = parent,
                None => return false,
            }
        };
        if places.iter().any(|&place| reader.block_of(place).is_some_and(used)) {
            taken.extend(block.refs.iter().map(|table| table.exposed_name().to_owned()));
        }
    }
    taken.extend(reader.ctes.iter().filter_map(|cte| reader.source.ident(cte.name)).map(str::to_owned));
    taken.retain(|other| !other.eq_ignore_ascii_case(&name));
    Some(Rename {
        named: match meant {
            Meaning::Alias(_) => Named::Alias,
            Meaning::Cte(_) => Named::Cte,
        },
        name,
        places: places.into_iter().map(|index| tokens[index].start..tokens[index].end).collect(),
        taken,
    })
}

/// `name` as it is written in place of the old one: quoted when it is no plain word, or a word of the language.
pub fn written(editor: &SqlEditor<'_>, name: &str) -> String {
    let mut chars = name.chars();
    let plain = chars.next().is_some_and(|c| c == '_' || c.is_alphabetic()) && chars.all(|c| c == '_' || c == '$' || c.is_alphanumeric());
    if plain && !is_reserved_identifier(name) {
        return name.to_owned();
    }
    let (open, close) = if editor.flavor == SqlFlavor::Mssql { ('[', ']') } else { (editor.identifier_quote, editor.identifier_quote) };
    format!("{open}{}{close}", name.replace(close, &format!("{close}{close}")))
}

impl<'a, 't> Reader<'a, 't> {
    fn new(source: Source<'a, 't>, flavor: SqlFlavor) -> Self {
        let mut reader = Self { source, blocks: Vec::new(), ctes: Vec::new(), flavor };
        let all = 0..reader.source.tokens.len();
        reader.read_region(all.clone(), None);
        for open in all {
            if reader.source.kind(open) == Some(Tok::Open) && reader.source.starts_subquery(open) {
                let close = reader.source.matching_close(open).min(reader.source.tokens.len());
                let parent = reader.block_of(open);
                reader.read_region(open + 1..close, parent);
            }
        }
        reader.read_ctes();
        reader
    }

    /// The blocks of one pair of parentheses: a `UNION` starts another.
    fn read_region(&mut self, region: Range<usize>, parent: Option<usize>) {
        let (mut depth, mut start) = (0usize, region.start);
        let mut cuts = Vec::new();
        for index in region.clone() {
            match self.source.kind(index) {
                Some(Tok::Open) => depth += 1,
                Some(Tok::Close) => depth = depth.saturating_sub(1),
                Some(Tok::Word) if depth == 0 && ["UNION", "INTERSECT", "EXCEPT", "MINUS"].iter().any(|word| self.source.is_keyword(index, word)) => cuts.push(index),
                _ => {}
            }
        }
        cuts.push(region.end);
        for end in cuts {
            let mut refs = Vec::new();
            self.source.collect_refs(start..end, None, &mut refs);
            self.collect_using(start..end, &mut refs);
            self.blocks.push(Block { range: start..end, parent, region: region.clone(), refs });
            start = end;
        }
    }

    /// `USING source AS s` of a `MERGE`, and of PostgreSQL's `DELETE`: a table, not the columns of a join.
    fn collect_using(&self, range: Range<usize>, refs: &mut Vec<TableRef<'a>>) {
        let mut depth = 0usize;
        for index in range {
            match self.source.kind(index) {
                Some(Tok::Open) => depth += 1,
                Some(Tok::Close) => depth = depth.saturating_sub(1),
                Some(Tok::Word) if depth == 0 && self.source.is_keyword(index, "USING") => {
                    let next = index + 1;
                    if self.source.kind(next) != Some(Tok::Open) {
                        refs.extend(self.source.table_ref(next, None).0);
                    } else if self.source.starts_subquery(next) {
                        let mut after = self.source.matching_close(next) + 1;
                        if self.source.is_keyword(after, "AS") {
                            after += 1;
                        }
                        if let Some(name) = self.source.ident(after).filter(|_| !self.source.is_keyword(after, "ON")) {
                            refs.push(TableRef { namespace: None, name, alias: None, derived: true, span: (0, 0) });
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn read_ctes(&mut self) {
        let mut found = Vec::new();
        for with in 0..self.source.tokens.len() {
            if !self.source.is_keyword(with, "WITH") {
                continue;
            }
            let Some(region) = self.block_of(with).map(|block| self.blocks[block].region.clone()) else { continue };
            let recursive = self.source.is_keyword(with + 1, "RECURSIVE");
            // These know a recursive one without the word.
            let within = recursive || matches!(self.flavor, SqlFlavor::Mssql | SqlFlavor::Firebird | SqlFlavor::Sqlite);
            let mut index = with + 1 + usize::from(recursive);
            while self.source.ident(index).is_some() {
                let name = index;
                index += 1;
                if self.source.kind(index) == Some(Tok::Open) {
                    index = self.source.matching_close(index) + 1;
                }
                if !self.source.is_keyword(index, "AS") {
                    break;
                }
                index += 1;
                while self.source.is_keyword(index, "NOT") || self.source.is_keyword(index, "MATERIALIZED") {
                    index += 1;
                }
                if self.source.kind(index) != Some(Tok::Open) {
                    break;
                }
                let close = self.source.matching_close(index);
                found.push(Cte { name, scope: if within { index } else { close }..region.end });
                index = close + 1;
                if self.source.kind(index) != Some(Tok::Comma) {
                    break;
                }
                index += 1;
            }
        }
        self.ctes = found;
    }

    /// The innermost block a token is in.
    fn block_of(&self, index: usize) -> Option<usize> {
        self.blocks.iter().enumerate().filter(|(_, block)| block.range.contains(&index)).min_by_key(|(_, block)| block.range.len()).map(|(number, _)| number)
    }

    /// The token a name of the text was read from.
    fn token_of(&self, name: &str) -> Option<usize> {
        let start = (name.as_ptr() as usize).checked_sub(self.source.text.as_ptr() as usize)?;
        let index = self.source.tokens.partition_point(|token| token.end <= start);
        (index < self.source.tokens.len()).then_some(index)
    }

    /// The CTE a table written at token `index` is, if it is one.
    fn cte_of(&self, name: &str, index: usize) -> Option<usize> {
        self.ctes
            .iter()
            .enumerate()
            .filter(|(_, cte)| cte.scope.contains(&index) && self.source.ident(cte.name).is_some_and(|known| known.eq_ignore_ascii_case(name)))
            // The nearest one: of the innermost parentheses, then the last defined.
            .max_by_key(|(_, cte)| (std::cmp::Reverse(cte.scope.end), cte.scope.start))
            .map(|(number, _)| number)
    }

    /// What `table` is known by.
    fn known_as(&self, table: &TableRef<'a>) -> Option<Meaning> {
        match table.alias {
            Some(alias) => self.token_of(alias).map(Meaning::Alias),
            None if table.derived => self.token_of(table.name).map(Meaning::Alias),
            None if table.namespace.is_none() => self.cte_of(table.name, self.token_of(table.name)?).map(Meaning::Cte),
            None => None,
        }
    }

    /// The table `name` stands for at token `index`: of its own query first, then of those around it.
    fn resolve(&self, name: &str, index: usize) -> Option<Meaning> {
        let mut block = self.block_of(index);
        while let Some(number) = block {
            let tables = &self.blocks[number].refs;
            // An aliased table first: `UPDATE o SET ... FROM orders o` names it twice.
            let found = tables.iter().filter(|table| table.answers_to(name)).max_by_key(|table| table.alias.is_some() || table.derived);
            if let Some(table) = found {
                return self.known_as(table);
            }
            block = self.blocks[number].parent;
        }
        None
    }

    fn meaning(&self, index: usize) -> Option<Meaning> {
        let name = self.source.ident(index)?;
        if index > 0 && self.source.kind(index - 1) == Some(Tok::Dot) {
            return None;
        }
        if let Some(number) = self.ctes.iter().position(|cte| cte.name == index) {
            return Some(Meaning::Cte(number));
        }
        // `o.status`, `o.*`.
        if self.source.kind(index + 1) == Some(Tok::Dot) {
            return self.resolve(name, index);
        }
        let block = self.block_of(index)?;
        for table in &self.blocks[block].refs {
            // Where the alias is given.
            if table.alias.or(table.derived.then_some(table.name)).and_then(|alias| self.token_of(alias)) == Some(index) {
                return Some(Meaning::Alias(index));
            }
            // The table itself: a CTE, or the alias a later `FROM` of the same statement gives (`UPDATE o SET ... FROM orders o`).
            if !table.derived && table.alias.is_none() && table.namespace.is_none() && self.token_of(table.name) == Some(index) {
                return self.resolve(name, index);
            }
        }
        if self.is_whole_row(index) || self.is_deleted(index, block) {
            return self.resolve(name, index).filter(|meaning| matches!(meaning, Meaning::Alias(_)));
        }
        // A CTE read with an alias of its own: `FROM recent r`.
        self.blocks[block].refs.iter().find(|table| table.namespace.is_none() && !table.derived && self.token_of(table.name) == Some(index)).and_then(|table| self.cte_of(table.name, index)).map(Meaning::Cte)
    }

    /// `count(o)`, `row_to_json(o)`: the row of a table, where the language has that.
    fn is_whole_row(&self, index: usize) -> bool {
        if !matches!(self.flavor, SqlFlavor::Postgres | SqlFlavor::Duckdb | SqlFlavor::Spanner | SqlFlavor::Bigquery) || index < 2 {
            return false;
        }
        let called = self.source.kind(index - 1) == Some(Tok::Open) && self.source.kind(index + 1) == Some(Tok::Close);
        let function = self.source.word(index - 2).is_some_and(|word| !is_reserved_identifier(word) && !word.eq_ignore_ascii_case("USING"));
        // Not the columns of an `INSERT`, a CTE or an alias.
        let columns = index >= 3 && (self.source.kind(index - 3) == Some(Tok::Dot) || self.source.kind(index - 3) == Some(Tok::Close) || ["INTO", "AS", "WITH", "RECURSIVE", "JOIN", "FROM"].iter().any(|word| self.source.is_keyword(index - 3, word)));
        called && function && !columns && !self.source.is_keyword(index + 2, "AS")
    }

    /// `DELETE o FROM orders o`, `DELETE o, i FROM ...`.
    fn is_deleted(&self, index: usize, block: usize) -> bool {
        let mut before = index;
        while before > self.blocks[block].range.start + 1 && self.source.kind(before - 1) == Some(Tok::Comma) {
            before -= 2;
        }
        before > 0 && self.source.is_keyword(before - 1, "DELETE") && !self.source.is_keyword(index, "FROM")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::KeywordCase;

    fn editor(flavor: SqlFlavor) -> SqlEditor<'static> {
        SqlEditor { flavor, identifier_quote: if matches!(flavor, SqlFlavor::Mysql) { '`' } else { '"' }, keyword_case: KeywordCase::Keep, manual: false, fragment_of: None, snippets: &[] }
    }

    /// Renames the name at `|` to `new`.
    fn renamed(flavor: SqlFlavor, sql: &str, new: &str) -> Option<String> {
        let cursor = sql.find('|').expect("a caret");
        let mut text = sql.replacen('|', "", 1);
        let rename = rename_at(&editor(flavor), &text, cursor)?;
        for place in rename.places.iter().rev() {
            text.replace_range(place.clone(), new);
        }
        Some(text)
    }

    fn pg(sql: &str) -> Option<String> {
        renamed(SqlFlavor::Postgres, sql, "zz")
    }

    #[test]
    fn an_alias_is_renamed_where_it_is_given_and_used() {
        assert_eq!(pg("SELECT o.id, o.* FROM orders |o JOIN items AS i ON i.order_id = o.id WHERE o.id > 1").unwrap(), "SELECT zz.id, zz.* FROM orders zz JOIN items AS i ON i.order_id = zz.id WHERE zz.id > 1");
        assert_eq!(pg("SELECT o.id FROM orders AS o WHERE |o.o = 'o' -- o\n").unwrap(), "SELECT zz.id FROM orders AS zz WHERE zz.o = 'o' -- o\n");
        assert_eq!(pg("SELECT \"O\".id FROM orders \"O\" WHERE \"O|\".id = 1").unwrap(), "SELECT zz.id FROM orders zz WHERE zz.id = 1");
        assert_eq!(pg("SELECT 1 FROM a o; SELECT o|.id FROM b o; SELECT o.id FROM c o").unwrap(), "SELECT 1 FROM a o; SELECT zz.id FROM b zz; SELECT o.id FROM c o");
    }

    #[test]
    fn an_alias_of_a_subquery_and_of_a_union_is_its_own() {
        let both = "SELECT o.id FROM orders o WHERE EXISTS (SELECT 1 FROM items o WHERE o.id = 1)";
        assert_eq!(pg(&both.replacen("orders o", "orders |o", 1)).unwrap(), "SELECT zz.id FROM orders zz WHERE EXISTS (SELECT 1 FROM items o WHERE o.id = 1)");
        assert_eq!(pg(&both.replacen("items o", "items |o", 1)).unwrap(), "SELECT o.id FROM orders o WHERE EXISTS (SELECT 1 FROM items zz WHERE zz.id = 1)");
        // One that is used inside it.
        assert_eq!(pg("SELECT 1 FROM orders |o WHERE EXISTS (SELECT 1 FROM items i WHERE i.order_id = o.id)").unwrap(), "SELECT 1 FROM orders zz WHERE EXISTS (SELECT 1 FROM items i WHERE i.order_id = zz.id)");
        assert_eq!(pg("SELECT o.a FROM x o UNION ALL SELECT |o.a FROM y o").unwrap(), "SELECT o.a FROM x o UNION ALL SELECT zz.a FROM y zz");
        assert_eq!(pg("SELECT s.n FROM (SELECT count(*) AS n FROM orders) AS |s").unwrap(), "SELECT zz.n FROM (SELECT count(*) AS n FROM orders) AS zz");
    }

    #[test]
    fn a_cte_is_renamed_with_every_query_that_reads_it() {
        assert_eq!(
            pg("WITH |recent AS (SELECT * FROM orders), big AS (SELECT * FROM recent) SELECT recent.id, r.id FROM recent JOIN recent r ON true JOIN big ON true").unwrap(),
            "WITH zz AS (SELECT * FROM orders), big AS (SELECT * FROM zz) SELECT zz.id, r.id FROM zz JOIN zz r ON true JOIN big ON true"
        );
        assert_eq!(pg("WITH orders AS (SELECT * FROM orders) SELECT * FROM |orders").unwrap(), "WITH zz AS (SELECT * FROM orders) SELECT * FROM zz");
        assert_eq!(pg("WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM t) SELECT |t.n FROM t").unwrap(), "WITH RECURSIVE zz(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM zz) SELECT zz.n FROM zz");
        assert_eq!(renamed(SqlFlavor::Mssql, "WITH t AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM t) SELECT n FROM [t|]", "zz").unwrap(), "WITH zz AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM zz) SELECT n FROM zz");
        assert_eq!(pg("INSERT INTO log WITH |c AS (SELECT 1) SELECT * FROM c UNION SELECT * FROM c").unwrap(), "INSERT INTO log WITH zz AS (SELECT 1) SELECT * FROM zz UNION SELECT * FROM zz");
        // An inner one of the same name.
        assert_eq!(pg("WITH c AS (SELECT 1) SELECT * FROM |c, (WITH c AS (SELECT 2) SELECT * FROM c) d").unwrap(), "WITH zz AS (SELECT 1) SELECT * FROM zz, (WITH c AS (SELECT 2) SELECT * FROM c) d");
        assert_eq!(pg("WITH c AS (SELECT 1) SELECT * FROM s.c, |c").unwrap(), "WITH zz AS (SELECT 1) SELECT * FROM s.c, zz");
    }

    #[test]
    fn changes_and_whole_rows_use_an_alias_without_a_dot() {
        assert_eq!(renamed(SqlFlavor::Mssql, "UPDATE o SET o.a = 1 FROM orders |o", "zz").unwrap(), "UPDATE zz SET zz.a = 1 FROM orders zz");
        assert_eq!(renamed(SqlFlavor::Mysql, "DELETE |o, i FROM orders o JOIN items i ON i.o = o.id", "zz").unwrap(), "DELETE zz, i FROM orders zz JOIN items i ON i.o = zz.id");
        assert_eq!(pg("UPDATE orders AS |o SET total = 1 WHERE o.id = 1").unwrap(), "UPDATE orders AS zz SET total = 1 WHERE zz.id = 1");
        assert_eq!(pg("DELETE FROM orders o USING items |i WHERE i.id = o.id").unwrap(), "DELETE FROM orders o USING items zz WHERE zz.id = o.id");
        assert_eq!(pg("MERGE INTO orders t USING (SELECT 1 AS id) |s ON s.id = t.id WHEN MATCHED THEN DELETE").unwrap(), "MERGE INTO orders t USING (SELECT 1 AS id) zz ON zz.id = t.id WHEN MATCHED THEN DELETE");
        assert_eq!(pg("SELECT row_to_json(o), count(id) FROM orders |o").unwrap(), "SELECT row_to_json(zz), count(id) FROM orders zz");
        // There a column has the name.
        assert_eq!(renamed(SqlFlavor::Mysql, "SELECT count(o) FROM orders |o", "zz").unwrap(), "SELECT count(o) FROM orders zz");
        assert_eq!(pg("SELECT a.o FROM a JOIN b |o USING (o)").unwrap(), "SELECT a.o FROM a JOIN b zz USING (o)");
    }

    #[test]
    fn other_words_are_not_renamed() {
        for sql in ["SELECT |id FROM orders o", "SELECT o.|id FROM orders o", "SELECT o.id FROM |orders o", "SEL|ECT 1", "SELECT count(*) AS |total FROM orders", "SELECT 'o|' FROM orders o", "SELECT orders|.id FROM orders", "|"] {
            assert_eq!(pg(sql), None, "{sql}");
        }
    }

    #[test]
    fn a_name_of_the_same_queries_is_taken_and_a_word_of_the_language_is_quoted() {
        let sql = "SELECT 1 FROM orders o JOIN items i ON true WHERE EXISTS (SELECT 1 FROM tags t WHERE t.id = o.id) AND EXISTS (SELECT 1 FROM users u)";
        let rename = rename_at(&editor(SqlFlavor::Postgres), sql, sql.find("o JOIN").unwrap()).unwrap();
        assert_eq!((rename.named, rename.name.as_str(), rename.places.len()), (Named::Alias, "o", 2));
        assert!(rename.is_taken("I") && rename.is_taken("t") && !rename.is_taken("u") && !rename.is_taken("o"));
        assert_eq!(written(&editor(SqlFlavor::Postgres), "Orders2"), "Orders2");
        assert_eq!(written(&editor(SqlFlavor::Postgres), "order"), "\"order\"");
        assert_eq!(written(&editor(SqlFlavor::Mysql), "my o`s"), "`my o``s`");
        assert_eq!(written(&editor(SqlFlavor::Mssql), "a]b"), "[a]]b]");
    }
}
