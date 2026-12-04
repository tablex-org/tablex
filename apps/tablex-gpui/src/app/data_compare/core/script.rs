//! The script that makes the target like the source: a `DELETE` for a row only the target has, an `UPDATE` of the columns that
//! differ for a row both have, an `INSERT` (batched) for a row only the source has.
//!
//! **Order.** Every `DELETE` comes first, then every `UPDATE`, then every `INSERT`, whatever order the rows arrive in: a row that is
//! inserted may take a unique value a row that is deleted or updated has now (an e-mail that moves from one key to another, `a` and `A`
//! under a case-insensitive collation), and only that order frees it first. The sections are kept apart as the rows arrive (in memory,
//! and in files of a [`Spill`] folder once a section is big) and joined at the end, so a script of millions of rows is made in one pass.
//!
//! Literals are written by `sql_literal`, the writer of Copy as SQL and of the data transfer, in the dialect of the target: the text
//! of a cell as the grid shows it goes back as the value it was. A boolean is written as the target's boolean takes it (`TRUE` for
//! PostgreSQL, `1` for a number column). A generated column is compared but never written; an identity column is written through
//! `SET IDENTITY_INSERT` (SQL Server) or `OVERRIDING SYSTEM VALUE` (PostgreSQL) and never updated.
//!
//! A statement says how many rows it must change (a `DELETE` or an `UPDATE` one, an `INSERT` as many as it has): the apply counts what
//! the server says it changed and tells when it was fewer.

use std::io::{BufReader, BufWriter, Read, Write};

use super::super::super::results::copy::{sql_literal, SqlTarget};
use super::spill::Spill;
use super::{BoolStyle, DiffRow, Plan, Status};
use crate::connections::ConnectionKind;

/// Rows of one `INSERT`.
pub(in crate::app) const INSERT_BATCH: usize = 500;
/// Bytes of statements a section keeps in memory before it goes to a file (when it may).
const SECTION_MEMORY: usize = 32 * 1024 * 1024;

/// What the script is for.
#[derive(Debug, Clone)]
pub(in crate::app) struct ScriptTarget {
    pub(in crate::app) sql: SqlTarget,
    /// The target table as the statements name it, quoted and qualified.
    pub(in crate::app) table: String,
    pub(in crate::app) kind: ConnectionKind,
}

impl ScriptTarget {
    /// A column that takes a value only when asked to: `IDENTITY_INSERT` on SQL Server, `OVERRIDING SYSTEM VALUE` on PostgreSQL.
    fn identity_written(&self) -> bool {
        matches!(self.kind, ConnectionKind::Mssql | ConnectionKind::Postgres)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) struct ScriptOptions {
    /// An `UPDATE` also requires the target's old values, so a row someone changed since the compare is left alone.
    pub(in crate::app) guard_updates: bool,
}

/// One statement of the script, without its `;`, and how many rows it must change (`0`: no count to hold it to).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct Statement {
    pub(in crate::app) sql: String,
    pub(in crate::app) rows: u64,
}

/// What a script holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::app) struct ScriptCounts {
    pub(in crate::app) deletes: u64,
    pub(in crate::app) updates: u64,
    pub(in crate::app) inserts: u64,
    /// Statements written (an `INSERT` of many rows is one).
    pub(in crate::app) statements: u64,
    /// Rows that could not become a statement, and why (the first few).
    pub(in crate::app) skipped: u64,
    pub(in crate::app) reasons: Vec<String>,
    /// An `INSERT` writes an identity column of PostgreSQL: its sequence is not advanced by it.
    pub(in crate::app) overrides_identity: bool,
}

/// The statements of one kind, in the order they arrived: in memory, and in a file once there are many.
#[derive(Default)]
struct Section {
    memory: Vec<Statement>,
    bytes: usize,
    file: Option<(BufWriter<std::fs::File>, String)>,
}

impl Section {
    fn push(&mut self, statement: Statement, spill: Option<&Spill>, name: &str, limit: usize) -> std::io::Result<()> {
        self.bytes += statement.sql.len();
        self.memory.push(statement);
        match spill {
            Some(spill) if self.bytes > limit => self.flush(spill, name),
            _ => Ok(()),
        }
    }

    /// Moves what is in memory to the section's file.
    fn flush(&mut self, spill: &Spill, name: &str) -> std::io::Result<()> {
        if self.file.is_none() {
            self.file = Some((BufWriter::new(spill.create_file(name)?), name.to_owned()));
        }
        let Some((writer, _)) = self.file.as_mut() else { return Ok(()) };
        for statement in self.memory.drain(..) {
            writer.write_all(&(statement.sql.len() as u64).to_le_bytes())?;
            writer.write_all(&statement.rows.to_le_bytes())?;
            writer.write_all(statement.sql.as_bytes())?;
        }
        self.bytes = 0;
        Ok(())
    }

    fn drain(mut self, spill: Option<&Spill>, emit: &mut dyn FnMut(&Statement) -> std::io::Result<()>) -> std::io::Result<()> {
        if let (Some((_, name)), Some(spill)) = (self.file.as_ref(), spill) {
            let name = name.clone();
            self.flush(spill, &name)?;
            if let Some((mut writer, _)) = self.file.take() {
                writer.flush()?;
            }
            let mut reader = BufReader::new(std::fs::File::open(spill.path(&name))?);
            loop {
                let mut head = [0u8; 16];
                match reader.read_exact(&mut head) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
                    Err(error) => return Err(error),
                }
                let length = u64::from_le_bytes(head[..8].try_into().unwrap_or([0; 8])) as usize;
                let rows = u64::from_le_bytes(head[8..].try_into().unwrap_or([0; 8]));
                let mut sql = vec![0u8; length];
                reader.read_exact(&mut sql)?;
                emit(&Statement { sql: String::from_utf8_lossy(&sql).into_owned(), rows })?;
            }
        }
        for statement in &self.memory {
            emit(statement)?;
        }
        Ok(())
    }
}

pub(in crate::app) struct ScriptWriter<'a> {
    plan: &'a Plan,
    target: &'a ScriptTarget,
    options: ScriptOptions,
    spill: Option<&'a Spill>,
    /// Bytes of statements a section keeps in memory before it goes to a file.
    memory_limit: usize,
    deletes: Section,
    updates: Section,
    inserts: Section,
    /// The `VALUES` tuples of the `INSERT` being built.
    tuples: Vec<String>,
    /// The quoted names of the written columns, in plan order (what an `INSERT` lists).
    insert_columns: String,
    pub(in crate::app) counts: ScriptCounts,
}

fn quoted(target: &ScriptTarget, name: &str) -> Result<String, String> {
    target.sql.quote(name)
}

/// The boolean a text says (`1`, `t`, `true` …), if it says one.
fn truth(text: &str) -> Option<bool> {
    match text {
        "1" => Some(true),
        "0" => Some(false),
        _ if text.eq_ignore_ascii_case("true") || text.eq_ignore_ascii_case("t") => Some(true),
        _ if text.eq_ignore_ascii_case("false") || text.eq_ignore_ascii_case("f") => Some(false),
        _ => None,
    }
}

impl<'a> ScriptWriter<'a> {
    /// `spill`: where a section too big for memory goes (a script made from the rows a tab keeps needs none).
    pub(in crate::app) fn new(plan: &'a Plan, target: &'a ScriptTarget, options: ScriptOptions, spill: Option<&'a Spill>) -> Result<Self, String> {
        let names: Result<Vec<String>, String> = plan.columns.iter().filter(|column| column.writable).map(|column| quoted(target, &column.name)).collect();
        Ok(Self {
            plan,
            target,
            options,
            spill,
            memory_limit: SECTION_MEMORY,
            deletes: Section::default(),
            updates: Section::default(),
            inserts: Section::default(),
            tuples: Vec::new(),
            insert_columns: names?.join(", "),
            counts: ScriptCounts::default(),
        })
    }

    /// How many bytes of statements a section keeps in memory before it goes to a file (a script of many tables makes a writer for
    /// each, and shares its memory out among them).
    pub(in crate::app) fn with_section_memory(mut self, bytes: usize) -> Self {
        self.memory_limit = bytes;
        self
    }

    fn literal(&self, at: usize, value: &Option<String>) -> Result<String, String> {
        let column = &self.plan.columns[at];
        if let (Some(text), true) = (value.as_deref(), column.boolean != BoolStyle::No) {
            if let Some(truth) = truth(text) {
                // A number column takes `true` only as 1; a PostgreSQL boolean takes 1 only as `TRUE`.
                return Ok(match (column.boolean, truth) {
                    (BoolStyle::Word, true) => "TRUE",
                    (BoolStyle::Word, false) => "FALSE",
                    (_, true) => "1",
                    (_, false) => "0",
                }
                .to_owned());
            }
        }
        sql_literal(value.as_deref(), &column.target_type, self.target.sql)
    }

    /// `"k" = 1 AND "j" = 'x'` of the key of `cells`.
    fn key_condition(&self, cells: &[Option<String>]) -> Result<String, String> {
        let mut terms = Vec::with_capacity(self.plan.key.len());
        for &at in &self.plan.key {
            let name = quoted(self.target, &self.plan.columns[at].name)?;
            terms.push(format!("{name} = {}", self.literal(at, &cells[at])?));
        }
        Ok(terms.join(" AND "))
    }

    fn skip(&mut self, reason: String) {
        self.counts.skipped += 1;
        if self.counts.reasons.len() < 5 && !self.counts.reasons.contains(&reason) {
            self.counts.reasons.push(reason);
        }
    }

    fn flush_inserts(&mut self) -> std::io::Result<()> {
        if self.tuples.is_empty() {
            return Ok(());
        }
        let rows = self.tuples.len() as u64;
        let identity = self.target.identity_written() && self.plan.columns.iter().any(|column| column.writable && column.identity);
        let postgres = self.target.kind == ConnectionKind::Postgres;
        let overriding = if identity && postgres { " OVERRIDING SYSTEM VALUE" } else { "" };
        let sql = format!("INSERT INTO {} ({}){overriding} VALUES\n  {}", self.target.table, self.insert_columns, self.tuples.join(",\n  "));
        self.tuples.clear();
        let (spill, limit) = (self.spill, self.memory_limit);
        let plain = |sql: String, rows: u64| Statement { sql, rows };
        // Only one table of a session can have `IDENTITY_INSERT` on, and it is off again before anything else runs: on for each INSERT.
        if identity && !postgres {
            self.inserts.push(plain(format!("SET IDENTITY_INSERT {} ON", self.target.table), 0), spill, "inserts", limit)?;
            self.inserts.push(plain(sql, rows), spill, "inserts", limit)?;
            self.counts.statements += 1;
            return self.inserts.push(plain(format!("SET IDENTITY_INSERT {} OFF", self.target.table), 0), spill, "inserts", limit);
        }
        if identity {
            self.counts.overrides_identity = true;
        }
        self.counts.statements += 1;
        self.inserts.push(plain(sql, rows), spill, "inserts", limit)
    }

    /// The statement of one row. A row that cannot be written is counted as skipped, not an error: an error is the output failing.
    pub(in crate::app) fn add(&mut self, row: &DiffRow) -> std::io::Result<()> {
        let (spill, limit) = (self.spill, self.memory_limit);
        match row.status {
            Status::OnlyTarget => {
                let Some(cells) = &row.target else { return Ok(()) };
                match self.key_condition(cells) {
                    Ok(condition) => {
                        self.counts.deletes += 1;
                        self.counts.statements += 1;
                        // ClickHouse changes rows with a mutation (a lightweight `DELETE FROM` needs settings of its own).
                        let sql = if self.target.kind == ConnectionKind::Clickhouse { format!("ALTER TABLE {} DELETE WHERE {condition}", self.target.table) } else { format!("DELETE FROM {} WHERE {condition}", self.target.table) };
                        self.deletes.push(Statement { sql, rows: 1 }, spill, "deletes", limit)?;
                    }
                    Err(reason) => self.skip(reason),
                }
            }
            Status::Different => {
                let (Some(source), Some(target)) = (&row.source, &row.target) else { return Ok(()) };
                let built = (|| -> Result<Option<String>, String> {
                    let mut sets = Vec::new();
                    let mut guards = Vec::new();
                    for &at in &row.changed {
                        let at = at as usize;
                        let column = &self.plan.columns[at];
                        // A key is the row's identity; a generated column is not written; an identity column cannot be updated.
                        if !column.writable || self.plan.key.contains(&at) || (column.identity && self.target.identity_written()) {
                            continue;
                        }
                        let name = quoted(self.target, &column.name)?;
                        sets.push(format!("{name} = {}", self.literal(at, &source[at])?));
                        // A value that cannot be asked back through a literal (a float, a JSON) is not part of the guard: it would
                        // never match, or not compare at all.
                        if self.options.guard_updates && column.guard {
                            guards.push(match &target[at] {
                                None => format!("{name} IS NULL"),
                                old => format!("{name} = {}", self.literal(at, old)?),
                            });
                        }
                    }
                    if sets.is_empty() {
                        return Ok(None);
                    }
                    let mut condition = self.key_condition(target)?;
                    for guard in guards {
                        condition.push_str(" AND ");
                        condition.push_str(&guard);
                    }
                    Ok(Some(if self.target.kind == ConnectionKind::Clickhouse {
                        format!("ALTER TABLE {} UPDATE {} WHERE {condition}", self.target.table, sets.join(", "))
                    } else {
                        format!("UPDATE {} SET {} WHERE {condition}", self.target.table, sets.join(", "))
                    }))
                })();
                match built {
                    Ok(Some(sql)) => {
                        self.counts.updates += 1;
                        self.counts.statements += 1;
                        self.updates.push(Statement { sql, rows: 1 }, spill, "updates", limit)?;
                    }
                    Ok(None) => self.skip(t!("data_compare.skip_generated").into_owned()),
                    Err(reason) => self.skip(reason),
                }
            }
            Status::OnlySource => {
                let Some(cells) = &row.source else { return Ok(()) };
                let tuple = self
                    .plan
                    .columns
                    .iter()
                    .enumerate()
                    .filter(|(_, column)| column.writable)
                    .map(|(at, _)| self.literal(at, &cells[at]))
                    .collect::<Result<Vec<_>, _>>();
                match tuple {
                    Ok(literals) => {
                        self.counts.inserts += 1;
                        self.tuples.push(format!("({})", literals.join(", ")));
                        if self.tuples.len() >= INSERT_BATCH {
                            self.flush_inserts()?;
                        }
                    }
                    Err(reason) => self.skip(reason),
                }
            }
        }
        Ok(())
    }

    /// Hands every statement to `emit`, the deletes first, then the updates, then the inserts, and gives back what the script holds.
    pub(in crate::app) fn finish(mut self, emit: &mut dyn FnMut(&Statement) -> std::io::Result<()>) -> std::io::Result<ScriptCounts> {
        self.flush_inserts()?;
        let spill = self.spill;
        self.deletes.drain(spill, emit)?;
        self.updates.drain(spill, emit)?;
        self.inserts.drain(spill, emit)?;
        Ok(self.counts)
    }
}

/// What a finished writer holds, for a caller that writes the sections in an order of its own (a script of many tables: every table's
/// deletes, then every table's updates, then every table's inserts).
pub(in crate::app) struct Parts {
    deletes: Section,
    updates: Section,
    inserts: Section,
    pub(in crate::app) counts: ScriptCounts,
}

impl Parts {
    pub(in crate::app) fn write_deletes(&mut self, spill: &Spill, emit: &mut dyn FnMut(&Statement) -> std::io::Result<()>) -> std::io::Result<()> {
        std::mem::take(&mut self.deletes).drain(Some(spill), emit)
    }

    pub(in crate::app) fn write_updates(&mut self, spill: &Spill, emit: &mut dyn FnMut(&Statement) -> std::io::Result<()>) -> std::io::Result<()> {
        std::mem::take(&mut self.updates).drain(Some(spill), emit)
    }

    pub(in crate::app) fn write_inserts(&mut self, spill: &Spill, emit: &mut dyn FnMut(&Statement) -> std::io::Result<()>) -> std::io::Result<()> {
        std::mem::take(&mut self.inserts).drain(Some(spill), emit)
    }
}

impl ScriptWriter<'_> {
    /// The sections as they are, to write later (the writer's `spill` must outlive them).
    pub(in crate::app) fn into_parts(mut self) -> std::io::Result<Parts> {
        self.flush_inserts()?;
        Ok(Parts { deletes: self.deletes, updates: self.updates, inserts: self.inserts, counts: self.counts })
    }
}

/// The statements of `rows` (deletes, updates, inserts), and what they hold.
pub(in crate::app) fn script_statements<'a>(plan: &Plan, target: &ScriptTarget, options: ScriptOptions, rows: impl Iterator<Item = &'a DiffRow>) -> Result<(Vec<Statement>, ScriptCounts), String> {
    let mut writer = ScriptWriter::new(plan, target, options, None)?;
    for row in rows {
        writer.add(row).map_err(|error| error.to_string())?;
    }
    let mut statements = Vec::new();
    let counts = writer
        .finish(&mut |statement| {
            statements.push(statement.clone());
            Ok(())
        })
        .map_err(|error| error.to_string())?;
    Ok((statements, counts))
}

/// A script as text: a `;` and a line end after each statement.
pub(in crate::app) fn text_of(statements: &[Statement]) -> String {
    let mut text = String::with_capacity(statements.iter().map(|statement| statement.sql.len() + 2).sum());
    for statement in statements {
        text.push_str(&statement.sql);
        text.push_str(";\n");
    }
    text
}

#[cfg(test)]
/// The script of `rows` as text, for the tests, with what it holds.
pub(in crate::app) fn script_text<'a>(plan: &Plan, target: &ScriptTarget, options: ScriptOptions, rows: impl Iterator<Item = &'a DiffRow>) -> Result<(String, ScriptCounts), String> {
    let (statements, counts) = script_statements(plan, target, options, rows)?;
    Ok((text_of(&statements), counts))
}
