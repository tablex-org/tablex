// Virtual keys in the visual sweep (`TABLEX_SWEEP_FILTER=virtual-keys scripts/ui-sweep.sh`): the "Virtual Keys…" dialog of the
// Postgres fixture's `orders` (with two keys declared, the foreign key form), the grid of `orders` made keyless and edited by a
// virtual key, and the Apply dialog that says the key is virtual. Fixture data only.

/// `orders` opened in a table-data tab, its real primary key taken away (the table is keyless) and two virtual keys declared on it:
/// a unique one on `name`, and a foreign key from `status` to `customers (name)`.
fn sweep_virtual_orders(c: &mut SweepCapture) {
    use engine_storage::virtual_keys::{Kind, VirtualKey};
    sweep_open_orders(c);
    c.with_app(|this, _, cx| {
        let tab = this.active_id();
        let (connection, database, schema) = {
            let target = this.workspace.tab(tab).expect("the orders tab");
            (target.connection_id.clone(), target.database.clone(), target.schema.clone().unwrap_or_default())
        };
        let runtime = this.workspace.runtime_mut(tab).expect("the runtime");
        let mut columns = std::mem::take(&mut runtime.structure_columns);
        columns.iter_mut().for_each(|column| column.primary_key = false);
        runtime.set_structure_columns(columns);
        let key = |kind: Kind, columns: &[&str], target: Option<(&str, &str)>| VirtualKey {
            id: 0,
            database: database.clone(),
            schema: schema.clone(),
            table: "orders".into(),
            kind,
            name: "vk_orders".into(),
            columns: columns.iter().map(|name| (*name).to_owned()).collect(),
            ref_database: target.map(|_| database.clone()).unwrap_or_default(),
            ref_schema: target.map(|_| schema.clone()).unwrap_or_default(),
            ref_table: target.map(|(table, _)| table.to_owned()).unwrap_or_default(),
            ref_columns: target.map(|(_, column)| vec![column.to_owned()]).unwrap_or_default(),
        };
        this.add_virtual_key(&connection, key(Kind::Unique, &["name"], None), cx);
        this.add_virtual_key(&connection, key(Kind::Foreign, &["status"], Some(("customers", "name"))), cx);
    });
    c.settle();
}

fn sweep_virtual_keys(c: &mut SweepCapture, what: &'static str) -> Result<(), String> {
    use engine_storage::virtual_keys::Kind;
    let name = c.name.clone();
    sweep_virtual_orders(c);
    match what {
        "dialog" | "foreign" => {
            let dialog = c.with_app(|this, window, cx| {
                let node = NavigatorNodeId::Object { connection: crate::ui_fixture::POSTGRES_ID.into(), database: "warehouse".into(), schema: "public".into(), object: "orders".into() };
                let origin = this.object_origin(&node).expect("the orders row");
                this.open_virtual_keys_dialog(origin, window, cx)
            });
            c.settle();
            if what == "foreign" {
                // Not inside the app's own update: the dialog asks the app for the target's tables.
                c.cx.update_window(c.handle, |_, window, app| dialog.update(app, |dialog, cx| dialog.choose_kind_for_test(Kind::Foreign, window, cx))).expect("the window is open");
                c.settle();
            }
        }
        _ => {
            // A cell of `status` edited by the virtual key; `apply` also opens the Apply dialog.
            c.with_app(|this, window, cx| {
                let tab = this.active_id();
                this.begin_inline_edit(tab, 1, 2, window, cx);
            });
            c.settle();
            c.with_app(|this, window, cx| {
                let editor = this.av().grid_ui.inline_edit.as_ref().expect("the inline editor opens").editor.clone();
                editor.as_input().expect("a short value uses the single-line input").update(cx, |state, cx| state.set_value("shipped", window, cx));
                this.commit_inline_edit(this.active_id(), InlineEditExit::Submit, Some(window), cx);
            });
            c.settle();
            if what == "apply" {
                c.with_app(|this, window, cx| this.confirm_apply_sql_changes(this.active_id(), window, cx));
                c.settle();
            }
        }
    }
    c.shot_all(&name)
}
