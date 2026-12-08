//! The Indexes folder of a MongoDB collection in the tree.
//!
//! Every collection of a connection whose driver can administer indexes expands to an "Indexes" folder (next to the "Aggregations"
//! group when the collection has saved pipelines). Both are answered by the app, not by the driver: the folder is a provider node of
//! its own kind, and its children load when it is expanded, through the call the Manage Indexes dialog makes (`list_mongo_indexes`,
//! the driver's `mongo_list_indexes`), off the UI thread, once per expansion and again after a Refresh or an index change. A row is
//! the index's name with its keys, and its unique, sparse, TTL and partial flags, at the right.
//!
//! The menu of an index row: Copy Name, Copy Definition (the index as `createIndexes` takes it, as JSON) and Drop Index, which is
//! never offered on `_id_`. Drop Index asks first and shows the command it runs; the drop is the same admin mutation the Manage
//! Indexes dialog sends, so a read-only connection refuses it the same way.

use engine_driver_api::{NavigatorNode, NavigatorPage};
use gpui::WeakEntity;
use gpui_component::menu::{PopupMenu, PopupMenuItem};

use super::mongo_admin_view::{entry_item, glyph, Entry};
use super::navigator_ui::SidebarGlyph;
use super::sidebar_names::NameStyle;
use super::*;
use crate::mongo_admin::{MongoAdminOp, MongoIndexInfo};

/// Provider kind of the Indexes folder of a collection, and the `group` marker its payload (and its rows') carries.
pub(super) const FOLDER_KIND: &str = "indexes";
/// Provider kind of one index row.
pub(super) const ITEM_KIND: &str = "index";
const FOLDER_PREFIX: &str = "idx-group:";
const ITEM_PREFIX: &str = "idx:";

/// An index row of the tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MongoIndexTarget {
    pub(super) id: NavigatorNodeId,
    pub(super) connection: String,
    pub(super) database: String,
    pub(super) collection: String,
    pub(super) name: String,
    /// The index as JSON (what Copy Definition puts on the clipboard).
    pub(super) spec: String,
}

/// The id of the Indexes folder of `collection`. Names may hold any character, so the database is length-prefixed and the parts that follow
/// it cannot be mistaken for it: `a` + `b:x` and `a:b` + `x` are different ids.
pub(super) fn folder_id(database: &str, collection: &str) -> String {
    format!("{FOLDER_PREFIX}{}:{database}:{collection}", database.len())
}

/// The id of the row of index `name` (`collection` is length-prefixed too, and the name, the last part, needs no marking).
pub(super) fn item_id(database: &str, collection: &str, name: &str) -> String {
    format!("{ITEM_PREFIX}{}:{database}:{}:{collection}:{name}", database.len(), collection.len())
}

/// The Indexes folder of `collection`.
pub(super) fn folder_node(database: &str, collection: &str) -> NavigatorNode {
    NavigatorNode {
        id: folder_id(database, collection),
        kind: FOLDER_KIND.into(),
        label: t!("sidebar.folder_indexes").into_owned(),
        subtitle: None,
        icon: None,
        has_children: true,
        payload: serde_json::json!({"database": database, "collection": collection, "group": FOLDER_KIND}),
        actions: Vec::new(),
    }
}

/// The rows of the indexes `infos` lists, in the order the server gave them.
pub(super) fn index_nodes(database: &str, collection: &str, infos: &[MongoIndexInfo]) -> Vec<NavigatorNode> {
    infos
        .iter()
        .map(|info| NavigatorNode {
            id: item_id(database, collection, &info.name),
            kind: ITEM_KIND.into(),
            label: info.name.clone(),
            subtitle: Some(detail(info)),
            icon: None,
            has_children: false,
            payload: serde_json::json!({"database": database, "collection": collection, "group": FOLDER_KIND, "index": info.name, "spec": spec_json(info)}),
            actions: Vec::new(),
        })
        .collect()
}

/// What a row says beside the name: `email:1, created:-1 · unique · TTL 3600 s`.
pub(super) fn detail(info: &MongoIndexInfo) -> String {
    let mut parts = vec![info.keys_label()];
    if info.unique {
        parts.push(t!("sidebar.mongo_index_unique").into_owned());
    }
    if info.sparse {
        parts.push(t!("sidebar.mongo_index_sparse").into_owned());
    }
    if let Some(seconds) = info.ttl_seconds {
        parts.push(t!("sidebar.mongo_index_ttl", seconds = seconds).into_owned());
    }
    if info.partial_filter.is_some() {
        parts.push(t!("sidebar.mongo_index_partial").into_owned());
    }
    parts.retain(|part| !part.is_empty());
    parts.join(" \u{00B7} ")
}

/// The index as `createIndexes` takes it: `key` in the order of its fields, then the options it has.
pub(super) fn spec_json(info: &MongoIndexInfo) -> String {
    let string = |text: &str| serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into());
    let key: Vec<String> = info
        .keys
        .iter()
        .map(|(field, kind)| {
            // A direction is a number, a special index (text, hashed, 2dsphere) a string.
            let value = if kind.parse::<i64>().is_ok() { kind.clone() } else { string(kind) };
            format!("{}: {value}", string(field))
        })
        .collect();
    let mut lines = vec![format!("  \"key\": {{ {} }}", key.join(", ")), format!("  \"name\": {}", string(&info.name))];
    if info.unique {
        lines.push("  \"unique\": true".into());
    }
    if info.sparse {
        lines.push("  \"sparse\": true".into());
    }
    if let Some(seconds) = info.ttl_seconds {
        lines.push(format!("  \"expireAfterSeconds\": {seconds}"));
    }
    if let Some(filter) = &info.partial_filter {
        lines.push(format!("  \"partialFilterExpression\": {}", serde_json::to_string(filter).unwrap_or_else(|_| "{}".into())));
    }
    format!("{{\n{}\n}}", lines.join(",\n"))
}

/// The shell command Drop Index runs, as the confirmation shows it.
pub(super) fn drop_command(collection: &str, name: &str) -> String {
    let string = |text: &str| serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into());
    let plain = collection.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && collection.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if plain {
        format!("db.{collection}.dropIndex({})", string(name))
    } else {
        format!("db.getCollection({}).dropIndex({})", string(collection), string(name))
    }
}

impl AppRoot {
    /// Whether the collections of `connection` list their indexes in the tree: a MongoDB connection whose driver advertises index
    /// administration (the call that lists them is part of it).
    pub(super) fn mongo_indexes_listed(&self, connection: &str) -> bool {
        self.is_mongo_connection(connection) && self.mongo_admin_caps(connection).indexes
    }

    /// The Indexes folder of a collection, when its connection lists indexes (else nothing).
    pub(super) fn index_folder_nodes(&self, connection: &str, database: &str, collection: &str) -> Vec<NavigatorNode> {
        if self.mongo_indexes_listed(connection) {
            vec![folder_node(database, collection)]
        } else {
            Vec::new()
        }
    }

    /// Whether the row `id` is a collection of a MongoDB connection.
    pub(super) fn is_mongo_collection_row(&self, id: &NavigatorNodeId) -> bool {
        self.navigator.provider_node(id).is_some_and(|node| node.kind == "collection") && self.mongo_node_target(id).is_some()
    }

    /// The collections of `database` that are loaded can be expanded to their Indexes folder.
    pub(super) fn mark_collections_expandable(&mut self, connection: &str, database: &str) {
        if !self.mongo_indexes_listed(connection) {
            return;
        }
        for (id, _) in self.navigator.provider_collection_nodes(connection, database) {
            self.navigator.set_provider_has_children(&id, true);
        }
        self.navigator_ui.generation = self.navigator.generation();
    }

    /// The index row `id` stands for.
    pub(super) fn mongo_index_target(&self, id: &NavigatorNodeId) -> Option<MongoIndexTarget> {
        let NavigatorNodeId::Provider { connection, .. } = id else { return None };
        let node = self.navigator.provider_node(id).filter(|node| node.kind == ITEM_KIND)?;
        let text = |key: &str| node.payload.get(key).and_then(serde_json::Value::as_str).map(str::to_owned);
        Some(MongoIndexTarget { id: id.clone(), connection: connection.clone(), database: text("database")?, collection: text("collection")?, name: text("index")?, spec: text("spec")? })
    }

    /// The `(database, collection)` whose Indexes folder `request` loads.
    fn mongo_index_folder_of(request: &LoadRequest) -> Option<(String, String)> {
        let LoadRequest::Provider { parent: Some(parent), payload: Some(payload), .. } = request else { return None };
        if !parent.starts_with(FOLDER_PREFIX) || payload.get("group").and_then(serde_json::Value::as_str) != Some(FOLDER_KIND) {
            return None;
        }
        let text = |key: &str| payload.get(key).and_then(serde_json::Value::as_str).map(str::to_owned);
        Some((text("database")?, text("collection")?))
    }

    /// Whether `request` is the load of an Indexes folder (the aggregation list of the collections must not answer it).
    pub(super) fn is_mongo_index_folder_load(request: &LoadRequest) -> bool {
        Self::mongo_index_folder_of(request).is_some()
    }

    /// Loads the Indexes folder `request` asks for. `false`: it is not one.
    pub(super) fn load_mongo_index_folder(&mut self, request: &LoadRequest, generation: u64, cx: &mut Context<Self>) -> bool {
        let Some((database, collection)) = Self::mongo_index_folder_of(request) else { return false };
        let request = request.clone();
        let connection = request.connection_id();
        let (listed_database, listed_collection) = (database.clone(), collection.clone());
        self.list_mongo_indexes(
            &connection,
            &database,
            &collection,
            Box::new(move |this, result, cx| {
                let page = result.map(|infos| NavigatorPage { nodes: index_nodes(&listed_database, &listed_collection, &infos), next_cursor: None });
                this.navigator.apply_provider_page(&request, generation, page);
                this.navigator_ui.generation = this.navigator.generation();
                this.continue_sidebar_locate(cx);
                this.continue_tree_restore(&request.connection_id(), cx);
                cx.notify();
            }),
            cx,
        );
        true
    }

    /// The Indexes folder of a collection lists its indexes again where it stands, when it was ever opened.
    pub(super) fn refresh_mongo_index_folder(&mut self, connection: &str, database: &str, collection: &str, cx: &mut Context<Self>) {
        let Some((owner, _)) = self.navigator.provider_collection_nodes(connection, database).into_iter().find(|(_, name)| name == collection) else { return };
        let folder = crate::navigator::provider_child_id(&owner, &folder_id(database, collection));
        let Some(request) = self.navigator.reload_children(&folder) else { return };
        self.navigator_ui.generation = self.navigator.generation();
        if self.scenario_ui.service.is_some() {
            self.dispatch_scenario_load(request, cx);
        } else {
            self.ensure_connected_then_load(request, cx);
        }
    }

    /// Copy Definition.
    pub(super) fn copy_mongo_index_definition(&mut self, target: &MongoIndexTarget, cx: &mut Context<Self>) {
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(target.spec.clone()));
    }

    /// Drop Index: asks first, showing the command; then the admin mutation of the Manage Indexes dialog runs.
    pub(super) fn confirm_drop_mongo_index(&mut self, target: MongoIndexTarget, window: &mut Window, cx: &mut Context<Self>) {
        if target.name == "_id_" {
            return;
        }
        let root = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let (root, target) = (root.clone(), target.clone());
            let command = drop_command(&target.collection, &target.name);
            let prompt = t!("sidebar.mongo_index_drop_prompt", name = target.name, database = target.database, collection = target.collection).into_owned();
            dialog
                .title(t!("menu.drop_index"))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(div().text_size(px(12.0)).child(prompt))
                        .child(
                            div()
                                .debug_selector(|| "mongo-index-drop-command".into())
                                .p(px(8.0))
                                .rounded(px(4.0))
                                .border_1()
                                .border_color(theme::border())
                                .bg(theme::surface())
                                .font_family("Menlo")
                                .text_size(px(12.0))
                                .child(command),
                        ),
                )
                .button_props(gpui_component::dialog::DialogButtonProps::default().ok_text(t!("menu.drop_index")))
                .confirm()
                .on_ok(move |_, _, cx| {
                    let target = target.clone();
                    let _ = root.update(cx, |this, cx| this.drop_mongo_index(target, cx));
                    true
                })
        });
    }

    fn drop_mongo_index(&mut self, target: MongoIndexTarget, cx: &mut Context<Self>) {
        let op = MongoAdminOp::DropIndex { collection: target.collection.clone(), name: target.name.clone() };
        self.run_mongo_admin(
            &target.connection,
            &target.database,
            op,
            Box::new(|this, result, cx| {
                if let Err(error) = result {
                    this.sidebar.notice = Some(error);
                    cx.notify();
                }
            }),
            cx,
        );
        cx.notify();
    }
}

/// The menu of an index row.
pub(super) fn build_mongo_index_menu(menu: PopupMenu, root: WeakEntity<AppRoot>, target: MongoIndexTarget) -> PopupMenu {
    let copy_name = {
        let (root, id) = (root.clone(), target.id.clone());
        menu.item(
            PopupMenuItem::element(|_, _| div().id("sidebar-menu-copy-name").debug_selector(|| "sidebar-menu-copy-name".to_string()).child(t!("menu.copy_name")))
                .icon(glyph(SidebarGlyph::Copy))
                .on_click(move |_, _, app| {
                    let _ = root.update(app, |this, cx| {
                        this.copy_navigator_names(std::slice::from_ref(&id), NameStyle::Plain, cx);
                    });
                }),
        )
    };
    let definition = {
        let (root, target) = (root.clone(), target.clone());
        entry_item(
            Entry { selector: "mongo-index-menu-copy-definition", label: t!("sidebar.copy_definition"), icon: glyph(SidebarGlyph::Copy), disabled: None, destructive: false },
            move |_, app| {
                let _ = root.update(app, |this, cx| this.copy_mongo_index_definition(&target, cx));
            },
        )
    };
    let menu = copy_name.item(definition);
    if target.name == "_id_" {
        return menu;
    }
    let drop = {
        let (root, target) = (root, target);
        entry_item(
            Entry { selector: "mongo-index-menu-drop", label: t!("menu.drop_index"), icon: glyph(SidebarGlyph::Trash), disabled: None, destructive: true },
            move |window, app| {
                let target = target.clone();
                let _ = root.update(app, |this, cx| this.confirm_drop_mongo_index(target, window, cx));
            },
        )
    };
    menu.separator().item(drop)
}

/// The menu of the Indexes folder: Refresh.
pub(super) fn build_mongo_index_folder_menu(menu: PopupMenu, root: WeakEntity<AppRoot>, connection: String, database: String, collection: String) -> PopupMenu {
    menu.item(PopupMenuItem::new(t!("menu.refresh")).icon(menu_icon(Lucide::RefreshCw)).on_click(move |_, _, app| {
        let _ = root.update(app, |this, cx| this.refresh_mongo_index_folder(&connection, &database, &collection, cx));
    }))
}
