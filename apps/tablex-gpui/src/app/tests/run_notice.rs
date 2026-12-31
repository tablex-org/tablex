// The system notification at the end of a long run (`run_notice`).

/// Runs `sql` as if it had been started `ago` seconds before, and answers the notifications shown since.
fn rn_run(rig: &mut SqlRig<'_>, sql: &str, ago: u64) -> Vec<(String, String)> {
    let (before, tab) = (rig.visual.cx.shown_system_notifications().len(), rig.tab);
    rig.run(sql);
    rig.app.update(rig.visual, |this, _| {
        if let Some((_, at)) = this.query_tasks.started_at.get_mut(&tab) {
            *at -= Duration::from_secs(ago);
        }
    });
    rig.wait_not_running("the run");
    let shown = rig.visual.cx.shown_system_notifications();
    shown[before..].iter().map(|notice| (notice.title.to_string(), notice.body.to_string())).collect()
}

#[gpui::test]
fn the_end_of_a_long_run_is_told_by_the_system_while_tablex_is_not_in_front(cx: &mut TestAppContext) {
    cx.update(crate::app::run_notice::init);
    let db = SqliteDb::new(ITEMS_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    let tab = rig.tab;
    rig.app.update(rig.visual, |this, cx| {
        this.workspace.tab_mut(tab).unwrap().title = "Orders".into();
        this.listen_for_run_notices(cx);
    });
    rig.visual.update(|window, _| window.activate_window());
    assert_eq!(rn_run(&mut rig, "SELECT id FROM items", 60), [], "the window is in front");

    rig.visual.deactivate_window();
    assert_eq!(rn_run(&mut rig, "SELECT id FROM items", 2), [], "it was short");
    assert_eq!(rn_run(&mut rig, "SELECT id FROM items", 65), [("Orders".to_owned(), "Finished in 1m 05s \u{B7} rows: 5".to_owned())]);
    // Neither the statement nor the error: a notification shows on a locked screen.
    assert_eq!(rn_run(&mut rig, "SELECT secret_column FROM items", 65), [("Orders".to_owned(), "Failed after 1m 05s".to_owned())]);

    // A click brings the tab up.
    let other = rig.second_tab();
    rig.visual.cx.simulate_system_notification_response(gpui::SystemNotificationResponse { tag: format!("run-{tab}").into(), action_id: None });
    settle(rig.visual);
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.active_id()), tab, "not {other}");

    rig.visual.deactivate_window();
    rig.app.update(rig.visual, |this, _| std::sync::Arc::make_mut(&mut this.settings).query.notify_after_secs = 0);
    assert_eq!(rn_run(&mut rig, "SELECT id FROM items", 65), [], "switched off");
}

/// What the jobs with a tab of their own and the scripts report.
#[gpui::test]
fn a_cancelled_or_short_job_or_one_whose_tab_is_closed_says_nothing(cx: &mut TestAppContext) {
    use crate::app::run_notice::RunEnd;
    cx.update(crate::app::run_notice::init);
    let db = SqliteDb::new(ITEMS_SEED);
    let rig = SqlRig::sqlite(cx, &db);
    rig.visual.deactivate_window();
    let tab = rig.tab;
    rig.app.update(rig.visual, |this, cx| {
        this.note_run_ended(tab, Duration::from_secs(30), RunEnd::Cancelled, cx);
        this.note_run_ended(tab, Duration::from_secs(9), RunEnd::of(false), cx);
        this.note_run_ended(tab, Duration::from_secs(30), RunEnd::of(true), cx);
        this.note_run_ended(tab + 1000, Duration::from_secs(30), RunEnd::of(false), cx);
    });
    let bodies: Vec<String> = rig.visual.cx.shown_system_notifications().iter().map(|notice| notice.body.to_string()).collect();
    assert_eq!(bodies, ["Failed after 30s"]);
}
