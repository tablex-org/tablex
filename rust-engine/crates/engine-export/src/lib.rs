#[cfg(feature = "parquet")]
mod parquet_sink;

use serde::Serialize;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    Csv,
    Json,
    Xlsx,
    SqlInsert,
    /// `<rows><row><column>value</column>…</row></rows>`, see [`xml_name`].
    Xml,
    /// Typed columns (see [`ParquetType`]); needs the `parquet` feature.
    Parquet,
}

/// The type a column of a Parquet file has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParquetType {
    Bool,
    Int64,
    Float64,
    /// An exact decimal (`precision` at most 38): a value with more fraction digits than `scale` is an error, never rounded.
    Decimal { precision: u8, scale: i8 },
    Date,
    /// Microseconds since the epoch; a text with no offset is read as UTC. `utc`: the column is an instant (`timestamptz`).
    Timestamp { utc: bool },
    /// Bytes: `0x` and hex digits, or the text itself.
    Binary,
    /// Also JSON and everything the other types cannot hold exactly.
    Text,
}

/// How the pages of a Parquet file are compressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ParquetCompression {
    #[default]
    Snappy,
    None,
}

impl ExportFormat {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "csv" => Ok(Self::Csv),
            "json" => Ok(Self::Json),
            "xlsx" => Ok(Self::Xlsx),
            "sql_insert" => Ok(Self::SqlInsert),
            "xml" => Ok(Self::Xml),
            "parquet" => Ok(Self::Parquet),
            other => Err(format!("unsupported export format: {other}")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportDialect {
    Mongo,
    Postgres,
}

#[derive(Debug, Serialize)]
pub struct ExportResult {
    pub ok: bool,
    pub rows_exported: usize,
    pub path: String,
}

/// One cell of a row given to [`TableExporter::write_cells`]: typed, so a NULL is not the word `null`, and a text that
/// reads as a number stays a text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportCell<'a> {
    Null,
    Text(&'a str),
    /// The digits of a number (an XLSX cell holds it as a number).
    Number(&'a str),
    Bool(bool),
}

pub struct TableExporter {
    target: ExportTarget,
    format: ExportFormat,
    dialect: ExportDialect,
    table_name: String,
    columns: Vec<String>,
    rows_written: usize,
}

enum ExportTarget {
    Text(BufWriter<File>),
    Xlsx {
        workbook: Box<rust_xlsxwriter::Workbook>,
        path: PathBuf,
    },
    #[cfg(feature = "parquet")]
    Parquet(Box<parquet_sink::ParquetSink>),
}

impl TableExporter {
    pub fn create(
        path: impl AsRef<Path>,
        format: ExportFormat,
        dialect: ExportDialect,
        table_name: String,
        columns: Vec<String>,
    ) -> Result<Self, String> {
        if format == ExportFormat::SqlInsert && dialect == ExportDialect::Mongo {
            return Err("SQL INSERT export is only available for SQL databases".to_string());
        }
        if format == ExportFormat::Parquet {
            let columns = columns.into_iter().map(|name| (name, ParquetType::Text)).collect();
            return Self::create_parquet(path, columns, ParquetCompression::default());
        }
        let target = if format == ExportFormat::Xlsx {
            ExportTarget::Xlsx {
                workbook: Box::new(rust_xlsxwriter::Workbook::new()),
                path: path.as_ref().to_path_buf(),
            }
        } else {
            ExportTarget::Text(BufWriter::new(
                File::create(path.as_ref()).map_err(|error| error.to_string())?,
            ))
        };
        let mut exporter = Self {
            target,
            format,
            dialect,
            table_name,
            columns,
            rows_written: 0,
        };
        exporter.write_header()?;
        Ok(exporter)
    }

    /// A Parquet file whose columns have the given types. Rows are written with [`Self::write_cells`], one at a time; the
    /// writer keeps one batch and one row group of them.
    pub fn create_parquet(
        path: impl AsRef<Path>,
        columns: Vec<(String, ParquetType)>,
        compression: ParquetCompression,
    ) -> Result<Self, String> {
        #[cfg(feature = "parquet")]
        {
            let sink = parquet_sink::ParquetSink::create(path.as_ref(), &columns, compression)?;
            Ok(Self {
                target: ExportTarget::Parquet(Box::new(sink)),
                format: ExportFormat::Parquet,
                dialect: ExportDialect::Postgres,
                table_name: String::new(),
                columns: columns.into_iter().map(|(name, _)| name).collect(),
                rows_written: 0,
            })
        }
        #[cfg(not(feature = "parquet"))]
        {
            let _ = (path, columns, compression);
            Err("this build cannot write Parquet files".to_string())
        }
    }

    pub fn write_rows(&mut self, rows: &[Vec<String>]) -> Result<(), String> {
        for row in rows {
            if matches!(self.format, ExportFormat::Xml | ExportFormat::Parquet) {
                // The word `null` is a NULL here, as in the JSON and SQL writers.
                let cells: Vec<ExportCell<'_>> =
                    row.iter().map(|value| if value == "null" { ExportCell::Null } else { ExportCell::Text(value) }).collect();
                self.write_cells(&cells)?;
                continue;
            }
            match self.format {
                ExportFormat::Csv => self.write_csv_row(row)?,
                ExportFormat::Json => self.write_json_row(row)?,
                ExportFormat::SqlInsert => self.write_sql_row(row)?,
                ExportFormat::Xlsx => self.write_xlsx_row(row)?,
                ExportFormat::Xml | ExportFormat::Parquet => unreachable!("written through write_cells"),
            }
            self.rows_written += 1;
        }
        Ok(())
    }

    /// Writes typed rows. An XLSX sheet gets numbers, booleans and blanks as such, a Parquet file the typed values of its
    /// columns, an XML file `null="true"` for a NULL; the other text formats get the words `null`, `true` and `false` for
    /// NULL and booleans, as [`Self::write_rows`] reads them.
    pub fn write_cells(&mut self, row: &[ExportCell<'_>]) -> Result<(), String> {
        #[cfg(feature = "parquet")]
        if let ExportTarget::Parquet(sink) = &mut self.target {
            sink.write_cells(row)?;
            self.rows_written += 1;
            return Ok(());
        }
        if self.format == ExportFormat::Xml {
            self.write_xml_row(row)?;
            self.rows_written += 1;
            return Ok(());
        }
        if let (ExportFormat::Xlsx, ExportTarget::Xlsx { workbook, .. }) = (self.format, &mut self.target) {
            let worksheet = workbook
                .worksheet_from_index(0)
                .map_err(|error| error.to_string())?;
            let row_index = u32::try_from(self.rows_written + 1)
                .map_err(|_| "an XLSX sheet holds at most 1,048,576 rows".to_string())?;
            for (index, cell) in row.iter().enumerate() {
                let column = u16::try_from(index)
                    .map_err(|_| "an XLSX sheet holds at most 16,384 columns".to_string())?;
                let written = match cell {
                    ExportCell::Null => continue,
                    ExportCell::Text(text) => worksheet.write_string(row_index, column, xlsx_cell_text(text)),
                    ExportCell::Number(digits) => match digits.parse::<f64>() {
                        // A number Excel would round (more than 15 digits) is kept as the text it was read as.
                        Ok(number) if number.is_finite() && digits.trim_start_matches('-').replace('.', "").trim_start_matches('0').len() <= 15 => {
                            worksheet.write_number(row_index, column, number)
                        }
                        _ => worksheet.write_string(row_index, column, *digits),
                    },
                    ExportCell::Bool(value) => worksheet.write_boolean(row_index, column, *value),
                };
                written.map_err(|error| error.to_string())?;
            }
            self.rows_written += 1;
            return Ok(());
        }
        let row: Vec<String> = row
            .iter()
            .map(|cell| match cell {
                ExportCell::Null => "null".to_string(),
                ExportCell::Text(text) | ExportCell::Number(text) => (*text).to_string(),
                ExportCell::Bool(value) => value.to_string(),
            })
            .collect();
        self.write_rows(&[row])
    }

    #[allow(dead_code)]
    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    pub fn finish(mut self) -> Result<usize, String> {
        match self.format {
            ExportFormat::Json => self
                .text_writer()?
                .write_all(b"\n]")
                .map_err(|error| error.to_string())?,
            ExportFormat::SqlInsert if self.rows_written > 0 => self
                .text_writer()?
                .write_all(b";\n")
                .map_err(|error| error.to_string())?,
            ExportFormat::Xml => self
                .text_writer()?
                .write_all(b"</rows>\n")
                .map_err(|error| error.to_string())?,
            _ => {}
        }
        match self.target {
            ExportTarget::Text(mut writer) => writer.flush().map_err(|error| error.to_string())?,
            ExportTarget::Xlsx { mut workbook, path } => {
                workbook.save(path).map_err(|error| error.to_string())?
            }
            #[cfg(feature = "parquet")]
            ExportTarget::Parquet(sink) => sink.finish()?,
        }
        Ok(self.rows_written)
    }

    fn write_header(&mut self) -> Result<(), String> {
        match self.format {
            ExportFormat::Csv => {
                let line = self
                    .columns
                    .iter()
                    .map(|value| csv_cell(value))
                    .collect::<Vec<_>>()
                    .join(",");
                writeln!(self.text_writer()?, "{line}").map_err(|error| error.to_string())
            }
            ExportFormat::Json => self
                .text_writer()?
                .write_all(b"[")
                .map_err(|error| error.to_string()),
            ExportFormat::SqlInsert | ExportFormat::Parquet => Ok(()),
            ExportFormat::Xml => self
                .text_writer()?
                .write_all(b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<rows>\n")
                .map_err(|error| error.to_string()),
            ExportFormat::Xlsx => {
                if let ExportTarget::Xlsx { workbook, .. } = &mut self.target {
                    // One row at a time goes to a temporary file: the sheet is never held (rows are written in order).
                    let worksheet = workbook
                        .add_worksheet_with_constant_memory()
                        .map_err(|error| error.to_string())?;
                    for (index, column) in self.columns.iter().enumerate() {
                        worksheet
                            .write_string(0, index as u16, column)
                            .map_err(|error| error.to_string())?;
                    }
                }
                Ok(())
            }
        }
    }

    fn write_csv_row(&mut self, row: &[String]) -> Result<(), String> {
        let line = row
            .iter()
            .map(|value| csv_cell(value))
            .collect::<Vec<_>>()
            .join(",");
        writeln!(self.text_writer()?, "{line}").map_err(|error| error.to_string())
    }

    fn write_json_row(&mut self, row: &[String]) -> Result<(), String> {
        if self.rows_written > 0 {
            self.text_writer()?
                .write_all(b",")
                .map_err(|error| error.to_string())?;
        }
        self.text_writer()?
            .write_all(b"\n  {")
            .map_err(|error| error.to_string())?;
        let columns = self.columns.clone();
        for (index, column) in columns.iter().enumerate() {
            if index > 0 {
                self.text_writer()?
                    .write_all(b",")
                    .map_err(|error| error.to_string())?;
            }
            let value = row.get(index).map(String::as_str).unwrap_or("");
            write!(
                self.text_writer()?,
                "\n    {}: {}",
                json_string(column),
                json_value(value)
            )
            .map_err(|error| error.to_string())?;
        }
        self.text_writer()?
            .write_all(b"\n  }")
            .map_err(|error| error.to_string())
    }

    fn write_sql_row(&mut self, row: &[String]) -> Result<(), String> {
        if self.rows_written == 0 {
            let table_name = quote_identifier(&self.table_name, self.dialect);
            let column_list = self
                .columns
                .iter()
                .map(|column| quote_identifier(column, self.dialect))
                .collect::<Vec<_>>()
                .join(", ");
            writeln!(
                self.text_writer()?,
                "INSERT INTO {} ({}) VALUES",
                table_name,
                column_list
            )
            .map_err(|error| error.to_string())?;
        } else {
            self.text_writer()?
                .write_all(b",\n")
                .map_err(|error| error.to_string())?;
        }
        let values = self
            .columns
            .iter()
            .enumerate()
            .map(|(index, _)| sql_literal(row.get(index).map(String::as_str).unwrap_or("")))
            .collect::<Vec<_>>()
            .join(", ");
        write!(self.text_writer()?, "  ({values})").map_err(|error| error.to_string())
    }

    fn write_xlsx_row(&mut self, row: &[String]) -> Result<(), String> {
        if let ExportTarget::Xlsx { workbook, .. } = &mut self.target {
            let worksheet = workbook
                .worksheet_from_index(0)
                .map_err(|error| error.to_string())?;
            let row_index = (self.rows_written + 1) as u32;
            for (index, value) in row.iter().enumerate() {
                worksheet
                    .write_string(row_index, index as u16, xlsx_cell_text(value))
                    .map_err(|error| error.to_string())?;
            }
        }
        Ok(())
    }

    fn write_xml_row(&mut self, row: &[ExportCell<'_>]) -> Result<(), String> {
        let mut line = String::from("  <row>\n");
        for (index, name) in self.columns.iter().enumerate() {
            let (element, changed) = xml_name(name);
            line.push_str("    <");
            line.push_str(&element);
            if changed {
                line.push_str(" name=\"");
                push_xml_escaped(&mut line, name, true);
                line.push('"');
            }
            match row.get(index).copied().unwrap_or(ExportCell::Null) {
                ExportCell::Null => line.push_str(" null=\"true\"/>\n"),
                ExportCell::Text(text) | ExportCell::Number(text) => {
                    line.push('>');
                    push_xml_escaped(&mut line, text, false);
                    line.push_str("</");
                    line.push_str(&element);
                    line.push_str(">\n");
                }
                ExportCell::Bool(value) => {
                    line.push_str(if value { ">true</" } else { ">false</" });
                    line.push_str(&element);
                    line.push_str(">\n");
                }
            }
        }
        line.push_str("  </row>\n");
        self.text_writer()?.write_all(line.as_bytes()).map_err(|error| error.to_string())
    }

    fn text_writer(&mut self) -> Result<&mut BufWriter<File>, String> {
        match &mut self.target {
            ExportTarget::Text(writer) => Ok(writer),
            ExportTarget::Xlsx { .. } => Err("text writer requested for XLSX export".to_string()),
            #[cfg(feature = "parquet")]
            ExportTarget::Parquet(_) => Err("text writer requested for Parquet export".to_string()),
        }
    }
}

/// `name` as an XML element name, and whether it had to change: a character a name cannot hold becomes `_`, and a name
/// that cannot start with its first character (a digit, `-`, `.`) or is empty gets a `_` in front. A name that is
/// already valid is returned as it is.
pub fn xml_name(name: &str) -> (String, bool) {
    let start = |c: char| {
        matches!(c, 'A'..='Z' | '_' | 'a'..='z' | '\u{C0}'..='\u{D6}' | '\u{D8}'..='\u{F6}' | '\u{F8}'..='\u{2FF}'
            | '\u{370}'..='\u{37D}' | '\u{37F}'..='\u{1FFF}' | '\u{200C}'..='\u{200D}' | '\u{2070}'..='\u{218F}'
            | '\u{2C00}'..='\u{2FEF}' | '\u{3001}'..='\u{D7FF}' | '\u{F900}'..='\u{FDCF}' | '\u{FDF0}'..='\u{FFFD}'
            | '\u{10000}'..='\u{EFFFF}')
    };
    let part = |c: char| start(c) || matches!(c, '-' | '.' | '0'..='9' | '\u{B7}' | '\u{300}'..='\u{36F}' | '\u{203F}'..='\u{2040}');
    let mut valid = String::with_capacity(name.len() + 1);
    if !name.chars().next().is_some_and(start) {
        valid.push('_');
    }
    valid.extend(name.chars().map(|c| if part(c) { c } else { '_' }));
    let changed = valid != name;
    (valid, changed)
}

/// Appends `text` with what XML cannot hold escaped: `&`, `<`, `>`, a carriage return (so a reader does not fold it into a
/// line feed) and, in an attribute, the quote, tab and line feed. A character XML 1.0 forbids (control characters other
/// than tab, line feed and carriage return, U+FFFE, U+FFFF) becomes U+FFFD.
fn push_xml_escaped(out: &mut String, text: &str, attribute: bool) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\r' => out.push_str("&#13;"),
            '"' if attribute => out.push_str("&quot;"),
            '\t' if attribute => out.push_str("&#9;"),
            '\n' if attribute => out.push_str("&#10;"),
            '\t' | '\n' => out.push(c),
            c if c < ' ' || c == '\u{FFFE}' || c == '\u{FFFF}' => out.push('\u{FFFD}'),
            c => out.push(c),
        }
    }
}

pub fn csv_cell(value: &str) -> String {
    if value.contains(',') || value.contains('"') || value.contains('\n') || value.contains('\r') {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

pub fn json_value(value: &str) -> String {
    if value == "null" || value == "true" || value == "false" {
        return value.to_string();
    }
    if value.parse::<i64>().is_ok() && !has_ambiguous_leading_zero(value) {
        return value.to_string();
    }
    if value.parse::<f64>().is_ok() && !has_ambiguous_leading_zero(value) {
        return value.to_string();
    }
    if (value.starts_with('{') || value.starts_with('['))
        && serde_json::from_str::<serde_json::Value>(value).is_ok()
    {
        return value.to_string();
    }
    json_string(value)
}

pub fn sql_literal(value: &str) -> String {
    if value == "null" {
        return "NULL".to_string();
    }
    if value == "true" || value == "false" {
        return value.to_ascii_uppercase();
    }
    if value.parse::<i64>().is_ok() && !has_ambiguous_leading_zero(value) {
        return value.to_string();
    }
    if value.parse::<f64>().is_ok() && !has_ambiguous_leading_zero(value) {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', "''"))
}

/// The most characters an XLSX cell holds.
pub const XLSX_CELL_MAX_CHARS: usize = 32_767;

/// `text` cut at [`XLSX_CELL_MAX_CHARS`] characters (on a character boundary): the writer refuses a longer string, which would fail the
/// whole export for one long text or JSON cell.
pub fn xlsx_cell_text(text: &str) -> &str {
    // A string of that many bytes or fewer has no more characters.
    if text.len() <= XLSX_CELL_MAX_CHARS {
        return text;
    }
    match text.char_indices().nth(XLSX_CELL_MAX_CHARS) {
        Some((end, _)) => &text[..end],
        None => text,
    }
}

pub fn quote_identifier(value: &str, dialect: ExportDialect) -> String {
    match dialect {
        ExportDialect::Mongo => format!("`{}`", value.replace('`', "``")),
        ExportDialect::Postgres => format!("\"{}\"", value.replace('"', "\"\"")),
    }
}

fn json_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string())
}

fn has_ambiguous_leading_zero(value: &str) -> bool {
    value.len() > 1 && value.starts_with('0') && !value.starts_with("0.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_cell_escapes_quotes_commas_and_newlines() {
        assert_eq!(csv_cell("Ada, \"Countess\""), "\"Ada, \"\"Countess\"\"\"");
        assert_eq!(csv_cell("Line\nBreak"), "\"Line\nBreak\"");
    }

    #[test]
    fn sql_literal_escapes_strings_and_preserves_numbers() {
        assert_eq!(sql_literal("42"), "42");
        assert_eq!(sql_literal("O'Brien"), "'O''Brien'");
        assert_eq!(sql_literal("null"), "NULL");
    }

    #[test]
    fn quote_identifier_quotes_postgres_names() {
        assert_eq!(
            quote_identifier("User \"Name\"", ExportDialect::Postgres),
            "\"User \"\"Name\"\"\""
        );
    }

    #[test]
    fn an_xlsx_cell_is_cut_at_the_limit_on_a_character_boundary() {
        assert_eq!(xlsx_cell_text("short"), "short");
        let long = "x".repeat(XLSX_CELL_MAX_CHARS + 10);
        assert_eq!(xlsx_cell_text(&long).chars().count(), XLSX_CELL_MAX_CHARS);
        // Multi-byte characters: more bytes than characters, never cut in the middle of one.
        let wide = "\u{1ee7}".repeat(XLSX_CELL_MAX_CHARS);
        assert_eq!(xlsx_cell_text(&wide), wide);
        let wider = format!("{wide}\u{1ee7}");
        assert_eq!(xlsx_cell_text(&wider), wide);
    }

    #[test]
    fn a_long_cell_does_not_fail_the_xlsx_export() {
        let path = std::env::temp_dir().join(format!("engine-export-xlsx-long-{}.xlsx", std::process::id()));
        let mut exporter = TableExporter::create(&path, ExportFormat::Xlsx, ExportDialect::Postgres, "t".into(), vec!["doc".into()]).expect("create exporter");
        let long = "y".repeat(XLSX_CELL_MAX_CHARS * 2);
        exporter.write_cells(&[ExportCell::Text(&long)]).expect("a long text cell is cut, not refused");
        exporter.write_rows(&[vec![long]]).expect("so is a long row of text");
        assert_eq!(exporter.finish().expect("finish export"), 2);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn xlsx_export_streams_typed_cells_without_holding_the_sheet() {
        let path = std::env::temp_dir().join(format!("engine-export-xlsx-{}.xlsx", std::process::id()));
        let mut exporter = TableExporter::create(
            &path,
            ExportFormat::Xlsx,
            ExportDialect::Postgres,
            "t".into(),
            vec!["id".into(), "name".into(), "ok".into()],
        )
        .expect("create exporter");
        for id in 0..2000 {
            let number = id.to_string();
            exporter
                .write_cells(&[ExportCell::Number(&number), ExportCell::Text("a, \"b\""), ExportCell::Bool(id % 2 == 0)])
                .expect("write row");
        }
        exporter.write_cells(&[ExportCell::Null, ExportCell::Number("12345678901234567890"), ExportCell::Null]).expect("write row");
        assert_eq!(exporter.finish().expect("finish export"), 2001);
        assert!(std::fs::metadata(&path).expect("the workbook").len() > 1000);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn csv_export_writes_headers_and_escaped_values() {
        let path = std::env::temp_dir().join(format!(
            "tableleaf-export-test-{}.csv",
            std::process::id()
        ));
        let mut exporter = TableExporter::create(
            &path,
            ExportFormat::Csv,
            ExportDialect::Postgres,
            "users".into(),
            vec!["id".into(), "name".into()],
        )
        .expect("create exporter");
        exporter
            .write_rows(&[vec!["1".into(), "Ada, Jr.".into()]])
            .expect("write row");
        assert_eq!(exporter.finish().expect("finish export"), 1);

        let output = std::fs::read_to_string(&path).expect("read export");
        assert_eq!(output, "id,name\n1,\"Ada, Jr.\"\n");
        let _ = std::fs::remove_file(path);
    }

    fn xml_file(columns: &[&str], rows: &[Vec<ExportCell<'_>>]) -> String {
        let path = std::env::temp_dir().join(format!("engine-export-xml-{}-{}.xml", std::process::id(), rows.len()));
        let mut exporter = TableExporter::create(
            &path,
            ExportFormat::Xml,
            ExportDialect::Postgres,
            "t".into(),
            columns.iter().map(|name| (*name).to_string()).collect(),
        )
        .expect("create exporter");
        for row in rows {
            exporter.write_cells(row).expect("write row");
        }
        assert_eq!(exporter.finish().expect("finish export"), rows.len());
        let text = std::fs::read_to_string(&path).expect("read export");
        let _ = std::fs::remove_file(path);
        text
    }

    /// The names of the elements of a document in order (an end tag is `/name`); `Err` when it is not well formed
    /// (mismatched tags, a bad entity or a bad attribute).
    fn xml_elements(text: &str) -> Result<Vec<String>, String> {
        use quick_xml::events::Event;
        let mut reader = quick_xml::Reader::from_str(text);
        let mut names = Vec::new();
        loop {
            match reader.read_event().map_err(|error| error.to_string())? {
                Event::Eof => return Ok(names),
                Event::Start(start) => {
                    start.attributes().try_for_each(|attribute| attribute.map(|_| ())).map_err(|error| error.to_string())?;
                    names.push(String::from_utf8_lossy(start.name().as_ref()).into_owned());
                }
                Event::Empty(start) => {
                    start.attributes().try_for_each(|attribute| attribute.map(|_| ())).map_err(|error| error.to_string())?;
                    names.push(String::from_utf8_lossy(start.name().as_ref()).into_owned());
                    names.push(format!("/{}", String::from_utf8_lossy(start.name().as_ref())));
                }
                Event::End(end) => names.push(format!("/{}", String::from_utf8_lossy(end.name().as_ref()))),
                _ => {}
            }
        }
    }

    #[test]
    fn xml_names_are_made_valid_and_say_whether_they_changed() {
        assert_eq!(xml_name("user_id"), ("user_id".to_string(), false));
        assert_eq!(xml_name("名前"), ("名前".to_string(), false));
        assert_eq!(xml_name("first name"), ("first_name".to_string(), true));
        assert_eq!(xml_name("1st"), ("_1st".to_string(), true));
        assert_eq!(xml_name("-x"), ("_-x".to_string(), true));
        assert_eq!(xml_name(""), ("_".to_string(), true));
        assert_eq!(xml_name("a:b"), ("a_b".to_string(), true));
        assert_eq!(xml_name("a<b>&\"c"), ("a_b___c".to_string(), true));
        assert_eq!(xml_name("count(*)"), ("count___".to_string(), true));
        assert_eq!(xml_name("x.y-z"), ("x.y-z".to_string(), false));
    }

    #[test]
    fn xml_export_is_well_formed_with_nulls_escapes_and_original_names() {
        let text = xml_file(
            &["id", "first name", "note\"<&", "ok"],
            &[
                vec![ExportCell::Number("1"), ExportCell::Text("Ada"), ExportCell::Text("a < b && c > \"d\" 'e'"), ExportCell::Bool(true)],
                vec![ExportCell::Number("2"), ExportCell::Null, ExportCell::Text(""), ExportCell::Bool(false)],
                vec![ExportCell::Number("3"), ExportCell::Text("line\r\nbreak\ttab"), ExportCell::Text("bell\u{7} nul\u{0} é 日本 😀"), ExportCell::Null],
            ],
        );
        assert!(text.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<rows>\n"));
        assert!(text.ends_with("</rows>\n"));
        let elements = xml_elements(&text).expect("well formed");
        assert_eq!(elements.iter().filter(|name| *name == "row").count(), 3);
        assert_eq!(elements.iter().filter(|name| *name == "id").count(), 3);
        // The original name is kept in an attribute, escaped; a name that was valid has none.
        assert!(text.contains("<note___ name=\"note&quot;&lt;&amp;\">a &lt; b &amp;&amp; c &gt; \"d\" 'e'</note___>"), "{text}");
        assert!(text.contains("<id>1</id>") && text.contains("<ok>true</ok>") && text.contains("<ok>false</ok>"), "{text}");
        // A NULL is an empty element with null="true"; an empty text is not a NULL.
        assert!(text.contains("<first_name name=\"first name\" null=\"true\"/>"), "{text}");
        assert!(text.contains("<ok null=\"true\"/>"), "{text}");
        assert!(text.contains("<note___ name=\"note&quot;&lt;&amp;\"></note___>"), "{text}");
        // A carriage return is a character reference, so a reader keeps it; what XML 1.0 forbids becomes U+FFFD.
        assert!(text.contains("line&#13;\nbreak\ttab"), "{text}");
        assert!(text.contains("bell\u{FFFD} nul\u{FFFD} é 日本 😀"), "{text}");
    }

    #[test]
    fn xml_export_of_no_rows_and_of_text_rows_is_well_formed() {
        assert_eq!(xml_elements(&xml_file(&["a"], &[])).expect("well formed"), ["rows", "/rows"]);
        let path = std::env::temp_dir().join(format!("engine-export-xml-text-{}.xml", std::process::id()));
        let mut exporter = TableExporter::create(&path, ExportFormat::Xml, ExportDialect::Postgres, "t".into(), vec!["a".into(), "b".into()]).unwrap();
        exporter.write_rows(&[vec!["x".into(), "null".into()]]).unwrap();
        assert_eq!(exporter.finish().unwrap(), 1);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("<a>x</a>") && text.contains("<b null=\"true\"/>"), "{text}");
        assert!(xml_elements(&text).is_ok());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_document_that_is_not_well_formed_is_caught_by_the_checker() {
        assert!(xml_elements("<rows><row></rows>").is_err());
    }

    #[test]
    fn xml_and_parquet_are_export_format_names() {
        assert_eq!(ExportFormat::parse("xml"), Ok(ExportFormat::Xml));
        assert_eq!(ExportFormat::parse("parquet"), Ok(ExportFormat::Parquet));
    }
}
