//! Live diagnostics of one statement: a table the catalog does not have, a column a known table does
//! not have. Pure Rust over the cached [`Catalog`]; it never asks for anything to be loaded.
//!
//! The rule is *no false positives*: whatever cannot be told for sure is left alone. A table is
//! reported only when the catalog says its schema's list is fully cached ([`Catalog::relations_loaded`]),
//! a column only when the table's columns are cached and no other name could stand for it (a derived
//! table, a CTE, a table created in the script, a function, an alias, another schema or database that
//! is not loaded, a name the dialect's case rules could match).
//!
//! Only `SELECT`, `WITH`, `INSERT`, `UPDATE` and `DELETE` statements are read, and the columns that
//! are checked are in clear places: `qualifier.column`, a column that is a select item alone or
//! stands before a comparison in `WHERE` / `AND` / `OR` / `ON`, the left side of a `SET`
//! assignment and an `INSERT` column list.

use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

use super::sql::{Source, TableRef};
use super::sql_data::{is_keyword, is_niladic};
use super::sql_lex::{lex, Tok, Token};
use super::{Catalog, SqlEditor, SqlFlavor};

/// A statement longer than this (bytes) is not checked: it is not even lexed.
const MAX_BYTES: usize = 1 << 20;

/// A statement of more tokens than this is not checked. The check runs on the UI thread at every
/// typing pause and is linear in the tokens, but a script pasted without `;` is one statement: this
/// keeps the worst pause bounded (60,000 tokens take tens of ms in a debug build). A 2000-line query
/// is about 60,000 tokens, so a big hand-written statement stays under; a bulk `INSERT` dump goes
/// over, and has nothing to report.
const MAX_TOKENS: usize = 100_000;

/// What is wrong at a place of the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    UnknownTable { name: String },
    UnknownColumn { column: String, table: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnosis {
    /// Byte range of the offending name in the text.
    pub range: Range<usize>,
    pub problem: Problem,
}

/// What the rest of the script says about the statement.
#[derive(Debug, Clone, Default)]
pub struct Script {
    /// Tables and views the script creates or renames to (they exist for the session before the
    /// catalog lists them): never reported.
    pub created: Vec<String>,
    /// The script sets the schema or database the names resolve to (`USE`, `search_path`): names without a
    /// schema are then not reported.
    pub changes_schema: bool,
}

impl Script {
    /// Reads what matters of the whole script: one pass of the lexer.
    pub fn of(text: &str, flavor: SqlFlavor) -> Self {
        let tokens: Vec<Token> = lex(text, 0..text.len(), flavor)
            .into_iter()
            .filter(|token| token.kind != Tok::Comment)
            .collect();
        let source = Source { text, tokens: &tokens };
        let mut script = Self::default();
        let mut statement_start = true;
        for (index, token) in tokens.iter().enumerate() {
            let word = source.word(index).map(str::to_ascii_uppercase);
            match (statement_start, word.as_deref()) {
                (true, Some("USE")) => script.changes_schema = true,
                (_, Some("SEARCH_PATH" | "CURRENT_SCHEMA" | "SCHEMA")) if index > 0 && source.is_keyword(index - 1, "SET") => {
                    script.changes_schema = true;
                }
                (_, Some("SEARCH_PATH")) => script.changes_schema = true,
                (_, Some("TABLE" | "VIEW")) if is_create(&source, index) => {
                    script.created.extend(name_after(&source, index + 1));
                }
                (_, Some("TO")) if index > 0 && source.is_keyword(index - 1, "RENAME") => {
                    script.created.extend(name_after(&source, index + 1));
                }
                _ => {}
            }
            statement_start = token.kind == Tok::Semi;
        }
        script
    }

    fn creates(&self, name: &str) -> bool {
        self.created.iter().any(|created| created.eq_ignore_ascii_case(name))
    }
}

/// `CREATE [OR REPLACE] [TEMP | TEMPORARY | UNLOGGED | MATERIALIZED | ...] TABLE | VIEW` at `index`.
fn is_create(source: &Source<'_, '_>, index: usize) -> bool {
    (index.saturating_sub(5)..index).any(|before| source.is_keyword(before, "CREATE"))
        && !(index.saturating_sub(5)..index).any(|before| source.kind(before) == Some(Tok::Semi))
}

/// The last name of `[IF NOT EXISTS] schema.name` from `index`.
fn name_after(source: &Source<'_, '_>, mut index: usize) -> Option<String> {
    for word in ["IF", "NOT", "EXISTS"] {
        if source.is_keyword(index, word) {
            index += 1;
        }
    }
    let mut name = source.ident(index)?;
    while source.kind(index + 1) == Some(Tok::Dot) {
        name = source.ident(index + 2)?;
        index += 2;
    }
    Some(name.to_owned())
}

/// Tables and views that every database has and the catalog does not list: the system catalogs.
fn is_system_relation(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    ["pg_", "sqlite_", "information_schema", "performance_schema", "sysobjects", "syscolumns", "sysindexes", "sysusers", "v$", "gv$"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
        || name == "dual"
}

/// Names that no `catalog.columns` knows: system columns of the engines.
fn is_system_column(name: &str) -> bool {
    name.starts_with('_')
        || ["ctid", "xmin", "xmax", "cmin", "cmax", "tableoid", "oid", "rowid", "rownum"]
            .iter()
            .any(|system| system.eq_ignore_ascii_case(name))
}

struct Checker<'a, 't> {
    editor: &'t SqlEditor<'a>,
    catalog: &'a dyn Catalog,
    source: &'t Source<'a, 't>,
    script: &'t Script,
    ctes: Vec<&'a str>,
    blocks: Vec<(Range<usize>, Vec<TableRef<'a>>)>,
    /// Per token, the innermost block it is in (an index of `blocks`).
    owner: Vec<usize>,
    /// Per block, the tables visible in it: its own and those of the blocks around it.
    scopes: Vec<Vec<TableRef<'a>>>,
    columns: HashMap<(String, String), Option<Rc<[String]>>>,
    aliases: Vec<&'a str>,
    out: Vec<Diagnosis>,
}

/// Diagnoses the statement at `statement` (a byte range of `text`) against the cached catalog.
pub fn diagnose<'a>(
    editor: &SqlEditor<'a>,
    text: &'a str,
    statement: Range<usize>,
    catalog: &'a dyn Catalog,
    script: &Script,
) -> Vec<Diagnosis> {
    if editor.fragment_of.is_some() || statement.len() > MAX_BYTES {
        return Vec::new();
    }
    let tokens: Vec<Token> = lex(text, statement, editor.flavor)
        .into_iter()
        .filter(|token| token.kind != Tok::Comment)
        .collect();
    if tokens.len() > MAX_TOKENS {
        return Vec::new();
    }
    let source = Source { text, tokens: &tokens };
    let lead =source.word(0).map(str::to_ascii_uppercase);
    if !matches!(lead.as_deref(), Some("SELECT" | "WITH" | "INSERT" | "UPDATE" | "DELETE")) {
        return Vec::new();
    }
    let mut checker = Checker {
        editor,
        catalog,
        source: &source,
        script,
        ctes: Vec::new(),
        blocks: Vec::new(),
        owner: Vec::new(),
        scopes: Vec::new(),
        columns: HashMap::new(),
        aliases: Vec::new(),
        out: Vec::new(),
    };
    checker.collect();
    checker.tables(lead.as_deref() == Some("INSERT"));
    checker.qualified_columns();
    checker.plain_columns(lead.as_deref());
    if lead.as_deref() == Some("INSERT") {
        checker.insert_columns();
    }
    checker.out.sort_by_key(|diagnosis| diagnosis.range.start);
    checker.out.dedup();
    checker.out
}

impl<'a> Checker<'a, '_> {
    fn flavor(&self) -> SqlFlavor {
        self.editor.flavor
    }

    /// CTE names, aliases, and the tables of every query block.
    fn collect(&mut self) {
        let source = self.source;
        let count = source.tokens.len();
        // `name [(columns)] AS [NOT] [MATERIALIZED] (`
        for index in 0..count {
            let Some(name) = source.ident(index).filter(|_| matches!(source.kind(index), Some(Tok::Word | Tok::Quoted))) else {
                continue;
            };
            let mut next = index + 1;
            if source.kind(next) == Some(Tok::Open) {
                next = source.matching_close(next) + 1;
            }
            if !source.is_keyword(next, "AS") {
                continue;
            }
            next += 1;
            for modifier in ["NOT", "MATERIALIZED"] {
                if source.is_keyword(next, modifier) {
                    next += 1;
                }
            }
            if source.kind(next) == Some(Tok::Open) {
                self.ctes.push(name);
            }
        }
        // Aliases: after `AS`, and the implicit ones that follow a select item.
        for index in 1..count {
            if matches!(source.kind(index), Some(Tok::Word | Tok::Quoted)) {
                // A name right after something that ends an item (a name that is not a keyword, a `)`, a literal).
                let after_item = match source.kind(index - 1) {
                    Some(Tok::Word) => source.word(index - 1).is_some_and(|word| !is_keyword(word, self.flavor())),
                    Some(Tok::Quoted | Tok::Close | Tok::Num | Tok::Str) => true,
                    _ => false,
                };
                if let Some(alias) = source.ident(index) {
                    if source.is_keyword(index - 1, "AS") || (after_item && !is_keyword(alias, self.flavor())) {
                        self.aliases.push(alias);
                    }
                }
            }
        }
        // The blocks: the whole statement, and each subquery.
        let mut ranges: Vec<Range<usize>> = Vec::new();
        ranges.push(0..count);
        for (index, token) in source.tokens.iter().enumerate() {
            if token.kind == Tok::Open && source.starts_subquery(index) {
                ranges.push(index + 1..source.matching_close(index).min(count));
            }
        }
        for range in ranges {
            let mut refs = Vec::new();
            source.collect_refs(range.clone(), None, &mut refs);
            self.blocks.push((range, refs));
        }
        // Blocks come in the order of their opening parenthesis: each one is inside the nearest
        // earlier block that still holds it, and a later (inner) block wins a token.
        self.owner = vec![0; count];
        let mut open: Vec<usize> = Vec::new();
        for (at, (range, refs)) in self.blocks.iter().enumerate() {
            while open.last().is_some_and(|&outer| {
                let outer = &self.blocks[outer].0;
                !(outer.start <= range.start && range.end <= outer.end)
            }) {
                open.pop();
            }
            let mut scope = open.last().map(|&outer| self.scopes[outer].clone()).unwrap_or_default();
            scope.extend(refs.iter().copied());
            self.scopes.push(scope);
            open.push(at);
            self.owner[range.clone()].fill(at);
        }
    }

    /// The tables visible at token `index`: those of its block and of the blocks around it.
    fn scope(&self, index: usize) -> &[TableRef<'a>] {
        &self.scopes[self.owner[index]]
    }

    fn is_cte(&self, name: &str) -> bool {
        self.ctes.iter().any(|cte| cte.eq_ignore_ascii_case(name)) || self.script.creates(name)
    }

    /// Whether the names `written` and `known` are the same name in this dialect. `quoted`: `written`
    /// was in quotes. PostgreSQL keeps the case of a quoted name; the others are read loosely.
    fn same(&self, known: &str, written: &str, quoted: bool) -> bool {
        if quoted && matches!(self.flavor(), SqlFlavor::Postgres | SqlFlavor::Firebird | SqlFlavor::SpannerPostgres) {
            known == written
        } else {
            known.eq_ignore_ascii_case(written)
        }
    }

    fn quoted_at(&self, end: usize) -> bool {
        self.source.text[..end].ends_with(['"', '`', ']'])
    }

    fn columns_of(&mut self, table: &TableRef<'a>) -> Option<Rc<[String]>> {
        let key = (
            table.namespace.unwrap_or_default().to_ascii_lowercase(),
            table.name.to_ascii_lowercase(),
        );
        if let Some(known) = self.columns.get(&key) {
            return known.clone();
        }
        let mut names = Vec::new();
        let loaded = self.catalog.columns(table.namespace, table.name, &mut |column| names.push(column.name.to_owned()));
        let known = loaded.then(|| Rc::from(names));
        self.columns.insert(key, known.clone());
        known
    }

    // ---- tables --------------------------------------------------------------------------------

    fn tables(&mut self, insert: bool) {
        let mut refs: Vec<TableRef<'a>> = self.blocks.iter().flat_map(|(_, refs)| refs.iter().copied()).collect();
        if insert {
            refs.extend(self.insert_target());
        }
        for table in refs {
            if table.derived || table.span == (0, 0) || self.is_cte(table.name) || is_system_relation(table.name) {
                continue;
            }
            // `schema.table` only: a name with three parts names a database as well.
            // The tokens are in text order: the name's own are found by bisection, not by a scan.
            let tokens = self.source.tokens;
            let first = tokens.partition_point(|token| token.start < table.span.0);
            let dots = tokens[first..]
                .iter()
                .take_while(|token| token.end <= table.span.1)
                .filter(|token| token.kind == Tok::Dot)
                .count();
            if dots > 1 {
                continue;
            }
            // `SELECT ... INTO name` makes a table; a `#name` is a temporary table of SQL Server.
            let before = first.checked_sub(1);
            if before.is_some_and(|index| self.source.is_keyword(index, "INTO")) && !insert {
                continue;
            }
            if self.source.text[table.span.0..table.span.1].starts_with('#') {
                continue;
            }
            let written = table.name;
            let quoted = self.quoted_at(table.span.1);
            let found = match table.namespace {
                Some(namespace) => {
                    let mut known = false;
                    self.catalog.namespaces(&mut |candidate| known |= candidate.eq_ignore_ascii_case(namespace));
                    if !known || !self.catalog.relations_loaded(Some(namespace)) {
                        continue;
                    }
                    let mut exists = false;
                    self.catalog.relations(&mut |relation| {
                        exists |= relation.namespace.is_some_and(|own| own.eq_ignore_ascii_case(namespace))
                            && self.same(relation.name, written, quoted);
                    });
                    exists
                }
                None => {
                    if self.script.changes_schema || !self.catalog.relations_loaded(None) {
                        continue;
                    }
                    let mut exists = false;
                    self.catalog
                        .relations(&mut |relation| exists |= self.same(relation.name, written, quoted));
                    exists
                }
            };
            if !found {
                self.out.push(Diagnosis {
                    range: table.span.0..table.span.1,
                    problem: Problem::UnknownTable { name: written.to_owned() },
                });
            }
        }
    }

    // ---- columns -------------------------------------------------------------------------------

    /// Whether `table` can be asked for its columns at all.
    fn checkable(&self, table: &TableRef<'a>) -> bool {
        !table.derived && !self.is_cte(table.name) && !self.script.changes_schema
    }

    /// `qualifier.column` where the qualifier is a table or alias of the statement.
    fn qualified_columns(&mut self) {
        let source = self.source;
        for index in 0..source.tokens.len() {
            if source.kind(index + 1) != Some(Tok::Dot)
                || !matches!(source.kind(index), Some(Tok::Word | Tok::Quoted))
                || !matches!(source.kind(index + 2), Some(Tok::Word | Tok::Quoted))
                || source.kind(index + 3).is_some_and(|kind| matches!(kind, Tok::Dot | Tok::Open))
                || (index > 0 && source.kind(index - 1) == Some(Tok::Dot))
            {
                continue;
            }
            let (Some(qualifier), Some(column)) = (source.ident(index), source.ident(index + 2)) else {
                continue;
            };
            let scope = self.scope(index);
            let mut matching = scope.iter().filter(|table| table.answers_to(qualifier));
            let (Some(table), None) = (matching.next().copied(), matching.next()) else {
                continue;
            };
            if !self.checkable(&table) || is_system_column(column) {
                continue;
            }
            let quoted = self.quoted_at(source.tokens[index + 2].end);
            self.check_column(&table, column, quoted, source.tokens[index + 2].start..source.tokens[index + 2].end);
        }
    }

    /// Reports `column` when `table`'s cached columns do not have it.
    fn check_column(&mut self, table: &TableRef<'a>, column: &str, quoted: bool, range: Range<usize>) {
        let Some(columns) = self.columns_of(table) else { return };
        if !columns.iter().any(|known| self.same(known, column, quoted)) {
            self.out.push(Diagnosis {
                range,
                problem: Problem::UnknownColumn { column: column.to_owned(), table: table.name.to_owned() },
            });
        }
    }

    /// A column no table in `scope` has, where `scope` is every table that could stand for it.
    fn check_plain(&mut self, scope: &[TableRef<'a>], index: usize) {
        let source = self.source;
        let token = source.tokens[index];
        let Some(column) = source.ident(index) else { return };
        // SQLite reads an unknown "name" as a string.
        if token.kind == Tok::Quoted && self.flavor() == SqlFlavor::Sqlite && source.text[token.start..].starts_with('"') {
            return;
        }
        if token.kind == Tok::Word
            && (is_keyword(column, self.flavor()) || is_niladic(column) || is_system_column(column))
        {
            return;
        }
        if scope.is_empty()
            || self.aliases.iter().any(|alias| alias.eq_ignore_ascii_case(column))
            || scope.iter().any(|table| !self.checkable(table))
        {
            return;
        }
        let quoted = token.kind == Tok::Quoted;
        let mut tables = Vec::new();
        for table in scope {
            let Some(columns) = self.columns_of(table) else { return };
            if columns.iter().any(|known| self.same(known, column, quoted)) {
                return;
            }
            tables.push(table.name);
        }
        tables.dedup();
        self.out.push(Diagnosis {
            range: token.start..token.end,
            problem: Problem::UnknownColumn { column: column.to_owned(), table: tables.join(", ") },
        });
    }

    /// Select items that are a column alone, a column before a comparison in a condition, the left side of a `SET`.
    fn plain_columns(&mut self, lead: Option<&str>) {
        let source = self.source;
        let count = source.tokens.len();
        // The scopes are only read here, so they are taken out of `self` (`check_plain` borrows it mutably).
        let (scopes, owner) = (std::mem::take(&mut self.scopes), std::mem::take(&mut self.owner));
        for own in 0..self.blocks.len() {
            let range = self.blocks[own].0.clone();
            let scope = &scopes[own];
            let mut depth = 0usize;
            let mut clause = "";
            for index in range.clone() {
                // Tokens of a nested block belong to that block.
                if owner[index] != own {
                    continue;
                }
                match source.kind(index) {
                    Some(Tok::Open) => depth += 1,
                    Some(Tok::Close) => depth = depth.saturating_sub(1),
                    Some(Tok::Word) if depth == 0 => {
                        let word = source.word(index).unwrap_or_default().to_ascii_uppercase();
                        match word.as_str() {
                            "SELECT" => clause = "select",
                            "FROM" | "JOIN" | "GROUP" | "ORDER" | "HAVING" | "LIMIT" | "UNION" | "RETURNING" | "WINDOW" => clause = "other",
                            "WHERE" | "ON" => clause = "where",
                            "SET" if lead == Some("UPDATE") => clause = "set",
                            _ => {}
                        }
                    }
                    _ => {}
                }
                if !matches!(source.kind(index), Some(Tok::Word | Tok::Quoted)) {
                    continue;
                }
                let next = source.kind(index + 1);
                let previous = index.checked_sub(1);
                let standalone_before = previous.is_none_or(|before| source.kind(before) != Some(Tok::Dot));
                if !standalone_before || next == Some(Tok::Dot) || next == Some(Tok::Open) {
                    continue;
                }
                let before_is = |words: &[&str]| previous.is_some_and(|before| words.iter().any(|word| source.is_keyword(before, word)));
                let after_comma = previous.is_some_and(|before| source.kind(before) == Some(Tok::Comma));
                let candidate = match clause {
                    "select" if depth == 0 => {
                        (before_is(&["SELECT", "DISTINCT"]) || after_comma)
                            && match next {
                                None | Some(Tok::Comma | Tok::Semi | Tok::Close) => true,
                                Some(Tok::Word) => source.is_keyword(index + 1, "FROM") || source.is_keyword(index + 1, "AS"),
                                _ => false,
                            }
                    }
                    "where" => {
                        before_is(&["WHERE", "AND", "OR", "ON"])
                            && match next {
                                Some(Tok::Op) => {
                                    let op = &source.text[source.tokens[index + 1].start..source.tokens[index + 1].end];
                                    matches!(op, "=" | "<" | ">" | "!")
                                }
                                Some(Tok::Word) => ["IN", "LIKE", "ILIKE", "IS", "BETWEEN"].iter().any(|word| source.is_keyword(index + 1, word)),
                                _ => false,
                            }
                    }
                    "set" if depth == 0 => {
                        (before_is(&["SET"]) || after_comma)
                            && next == Some(Tok::Op)
                            && &source.text[source.tokens[index + 1].start..source.tokens[index + 1].end] == "="
                    }
                    _ => false,
                };
                if candidate && index < count {
                    self.check_plain(scope, index);
                }
            }
        }
        (self.scopes, self.owner) = (scopes, owner);
    }

    /// The table of `INSERT INTO [schema.]table`.
    fn insert_target(&self) -> Option<TableRef<'a>> {
        let source = self.source;
        let into = (0..source.tokens.len()).find(|&index| source.is_keyword(index, "INTO"))?;
        let mut last = into + 1;
        let mut parts = vec![source.ident(last)?];
        while source.kind(last + 1) == Some(Tok::Dot) {
            parts.push(source.ident(last + 2)?);
            last += 2;
        }
        // `database.schema.table` names a database as well: not read.
        if parts.len() > 2 {
            return None;
        }
        let name = parts.pop()?;
        Some(TableRef {
            namespace: parts.pop(),
            name,
            alias: None,
            derived: false,
            span: (source.tokens[into + 1].start, source.tokens[last].end),
        })
    }

    /// `INSERT INTO table (a, b)`: each name against the table.
    fn insert_columns(&mut self) {
        let source = self.source;
        let Some(table) = self.insert_target() else { return };
        // The column list is the parenthesis right after the name (`VALUES (...)` is not one).
        let Some(open) = (0..source.tokens.len())
            .find(|&index| source.tokens[index].start >= table.span.1)
            .filter(|&index| source.kind(index) == Some(Tok::Open))
        else {
            return;
        };
        if source.starts_subquery(open) || !self.checkable(&table) || self.is_cte(table.name) {
            return;
        }
        let close = source.matching_close(open).min(source.tokens.len());
        for index in open + 1..close {
            let item_start = matches!(source.kind(index - 1), Some(Tok::Open | Tok::Comma));
            let item_end = matches!(source.kind(index + 1), Some(Tok::Comma | Tok::Close));
            if item_start && item_end && matches!(source.kind(index), Some(Tok::Word | Tok::Quoted)) {
                if let Some(column) = source.ident(index) {
                    let quoted = source.kind(index) == Some(Tok::Quoted);
                    self.check_column(&table, column, quoted, source.tokens[index].start..source.tokens[index].end);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::completion::{StaticCatalog, SqlEditor};
    use crate::settings::KeywordCase;

    fn editor(flavor: SqlFlavor) -> SqlEditor<'static> {
        SqlEditor {
            flavor,
            identifier_quote: '"',
            keyword_case: KeywordCase::Upper,
            manual: false,
            fragment_of: None,
            snippets: &[],
        }
    }

    fn shop() -> StaticCatalog {
        let mut catalog = StaticCatalog::default()
            .table("orders", &["id", "customer_id", "status", "total"])
            .table("customers", &["id", "name"])
            .view("recent");
        catalog.default_namespace = Some("public".into());
        catalog.loaded.push("public".into());
        catalog
    }

    fn run(flavor: SqlFlavor, sql: &str, catalog: &StaticCatalog) -> Vec<(String, Problem)> {
        let script = Script::of(sql, flavor);
        diagnose(&editor(flavor), sql, 0..sql.len(), catalog, &script)
            .into_iter()
            .map(|d| (sql[d.range].to_owned(), d.problem))
            .collect()
    }

    fn pg(sql: &str) -> Vec<(String, Problem)> {
        run(SqlFlavor::Postgres, sql, &shop())
    }

    fn unknown_table(name: &str) -> (String, Problem) {
        (name.into(), Problem::UnknownTable { name: name.into() })
    }

    fn unknown_column(written: &str, column: &str, table: &str) -> (String, Problem) {
        (written.into(), Problem::UnknownColumn { column: column.into(), table: table.into() })
    }

    #[test]
    fn an_unknown_table_is_underlined_and_known_ones_are_not() {
        assert_eq!(pg("select * from orders o join custmers c on c.id = o.customer_id"), [unknown_table("custmers")]);
        assert!(pg("select * from orders o join customers c on c.id = o.customer_id").is_empty());
        assert!(pg("select * from RECENT").is_empty(), "a view, in any case");
        assert_eq!(pg("delete from nosuch where id = 1"), [unknown_table("nosuch")]);
        assert_eq!(pg("insert into nosuch (a) values (1)"), [unknown_table("nosuch")]);
    }

    #[test]
    fn nothing_is_reported_while_the_list_of_tables_is_not_loaded() {
        let mut catalog = shop();
        catalog.loaded.clear();
        assert!(run(SqlFlavor::Postgres, "select * from nosuch", &catalog).is_empty());
        assert!(run(SqlFlavor::Postgres, "select * from nosuch", &StaticCatalog::default()).is_empty());
    }

    #[test]
    fn a_cte_a_derived_table_a_function_and_a_temp_table_are_not_unknown_tables() {
        assert!(pg("with recent_orders as (select * from orders) select * from recent_orders r").is_empty());
        assert!(pg("with a as (select 1), b(x) as materialized (select 2) select * from a, b").is_empty());
        assert!(pg("select * from (select id from orders) t where t.id = 1").is_empty());
        assert!(pg("select * from generate_series(1, 3) g").is_empty());
        assert!(pg("select * from unnest(array[1]) as u").is_empty());
        let script = "create temp table scratch as select 1;\nselect * from scratch";
        let at = script.find("select * from scratch").unwrap();
        let found = diagnose(&editor(SqlFlavor::Postgres), script, at..script.len(), &shop(), &Script::of(script, SqlFlavor::Postgres));
        assert!(found.is_empty(), "{found:?}");
        assert!(pg("select * into newtable from orders").is_empty(), "select into makes the table");
        assert!(pg("select * from pg_tables").is_empty() && pg("select * from dual").is_empty(), "system catalogs");
    }

    #[test]
    fn schemas_and_databases_that_are_not_loaded_are_skipped_loaded_ones_are_checked() {
        let mut catalog = shop().in_schema("sales", "invoices", &["id", "amount"]);
        catalog.loaded.push("sales".into());
        let run = |sql: &str| run(SqlFlavor::Postgres, sql, &catalog);
        assert!(run("select * from sales.invoices").is_empty());
        assert_eq!(run("select * from sales.nosuch"), [("sales.nosuch".to_owned(), Problem::UnknownTable { name: "nosuch".into() })]);
        assert!(run("select * from archive.old_orders").is_empty(), "no such schema is loaded");
        assert!(run("select * from otherdb.sales.nosuch").is_empty(), "a database, too");
        assert!(run("select * from public.orders").is_empty());
    }

    #[test]
    fn a_script_that_changes_the_schema_silences_the_unqualified_tables() {
        let script = "set search_path to other;\nselect * from nosuch";
        let found = diagnose(&editor(SqlFlavor::Postgres), script, 25..script.len(), &shop(), &Script::of(script, SqlFlavor::Postgres));
        assert!(found.is_empty());
        let script = "use shop;\nselect * from nosuch";
        assert!(Script::of(script, SqlFlavor::Mysql).changes_schema);
    }

    #[test]
    fn a_qualified_column_the_table_does_not_have_is_underlined() {
        assert_eq!(pg("select o.totl from orders o"), [unknown_column("totl", "totl", "orders")]);
        assert_eq!(pg("select orders.nme, c.name from orders join customers c on c.id = orders.customer_id"), [unknown_column("nme", "nme", "orders")]);
        assert!(pg("select o.total, o.ID from orders o").is_empty(), "case is read loosely");
        assert!(pg("select o.ctid, o.xmin from orders o").is_empty(), "system columns");
        assert!(pg("select t.whatever from (select 1 as whatever) t").is_empty(), "a derived table");
        assert!(pg("with t as (select 1 as x) select t.y from t").is_empty(), "a cte");
        assert!(pg("select x.a from unknown_alias x").iter().all(|(_, p)| matches!(p, Problem::UnknownTable { .. })));
        assert!(pg("select z.a from orders o").is_empty(), "a qualifier that is no table of the statement");
        assert!(pg("select o.payload.field from orders o").is_empty(), "a longer path");
    }

    #[test]
    fn quoted_names_follow_the_case_rules_of_the_dialect() {
        assert_eq!(pg("select o.\"Total\" from orders o"), [unknown_column("\"Total\"", "Total", "orders")]);
        assert!(pg("select o.Total from orders o").is_empty(), "unquoted names fold");
        assert!(run(SqlFlavor::Mysql, "select o.`Total` from orders o", &shop()).is_empty(), "MySQL reads names loosely");
        assert!(run(SqlFlavor::Sqlite, "select o.\"TOTAL\" from orders o", &shop()).is_empty());
    }

    #[test]
    fn a_plain_select_item_or_comparison_with_no_such_column_is_underlined() {
        assert_eq!(pg("select id, nme from customers"), [unknown_column("nme", "nme", "customers")]);
        assert_eq!(pg("select * from orders where statuz = 'x' and total > 1"), [unknown_column("statuz", "statuz", "orders")]);
        assert_eq!(pg("select 1 from orders o join customers c on o.customer_id = c.id where bogus is null"), [unknown_column("bogus", "bogus", "orders, customers")]);
        assert_eq!(pg("update orders set totl = 1, status = 'x' where id = 1"), [unknown_column("totl", "totl", "orders")]);
    }

    #[test]
    fn what_could_be_a_function_an_alias_a_keyword_or_a_literal_is_left_alone() {
        for sql in [
            "select count(*), now(), current_date, null, true from orders",
            "select id as key_id, total from orders where key_id = 1",
            "select total t from orders where t > 1",
            "select id from orders where status = 'a' and total > 1 order by missing_alias",
            "select distinct on (id) id from orders",
            "select extract(year from created) from orders",
            "select o.id, (select max(x) from orders i where i.id = o.id) from orders o",
            "select id from orders where exists (select 1 from customers where customers.id = orders.customer_id)",
            "select cast(total as numeric) from orders",
            "select * from orders where total::int = 1",
            "select id, \"weird name\" from orders",
        ] {
            let found = pg(sql);
            assert!(
                found.iter().all(|(_, p)| !matches!(p, Problem::UnknownTable { .. })) && found.len() <= usize::from(sql.contains("weird")),
                "{sql}: {found:?}"
            );
        }
    }

    #[test]
    fn a_column_of_an_outer_query_is_not_unknown_in_a_correlated_subquery() {
        assert!(pg("select (select count(*) from customers where name = o.status) from orders o").is_empty());
        assert!(pg("select id from customers c where exists (select 1 from orders where total > 1 and customer_id = c.id)").is_empty());
        assert!(pg("select id from customers where id in (select customer_id from orders where status = 'x')").is_empty());
    }

    #[test]
    fn columns_are_skipped_when_a_table_of_the_scope_has_none_cached() {
        let mut catalog = StaticCatalog::default().table("orders", &["id"]);
        catalog.relations.push((None, "ghost".into(), false));
        catalog.default_namespace = Some("public".into());
        catalog.loaded.push("public".into());
        assert!(run(SqlFlavor::Postgres, "select nope from orders o join ghost g on g.id = o.id", &catalog).is_empty());
        assert!(run(SqlFlavor::Postgres, "select o.nope from orders o join ghost g on g.id = o.id", &catalog).len() == 1);
        assert!(run(SqlFlavor::Postgres, "select g.nope from ghost g", &catalog).is_empty(), "columns of ghost are not cached");
    }

    #[test]
    fn an_insert_column_list_is_checked_against_its_table() {
        assert_eq!(pg("insert into customers (id, nme) values (1, 'a')"), [unknown_column("nme", "nme", "customers")]);
        assert!(pg("insert into customers (id, name) values (1, 'a')").is_empty());
        assert!(pg("insert into customers (id) select id from orders").is_empty());
        assert!(pg("insert into customers values (default, now())").is_empty(), "VALUES is not a column list");
        assert!(pg("insert into customers (id, name) values (default, upper('a'))").is_empty());
    }

    #[test]
    fn only_queries_and_dml_are_read_and_a_double_quoted_sqlite_name_may_be_a_string() {
        assert!(pg("create table nosuch (a int)").is_empty());
        assert!(pg("drop table nosuch").is_empty());
        assert!(pg("show nosuch").is_empty());
        assert!(run(SqlFlavor::Sqlite, "select * from orders where \"open\" = status", &shop()).is_empty());
        assert_eq!(run(SqlFlavor::Postgres, "select * from orders where \"open\" = status", &shop()).len(), 1);
    }

    /// A script pasted without `;` is one statement: 2000 lines, a subquery each.
    fn long_statement(lines: usize, last: &str) -> String {
        let mut sql = String::from("select o.id,\n");
        for line in 0..lines - 1 {
            sql += &format!("(select max(x.total) from orders x where x.id = o.id and status = 'a') as m{line},\n");
        }
        sql + last + "\nfrom orders o"
    }

    #[test]
    fn a_two_thousand_line_statement_is_checked_in_linear_time() {
        let sql = long_statement(2000, "(select max(y.nope) from nosuch y) as last");
        let started = std::time::Instant::now();
        let found = pg(&sql);
        let took = started.elapsed();
        assert_eq!(found, [unknown_table("nosuch")]);
        // The scans per token that were quadratic took 1.7 s here (debug build); linear takes 70 ms.
        assert!(took < std::time::Duration::from_millis(500), "took {took:?}");
    }

    #[test]
    fn a_statement_of_more_tokens_than_the_cap_is_not_checked() {
        let sql = long_statement(1000, "(select max(y.nope) from nosuch y) as last");
        assert!(!pg(&sql).is_empty(), "under the cap it is checked");
        let sql = long_statement(MAX_TOKENS / 10, "(select max(y.nope) from nosuch y) as last");
        assert!(pg(&sql).is_empty(), "over the cap it is left alone");
    }

    #[test]
    fn every_diagnosis_points_at_the_name_in_the_text() {
        let sql = "select o.totl, id from orders o, nosuch n where bogus = 1";
        let script = Script::of(sql, SqlFlavor::Postgres);
        for diagnosis in diagnose(&editor(SqlFlavor::Postgres), sql, 0..sql.len(), &shop(), &script) {
            let name = &sql[diagnosis.range.clone()];
            match &diagnosis.problem {
                Problem::UnknownTable { name: written } => assert_eq!(name, written),
                Problem::UnknownColumn { column, .. } => assert_eq!(name, column),
            }
        }
    }
}
