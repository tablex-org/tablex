// Tasks of the compare kinds, over the scripted catalogs and schemas of the Data Compare and Schema Compare tests (their rigs).

use crate::app::tasks::schedule::Schedule;
use crate::app::tasks::spec::{NsJson, TaskKind};

#[gpui::test]
fn a_compare_schemas_task_writes_the_differences_and_the_script_and_applies_nothing(cx: &mut TestAppContext) {
    let rig = sc_rig(cx);
    let folder = tempfile::tempdir().unwrap();
    let (source, target) = (
        NsJson { connection: OA_PG.into(), database: "warehouse".into(), schema: "public".into() },
        NsJson { connection: OA_PG.into(), database: "warehouse".into(), schema: "analytics".into() },
    );
    let body = crate::app::tasks::spec::CompareBody { source, target, folder: folder.path().display().to_string(), options: crate::app::tasks::schema_options_json(&crate::sql_ddl::compare::CompareOptions::default()), ..Default::default() };
    let draft = crate::app::tasks::TaskDraft {
        kind: TaskKind::CompareSchema,
        connection_id: OA_PG.into(),
        name: "Schema drift".into(),
        body: serde_json::to_value(&body).unwrap(),
        writes: None,
        existing: None,
        asks_folder: true,
        asks_script: false,
    };
    let id = rig.app.update(rig.visual, |this, cx| this.save_task(draft, form("Schema drift", Schedule::Manual), cx)).unwrap();
    rig.app.update(rig.visual, |this, cx| this.start_task(&id, "manual", cx)).unwrap();
    wait_for_task_runs(rig.visual, "Schema drift", 1);
    let run = runs_of("Schema drift").remove(0);
    assert_eq!(run.outcome, "ok", "{run:?}");
    assert!(run.message.contains("only in the source") && run.output_path.ends_with(".sql"), "{run:?}");
    let report = std::fs::read_to_string(&run.output_path).unwrap();
    assert!(report.contains("nothing was applied") && report.contains("only in the source: only_source") && report.contains("only in the target: old_table"), "{report}");
    assert!(report.contains("CREATE TABLE") || report.contains("ALTER TABLE"), "the script that would make the target like the source is in it: {report}");
    assert!(rig.ran.lock().unwrap().is_empty(), "a compare task applies nothing: {:?}", rig.ran.lock().unwrap());
}

