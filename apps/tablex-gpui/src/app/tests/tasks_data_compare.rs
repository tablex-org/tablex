// Tasks of the compare kinds, over the scripted catalogs and schemas of the Data Compare and Schema Compare tests (their rigs).

use crate::app::tasks::schedule::Schedule;
use crate::app::tasks::spec::{NsJson, TaskKind};

#[gpui::test]
fn a_compare_data_task_writes_its_report_and_changes_neither_table(cx: &mut TestAppContext) {
    let rig = dc_rig(cx);
    let folder = tempfile::tempdir().unwrap();
    let (source, target) = (
        NsJson { connection: OA_PG.into(), database: "warehouse".into(), schema: "public".into() },
        NsJson { connection: OA_PG.into(), database: "warehouse".into(), schema: "analytics".into() },
    );
    let body = crate::app::tasks::spec::CompareBody { source, target, source_table: "orders".into(), target_table: "orders".into(), key: vec!["id".into()], folder: folder.path().display().to_string(), ..Default::default() };
    let draft = crate::app::tasks::TaskDraft {
        kind: TaskKind::CompareData,
        connection_id: OA_PG.into(),
        name: "Orders drift".into(),
        body: serde_json::to_value(&body).unwrap(),
        writes: None,
        existing: None,
        asks_folder: true,
        asks_script: false,
    };
    let id = rig.app.update(rig.visual, |this, cx| this.save_task(draft, form("Orders drift", Schedule::Daily { hour: 1, minute: 0 }), cx)).unwrap();
    rig.app.update(rig.visual, |this, cx| this.start_task(&id, "manual", cx)).unwrap();
    wait_for_task_runs(rig.visual, "Orders drift", 1);
    let run = runs_of("Orders drift").remove(0);
    assert_eq!(run.outcome, "ok", "{run:?}");
    assert!(run.message.contains("2 alike") && run.message.contains("1 different") && run.message.contains("1 only in the source") && run.message.contains("1 only in the target"), "{}", run.message);
    let report = std::fs::read_to_string(&run.output_path).unwrap();
    assert!(report.contains("nothing was applied") && report.contains("different: 2\n") && report.contains("only in the source: 3\n") && report.contains("only in the target: 4\n"), "{report}");
    assert!(run.output_path.starts_with(&folder.path().display().to_string()) && run.output_path.ends_with(".txt"), "{}", run.output_path);
    assert!(rig.ran.lock().unwrap().is_empty(), "a compare task writes nothing to either table: {:?}", rig.ran.lock().unwrap());
}

