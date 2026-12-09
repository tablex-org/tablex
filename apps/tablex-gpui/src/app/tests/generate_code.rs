// Generate Code: the real dialog, opened from the real navigator menu of a table row (a fixture that describes tables), with its Selects,
// the template editor, Copy, Save and the template file driven with real clicks and keys. What the text says per language and type is
// proved in `codegen`; here is that the menu offers it where it can work, and that the dialog does what its controls say.

use crate::app::generate_code::{last_dialog, GenerateCodeDialog, Snapshot};
use crate::codegen::{Language, Naming};
use crate::app::object_actions::ObjectMenuItem;

/// The templates file is one file in the data dir the tests of the process share, and each of these tests starts from no file
/// (or writes one): they run one at a time.
fn gc_lock() -> std::sync::MutexGuard<'static, ()> {
    static TEMPLATES: std::sync::Mutex<()> = std::sync::Mutex::new(());
    TEMPLATES.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn gc_templates_file() -> std::path::PathBuf {
    crate::platform::app_data_dir().expect("a data dir").join("code-templates.json")
}

fn gc_open(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, table: &str) -> gpui::Entity<GenerateCodeDialog> {
    // Every test starts from the templates tablex ships.
    let _ = std::fs::remove_file(gc_templates_file());
    oa_menu_on(app, visual, &oa_pg_object(table), "object-menu-generate-code");
    wait_until(visual, "the dialog", |visual| last_dialog().is_some() && visual.debug_bounds("gencode-preview").is_some());
    settle(visual);
    last_dialog().expect("the dialog is open")
}

fn gc_snapshot(dialog: &gpui::Entity<GenerateCodeDialog>, visual: &mut gpui::VisualTestContext) -> Snapshot {
    dialog.read_with(visual, |dialog, cx| dialog.snapshot(cx))
}

#[gpui::test]
fn the_menu_offers_generate_code_on_tables_and_views_and_not_on_a_schema(cx: &mut TestAppContext) {
    let (app, visual, ..) = oa_pg(cx);
    app.read_with(visual, |this, _| {
        assert!(this.object_menu_items(&oa_pg_object("orders")).contains(&ObjectMenuItem::GenerateCode));
        let schema = NavigatorNodeId::Schema { connection: OA_PG.into(), database: "warehouse".into(), schema: "public".into() };
        assert!(!this.object_menu_items(&schema).contains(&ObjectMenuItem::GenerateCode));
        assert!(!this.object_menu_items(&NavigatorNodeId::Database { connection: crate::ui_fixture::MONGO_ID.into(), database: "sample".into() }).contains(&ObjectMenuItem::GenerateCode));
    });
}

#[gpui::test]
fn the_dialog_writes_the_table_in_rust_first_and_the_selects_change_the_language_and_the_field_names(cx: &mut TestAppContext) {
    let _templates = gc_lock();
    let (app, visual, ..) = oa_pg(cx);
    let dialog = gc_open(&app, visual, "orders");
    let first = gc_snapshot(&dialog, visual);
    assert_eq!((first.language, first.naming, first.editing), (Language::Rust, Naming::Language, false));
    assert_eq!(first.language_shown, Some(Language::Rust));
    let text = first.output.clone().expect("the shipped template renders");
    assert!(text.contains("pub struct Orders {") && text.ends_with("}\n"), "{text}");
    assert_eq!(first.preview, text, "the preview shows the text");
    for selector in ["gencode-language", "gencode-naming", "gencode-edit", "gencode-preview", "gencode-copy", "gencode-save", "gencode-close"] {
        assert!(visual.debug_bounds(selector).is_some(), "{selector}");
    }

    // The language Select: Go is the second entry.
    oa_click(visual, "gencode-language");
    click_select_option(visual, "gencode-language", 22.0, 1);
    let go = gc_snapshot(&dialog, visual);
    assert_eq!((go.language, go.language_shown), (Language::Go, Some(Language::Go)));
    assert!(go.output.as_ref().is_ok_and(|text| text.starts_with("package model") && text.contains("type Orders struct {")), "{:?}", go.output);
    assert_eq!(go.preview, go.output.clone().unwrap());

    // The field names Select: as in the database is the second entry, camelCase the fourth.
    oa_click(visual, "gencode-naming");
    click_select_option(visual, "gencode-naming", 22.0, 3);
    let camel = gc_snapshot(&dialog, visual);
    assert_eq!(camel.naming, Naming::Camel);
    assert_ne!(camel.output, go.output, "the names changed the text");
}

#[gpui::test]
fn a_language_chosen_by_code_is_the_one_the_select_shows(cx: &mut TestAppContext) {
    let _templates = gc_lock();
    let (app, visual, ..) = oa_pg(cx);
    let dialog = gc_open(&app, visual, "orders");
    visual.update(|window, app| dialog.update(app, |dialog, cx| dialog.choose_language(Language::TypeScript, window, cx)));
    settle(visual);
    let shown = gc_snapshot(&dialog, visual);
    assert_eq!((shown.language, shown.language_shown), (Language::TypeScript, Some(Language::TypeScript)));
}

#[gpui::test]
fn copy_puts_the_text_on_the_clipboard_and_save_writes_it_to_the_chosen_file(cx: &mut TestAppContext) {
    let _templates = gc_lock();
    let (app, visual, ..) = oa_pg(cx);
    let dialog = gc_open(&app, visual, "orders");
    let text = gc_snapshot(&dialog, visual).output.unwrap();
    oa_click(visual, "gencode-copy");
    let copied = visual.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(copied.as_deref(), Some(text.as_str()));

    let path = std::env::temp_dir().join(format!("tablex-gencode-{}.rs", uuid::Uuid::new_v4()));
    oa_click(visual, "gencode-save");
    assert!(visual.did_prompt_for_new_path(), "Save asks for a file");
    let chosen = path.clone();
    visual.simulate_new_path_selection(move |_| Some(chosen.clone()));
    wait_until(visual, "the file", |_| path.exists());
    settle(visual);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    let notice = gc_snapshot(&dialog, visual).notice;
    assert!(notice.is_some_and(|(text, error)| !error && text.contains("tablex-gencode")), "the dialog says where it saved");
    std::fs::remove_file(path).unwrap();
}

#[gpui::test]
fn an_edited_template_is_previewed_saved_with_a_version_used_next_time_and_reset(cx: &mut TestAppContext) {
    let _templates = gc_lock();
    let (app, visual, ..) = oa_pg(cx);
    let dialog = gc_open(&app, visual, "orders");
    oa_click(visual, "gencode-edit");
    assert!(gc_snapshot(&dialog, visual).editing && visual.debug_bounds("gencode-template").is_some());

    // The preview follows the template as it is typed.
    oa_type(visual, "gencode-template", "{{table}}:{{#columns}}{{name}},{{/columns}}");
    settle(visual);
    let edited = gc_snapshot(&dialog, visual);
    assert!(edited.output.as_ref().is_ok_and(|text| text.starts_with("orders:") && text.ends_with(',')), "{:?}", edited.output);

    // A template that does not parse says where, and the preview keeps the last good text.
    dialog.update_in(visual, |dialog, window, cx| dialog.set_template_text("{{#columns}}\nnever closed", window, cx));
    settle(visual);
    let broken = gc_snapshot(&dialog, visual);
    assert!(broken.output.as_ref().is_err_and(|error| error.contains("line 1") && error.contains("never closed")), "{:?}", broken.output);
    assert!(visual.debug_bounds("gencode-error").is_some());
    oa_click(visual, "gencode-save-template");
    assert!(!gc_templates_file().exists(), "an invalid template is not kept");
    assert!(gc_snapshot(&dialog, visual).notice.is_some_and(|(_, error)| error));

    // A good one is kept in the data dir with the format version, and the next dialog starts from it.
    dialog.update_in(visual, |dialog, window, cx| dialog.set_template_text("// {{table}} has {{#columns}}{{name}} {{/columns}}", window, cx));
    settle(visual);
    oa_click(visual, "gencode-save-template");
    let json: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(gc_templates_file()).unwrap()).unwrap();
    assert_eq!(json["version"], crate::codegen::store::FORMAT_VERSION);
    assert_eq!(json["templates"]["rust"], "// {{table}} has {{#columns}}{{name}} {{/columns}}");
    assert!(gc_snapshot(&dialog, visual).customized);
    oa_click(visual, "gencode-close");
    settle(visual);

    oa_menu_on(&app, visual, &oa_pg_object("orders"), "object-menu-generate-code");
    wait_until(visual, "the dialog", |visual| visual.debug_bounds("gencode-preview").is_some());
    let again = last_dialog().expect("the dialog is open");
    let next = gc_snapshot(&again, visual);
    assert!(next.customized && next.output.as_ref().is_ok_and(|text| text.starts_with("// orders has ")), "{:?}", next.output);

    // Back to the shipped template.
    oa_click(visual, "gencode-edit");
    oa_click(visual, "gencode-reset");
    let reset = gc_snapshot(&again, visual);
    assert!(!reset.customized && reset.output.as_ref().is_ok_and(|text| text.contains("pub struct Orders")), "{:?}", reset.output);
    let json: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(gc_templates_file()).unwrap()).unwrap();
    assert!(json["templates"].get("rust").is_none());
    let _ = std::fs::remove_file(gc_templates_file());
}

#[gpui::test]
fn a_templates_file_of_a_newer_version_is_left_alone_and_saving_says_why(cx: &mut TestAppContext) {
    let _templates = gc_lock();
    let (app, visual, ..) = oa_pg(cx);
    let newer = r#"{"version": 99, "templates": {"rust": "from the future"}}"#;
    let _ = std::fs::remove_file(gc_templates_file());
    std::fs::create_dir_all(gc_templates_file().parent().unwrap()).unwrap();
    std::fs::write(gc_templates_file(), newer).unwrap();
    oa_menu_on(&app, visual, &oa_pg_object("orders"), "object-menu-generate-code");
    wait_until(visual, "the dialog", |visual| visual.debug_bounds("gencode-preview").is_some());
    let dialog = last_dialog().expect("the dialog is open");
    assert!(gc_snapshot(&dialog, visual).output.is_ok_and(|text| text.contains("pub struct Orders")), "the shipped template is used");
    oa_click(visual, "gencode-edit");
    assert!(visual.debug_bounds("gencode-locked").is_some(), "the dialog says the file is not its own to rewrite");
    dialog.update_in(visual, |dialog, window, cx| dialog.set_template_text("{{table}}", window, cx));
    settle(visual);
    oa_click(visual, "gencode-save-template");
    assert_eq!(std::fs::read_to_string(gc_templates_file()).unwrap(), newer);
    let _ = std::fs::remove_file(gc_templates_file());
}
