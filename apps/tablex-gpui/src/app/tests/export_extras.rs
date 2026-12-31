// The XLSX options of Settings -> Copy and export, and the HTML export, through the real export of a page.

fn export_files(dir: &std::path::Path, extension: &str) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(dir)
        .map(|entries| entries.map(|entry| entry.unwrap().path()).filter(|path| path.extension().is_some_and(|ext| ext == extension)).collect())
        .unwrap_or_default()
}

fn zip_entry(path: &std::path::Path, name: &str) -> String {
    use std::io::Read as _;
    let mut archive = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
    let mut text = String::new();
    if name == "xl/sharedStrings.xml" {
        // Every string of the workbook: shared ones, or inline in the sheets (the single-sheet writer is constant-memory).
        let files: Vec<String> = archive.file_names().filter_map(Result::ok).filter(|name| name.starts_with("xl/worksheets/") || name == "xl/sharedStrings.xml").map(|name| name.into_owned()).collect();
        for file in files {
            archive.by_name(&file).unwrap().read_to_string(&mut text).unwrap();
        }
        return text;
    }
    archive.by_name(name).unwrap().read_to_string(&mut text).unwrap();
    text
}

#[gpui::test]
fn xlsx_export_follows_the_sql_sheet_and_comment_header_settings(cx: &mut TestAppContext) {
    let (app, visual, tab_id) = view_as_app(cx);
    let dir = std::env::temp_dir().join(format!("tablex-export-extras-{}", uuid::Uuid::new_v4()));
    app.update(visual, |this, _| {
        let settings = std::sync::Arc::make_mut(&mut this.settings);
        settings.results.export.folder = dir.display().to_string();
        let runtime = this.workspace.runtime_mut(tab_id).unwrap();
        runtime.last_executed_query = Some("SELECT ts, other FROM log".into());
        runtime.structure_columns[0].comment = Some("When it happened".into());
    });
    let export = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, format| {
        app.update_in(visual, |this, window, cx| this.export_context_selection(this.active_id(), format, true, window, cx));
        visual.run_until_parked();
    };

    // Both options off: the export is as it was, one sheet with the column names.
    export(&app, visual, results::export::ContextExportFormat::Xlsx);
    let plain = export_files(&dir, "xlsx").pop().expect("an .xlsx file");
    assert!(!zip_entry(&plain, "xl/workbook.xml").contains("\"SQL\""));
    let strings = zip_entry(&plain, "xl/sharedStrings.xml");
    assert!(strings.contains(">ts<") && !strings.contains("When it happened"), "{strings}");
    std::fs::remove_file(&plain).unwrap();

    // Both on: the comment is the header (the name where a column has none), the SQL is its own sheet.
    app.update(visual, |this, _| {
        let export = &mut std::sync::Arc::make_mut(&mut this.settings).results.export;
        export.xlsx_sql_sheet = true;
        export.xlsx_comment_headers = true;
    });
    export(&app, visual, results::export::ContextExportFormat::Xlsx);
    let file = export_files(&dir, "xlsx").pop().expect("an .xlsx file");
    let workbook = zip_entry(&file, "xl/workbook.xml");
    assert!(workbook.contains("<sheet name=\"SQL\""), "{workbook}");
    let strings = zip_entry(&file, "xl/sharedStrings.xml");
    assert!(strings.contains("When it happened") && strings.contains(">other<"), "{strings}");
    assert!(!strings.contains(">ts<"), "the comment replaces the name: {strings}");
    assert!(strings.contains("SELECT ts, other FROM log"), "{strings}");
    std::fs::remove_file(&file).unwrap();

    // The HTML export of the same page.
    export(&app, visual, results::export::ContextExportFormat::Html);
    let page = export_files(&dir, "html").pop().expect("an .html file");
    let html = std::fs::read_to_string(&page).unwrap();
    assert!(html.starts_with("<!DOCTYPE html>") && html.contains("<th>ts</th>") && html.contains("<td>plain</td>"), "{html}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui::test]
fn all_the_result_sets_of_a_script_run_export_as_one_workbook(cx: &mut TestAppContext) {
    use crate::script_run::{ResultPage, ScriptResult, ScriptTab, ScriptView, StatementReport, StatementStatus};
    let (app, visual, tab_id) = view_as_app(cx);
    let dir = std::env::temp_dir().join(format!("tablex-export-sets-{}", uuid::Uuid::new_v4()));
    let page = app.read_with(visual, |this, _| match &this.workspace.runtime(tab_id).unwrap().grid.source() {
        GridContentSource::Arrow(source) => source.clone(),
        _ => unreachable!("an Arrow result"),
    });
    app.update_in(visual, |this, window, cx| {
        let settings = std::sync::Arc::make_mut(&mut this.settings);
        settings.results.export.folder = dir.display().to_string();
        settings.results.export.xlsx_sql_sheet = true;
        let report = |sql: &str, result: usize| StatementReport {
            range: 0..sql.len(),
            sql: sql.into(),
            status: StatementStatus::Ok,
            rows: Some(3),
            affected: None,
            duration: None,
            result: Some(result),
            rows_not_kept: false,
        };
        this.workspace.runtime_mut(tab_id).unwrap().script = Some(ScriptView {
            reports: vec![report("SELECT * FROM a", 0), report("SELECT * FROM b", 1)],
            results: (0..2).map(|statement| ScriptResult { statement, source: page.clone(), page: ResultPage::default(), pinned: vec![] }).collect(),
            shown: ScriptTab::Result(0),
            tabs: vec![],
            summary: "".into(),
            took: std::time::Duration::ZERO,
        });
        this.export_all_result_sets(tab_id, window, cx);
    });
    visual.run_until_parked();
    let file = export_files(&dir, "xlsx").pop().expect("one workbook");
    let workbook = zip_entry(&file, "xl/workbook.xml");
    let names: Vec<&str> = workbook.split("<sheet name=\"").skip(1).filter_map(|part| part.split('"').next()).collect();
    assert_eq!(names, ["Result 1", "Result 2", "SQL"]);
    let strings = zip_entry(&file, "xl/sharedStrings.xml");
    assert!(strings.contains("SELECT * FROM a") && strings.contains("SELECT * FROM b"), "{strings}");
    assert_eq!(export_files(&dir, "xlsx").len(), 1);
    std::fs::remove_dir_all(dir).unwrap();
    // A tab with no script run has nothing to export.
    app.update_in(visual, |this, window, cx| {
        this.workspace.runtime_mut(tab_id).unwrap().script = None;
        this.export_all_result_sets(tab_id, window, cx);
    });
    visual.run_until_parked();
}
