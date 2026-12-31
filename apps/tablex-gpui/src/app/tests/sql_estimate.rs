// What the status line says a query will read: the pause, the text that Run would send, and the answers that are not shown. What
// BigQuery answers is proved by the driver's tests.

use crate::app::sql_estimate::{Accuracy, Estimate};

#[allow(clippy::type_complexity)]
/// A query tab whose driver can estimate; the texts it was asked about are kept.
fn se_rig(cx: &mut TestAppContext) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext, gpui::Entity<EditorState>, u64, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    let (app, visual, editor) = new_query_in_fixture_schema(cx);
    let tab = active_tab(&app, visual);
    let asked: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let log = asked.clone();
    app.update(visual, |this, _| {
        let connection = this.workspace.tab(tab).unwrap().connection_id.clone();
        se_capability(this, &connection);
        this.sql_estimates.injected = Some(std::sync::Arc::new(move |sql| {
            log.lock().unwrap().push(sql.to_owned());
            (!sql.contains("missing")).then(|| Estimate { bytes: sql.len() as u64 * 1024, accuracy: Accuracy::AtMost, query: true })
        }));
    });
    (app, visual, editor, tab, asked)
}

fn se_capability(this: &mut AppRoot, connection: &str) {
    let capabilities = engine_driver_api::DriverCapabilities::new("bigquery", "BigQuery", vec![engine_driver_api::Capability::QuerySqlEstimate.as_str().to_owned()]);
    this.driver_runtime.capabilities.insert(connection.to_owned(), std::sync::Arc::new(capabilities));
}

fn se_rest(visual: &mut gpui::VisualTestContext) {
    settle(visual);
    // In steps, as the caret blinks while the editor rests.
    for _ in 0..8 {
        visual.executor().advance_clock(Duration::from_millis(100));
        settle(visual);
    }
}

#[gpui::test]
fn the_status_line_says_what_run_would_read_once_the_editor_rests(cx: &mut TestAppContext) {
    let (app, visual, editor, tab, asked) = se_rig(cx);
    visual.executor().allow_parking();
    let label = |visual: &mut gpui::VisualTestContext| app.read_with(visual, |this, _| this.sql_estimate_label(tab).map(|(label, _)| label));
    type_in_editor(visual, "select 1");
    assert!(asked.lock().unwrap().is_empty(), "not while typing");
    se_rest(visual);
    wait_until(visual, "the estimate", |visual| label(visual).is_some());
    assert_eq!(*asked.lock().unwrap(), ["select 1"]);
    assert_eq!(label(visual).as_deref(), Some("Reads up to 8.0 KB"));
    settle(visual);
    assert!(visual.debug_bounds("editor-status-estimate").is_some());

    // The same text is not asked about again; a selection is what Run sends.
    app.update(visual, |this, cx| this.schedule_sql_estimate(tab, cx));
    se_rest(visual);
    assert_eq!(asked.lock().unwrap().len(), 1);
    visual.update(|_, cx| editor.update(cx, |state, cx| state.set_selected_range(0.."select".len(), cx)));
    se_rest(visual);
    wait_until(visual, "the selection's", |visual| label(visual).as_deref() == Some("Reads up to 6.0 KB"));

    // A text that is set (from the history, say) with the caret where it was: the number is the new text's.
    visual.update(|window, cx| editor.update(cx, |state, cx| state.set_value("select 1", window, cx)));
    se_rest(visual);
    wait_until(visual, "the first text's", |visual| label(visual).as_deref() == Some("Reads up to 8.0 KB"));
    visual.update(|window, cx| editor.update(cx, |state, cx| state.set_value("select 12", window, cx)));
    se_rest(visual);
    wait_until(visual, "the text that was set", |visual| label(visual).as_deref() == Some("Reads up to 9.0 KB"));

    // A text the server refuses has no number, and never the one of the text before.
    visual.update(|window, cx| {
        editor.update(cx, |state, cx| {
            state.set_selected_range("select 12".len().."select 12".len(), cx);
            state.focus(window, cx);
        })
    });
    visual.simulate_input(" from missing");
    se_rest(visual);
    wait_until(visual, "the refused text", |_| asked.lock().unwrap().last().is_some_and(|sql| sql.contains("missing")));
    settle(visual);
    assert_eq!(label(visual), None);
    assert!(visual.debug_bounds("editor-status-estimate").is_none());
}

#[gpui::test]
fn a_database_that_does_not_bill_by_the_read_is_asked_nothing(cx: &mut TestAppContext) {
    let (app, visual, _editor, tab, asked) = se_rig(cx);
    app.update(visual, |this, _| {
        let connection = this.workspace.tab(tab).unwrap().connection_id.clone();
        this.driver_runtime.capabilities.remove(&connection);
    });
    type_in_editor(visual, "select 1");
    se_rest(visual);
    assert!(asked.lock().unwrap().is_empty());
}

#[gpui::test]
fn the_rows_an_update_would_change_are_not_read_where_reading_is_billed(cx: &mut TestAppContext) {
    use engine_driver_api::Capability;
    let (app, visual, _editor, tab, _asked) = se_rig(cx);
    let mut shown = |features: &[Capability]| {
        visual.update(|window, cx| {
            app.update(cx, |this, cx| {
                let connection = this.workspace.tab(tab).unwrap().connection_id.clone();
                let features = features.iter().map(|feature| feature.as_str().to_owned()).collect();
                this.driver_runtime.capabilities.insert(connection, std::sync::Arc::new(engine_driver_api::DriverCapabilities::new("x", "X", features)));
                this.affected_preview_for(tab, "update orders set total = 1 where id = 1", crate::app::affected_preview::Chain::First, window, cx).is_some()
            })
        })
    };
    let reads = [Capability::QuerySql, Capability::QueryArrowCData, Capability::QueryReadOnly];
    assert!(shown(&reads));
    assert!(!shown(&[reads[0], reads[1], reads[2], Capability::QuerySqlEstimate]));
}
