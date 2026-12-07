//! An XLSX workbook of several sheets: the result sets of a script run in one file, and the sheet with the SQL that
//! made a result. `engine-export` writes one sheet only (it is the single-result writer, and stays so), so the
//! workbooks that need more are written here with the same writer crate. Cells are text, as the single-sheet
//! export writes them; a NULL is a blank cell.

use std::borrow::Cow;

use engine_export::xlsx_cell_text;
use rust_xlsxwriter::Workbook;

/// One sheet of data: a header row, then the rows.
pub(in crate::app) struct Sheet<'a> {
    pub name: String,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<Cow<'a, str>>>>,
}

/// The name of the sheet with the statements.
pub(in crate::app) const SQL_SHEET: &str = "SQL";

/// A sheet name Excel takes: at most 31 characters, none of `[]:*?/\`, not empty, and different (ignoring case) from the
/// `taken` ones.
pub(in crate::app) fn sheet_name(wanted: &str, taken: &[String]) -> String {
    let clean: String = wanted
        .chars()
        .map(|character| if "[]:*?/\\".contains(character) || character.is_control() { '_' } else { character })
        .collect();
    let clean = clean.trim().trim_matches('\'').trim().to_owned();
    let base: String = if clean.is_empty() { "Sheet".to_owned() } else { clean.chars().take(31).collect() };
    let free = |name: &str| !taken.iter().any(|other| other.eq_ignore_ascii_case(name));
    if free(&base) {
        return base;
    }
    (2..)
        .map(|number| {
            let suffix = format!(" ({number})");
            let room = 31 - suffix.chars().count();
            format!("{}{suffix}", base.chars().take(room).collect::<String>())
        })
        .find(|name| free(name))
        .unwrap_or(base)
}

/// Writes `sheets`, then a `SQL` sheet of (label, statement) rows when `statements` has any: the label is the sheet the
/// statement made. Returns the data rows written. A cell holds at most 32,767 characters: a longer text is cut there. The data sheets are
/// written a row at a time to a temporary file (the rows go in order), so the workbook never holds them.
pub(in crate::app) fn write_workbook(
    path: &std::path::Path,
    sheets: &[Sheet<'_>],
    statements: &[(String, String)],
) -> Result<usize, String> {
    let mut workbook = Workbook::new();
    let mut taken: Vec<String> = Vec::new();
    let mut rows_written = 0;
    for sheet in sheets {
        let name = sheet_name(&sheet.name, &taken);
        let worksheet = workbook.add_worksheet_with_constant_memory().map_err(|error| error.to_string())?;
        worksheet.set_name(&name).map_err(|error| error.to_string())?;
        taken.push(name);
        for (column, header) in sheet.columns.iter().enumerate() {
            let column = u16::try_from(column).map_err(|_| "an XLSX sheet holds at most 16,384 columns".to_string())?;
            worksheet.write_string(0, column, xlsx_cell_text(header)).map_err(|error| error.to_string())?;
        }
        for (row, cells) in sheet.rows.iter().enumerate() {
            let row = u32::try_from(row + 1)
                .ok()
                .filter(|row| *row < 1_048_576)
                .ok_or_else(|| "an XLSX sheet holds at most 1,048,576 rows".to_string())?;
            for (column, cell) in cells.iter().enumerate() {
                let column = u16::try_from(column).map_err(|_| "an XLSX sheet holds at most 16,384 columns".to_string())?;
                if let Some(text) = cell {
                    worksheet.write_string(row, column, xlsx_cell_text(text)).map_err(|error| error.to_string())?;
                }
            }
        }
        rows_written += sheet.rows.len();
    }
    if !statements.is_empty() {
        let worksheet = workbook.add_worksheet();
        worksheet.set_name(sheet_name(SQL_SHEET, &taken)).map_err(|error| error.to_string())?;
        worksheet.write_string(0, 0, "Result").map_err(|error| error.to_string())?;
        worksheet.write_string(0, 1, "SQL").map_err(|error| error.to_string())?;
        for (row, (label, sql)) in statements.iter().enumerate() {
            let row = u32::try_from(row + 1).map_err(|_| "too many statements".to_string())?;
            worksheet.write_string(row, 0, xlsx_cell_text(label)).map_err(|error| error.to_string())?;
            worksheet.write_string(row, 1, xlsx_cell_text(sql)).map_err(|error| error.to_string())?;
        }
        worksheet.set_column_width(1, 100).map_err(|error| error.to_string())?;
    }
    workbook.save(path).map_err(|error| error.to_string())?;
    Ok(rows_written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read as _;

    /// The text of one file of the workbook (a zip), to read back what was written.
    fn entry(path: &std::path::Path, name: &str) -> String {
        let mut archive = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
        let mut text = String::new();
        archive.by_name(name).unwrap().read_to_string(&mut text).unwrap();
        text
    }

    #[test]
    fn sheet_names_are_valid_and_unique() {
        assert_eq!(sheet_name("Result 1", &[]), "Result 1");
        assert_eq!(sheet_name("a/b:c?[d]*e\\f", &[]), "a_b_c__d__e_f");
        assert_eq!(sheet_name("", &[]), "Sheet");
        assert_eq!(sheet_name(&"x".repeat(50), &[]).chars().count(), 31);
        assert_eq!(sheet_name("sql", &["SQL".into()]), "sql (2)");
        let long = "y".repeat(31);
        let second = sheet_name(&long, std::slice::from_ref(&long));
        assert_eq!(second.chars().count(), 31);
        assert!(second.ends_with(" (2)"), "{second}");
    }

    #[test]
    fn a_workbook_holds_every_sheet_and_the_sql_sheet_last() {
        let path = std::env::temp_dir().join(format!("tablex-book-{}.xlsx", uuid::Uuid::new_v4()));
        let sheets = [
            Sheet { name: "Result 1".into(), columns: vec!["id".into(), "name".into()], rows: vec![vec![Some("1".into()), Some("a & b".into())], vec![Some("2".into()), None]] },
            Sheet { name: "Result 2".into(), columns: vec!["total".into()], rows: vec![vec![Some("9".into())]] },
        ];
        let statements = [("Result 1".to_owned(), "SELECT 1".to_owned()), ("Result 2".to_owned(), "SELECT sum(x) FROM t".to_owned())];
        assert_eq!(write_workbook(&path, &sheets, &statements).unwrap(), 3);
        let workbook = entry(&path, "xl/workbook.xml");
        let names: Vec<&str> = workbook.split("<sheet name=\"").skip(1).filter_map(|part| part.split('"').next()).collect();
        assert_eq!(names, ["Result 1", "Result 2", "SQL"]);
        // The data sheets keep their strings inline (they are written a row at a time), the SQL sheet in the shared ones.
        let strings = ["xl/sharedStrings.xml", "xl/worksheets/sheet1.xml", "xl/worksheets/sheet2.xml"].map(|file| entry(&path, file)).concat();
        for text in ["id", "name", "a &amp; b", "total", "Result", "SELECT 1", "SELECT sum(x) FROM t"] {
            assert!(strings.contains(text), "{text} in {strings}");
        }
        // No SQL sheet without statements; the blank cell (NULL) is not a string.
        let plain = std::env::temp_dir().join(format!("tablex-book-{}.xlsx", uuid::Uuid::new_v4()));
        write_workbook(&plain, &sheets[..1], &[]).unwrap();
        assert!(!entry(&plain, "xl/workbook.xml").contains("\"SQL\""));
        for file in [path, plain] {
            std::fs::remove_file(file).unwrap();
        }
    }

    #[test]
    fn a_text_longer_than_a_cell_holds_is_cut_in_the_data_and_in_the_sql_sheet_and_does_not_fail_the_workbook() {
        let long = "z".repeat(40_000);
        let sheets = [Sheet { name: "Result 1".into(), columns: vec!["doc".into()], rows: vec![vec![Some(Cow::Borrowed(long.as_str()))]] }];
        let statements = [("Result 1".to_owned(), format!("SELECT '{long}'"))];
        let path = std::env::temp_dir().join(format!("tablex-book-{}.xlsx", uuid::Uuid::new_v4()));
        assert_eq!(write_workbook(&path, &sheets, &statements).unwrap(), 1);
        // The cell holds exactly the limit of the letter; the SQL sheet's cell is the statement cut at the limit too (after `SELECT '`).
        assert_eq!(entry(&path, "xl/worksheets/sheet1.xml").matches('z').count(), 32_767);
        assert_eq!(entry(&path, "xl/sharedStrings.xml").matches('z').count(), 32_767 - "SELECT '".len());
        std::fs::remove_file(path).unwrap();
    }
}
