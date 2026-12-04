//! Persisted state of one diagram: the entity positions the user dragged and
//! the D2 annotations (logical relationships, ignored suggestions, notes,
//! groups, entity colors).
//!
//! One row per diagram in the app database (`<app data dir>/tablex.db`, document kind `diagram`,
//! see [`engine_storage::documents`]), named after a hash of the diagram key (connection id +
//! database + schema, plus the focus table for table diagrams), so a write only rewrites the
//! diagram it belongs to. The key is stored inside the document too (readable, and a hash
//! collision cannot hand out foreign data). Before the database each diagram was a file
//! `<app data dir>/diagrams/<hash>.json`: the first use moves those in and leaves them as they
//! were (they are not written any more).
//!
//! Forward compatibility: every struct is `#[serde(default)]`, so a field a
//! later phase adds (logical foreign keys, notes, colors, layers, ...) is
//! missing in older files and defaults; fields this build does not know are
//! kept in `extra` and written back, so an older build never drops them. A
//! file with a newer `version` than [`SavedDiagram::VERSION`] is left alone
//! ([`StoreError::Newer`]): it is neither applied nor overwritten.
//!
//! All I/O here is blocking; callers run it on the background executor.

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;

use engine_storage::documents::{self, DIAGRAM, NAMED_DIAGRAM};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::annotations::{Annotations, Group, IgnoredLink, LogicalRelation, Note, Rgb, SavedColor, TableKey};
use super::layout::{DiagramLayout, DiagramPoint};
use super::model::{DiagramGraph, TableRef};
use crate::sql_ddl::draft::Draft;
use crate::sql_ddl::Change;

/// Identity of a diagram. `table` is the focus table of a table diagram and
/// `None` for a whole-schema diagram.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::app) struct DiagramKey {
    pub(in crate::app) connection: String,
    pub(in crate::app) database: String,
    pub(in crate::app) schema: Option<String>,
    pub(in crate::app) table: Option<String>,
    /// The id of a named (free-form) diagram of the connection; `database` and `schema` are empty
    /// then. Left out of the stored key when `None`, so the hash of every other key is what it was.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::app) named: Option<String>,
}

/// A table of a named diagram (the diagram's own list: it shows these and only these).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::app) struct Member {
    pub(in crate::app) database: String,
    pub(in crate::app) schema: Option<String>,
    pub(in crate::app) table: String,
}

impl Member {
    pub(in crate::app) fn of(table: &TableRef) -> Self {
        Self { database: table.database.clone(), schema: table.schema.clone(), table: table.table.clone() }
    }

    pub(in crate::app) fn table_ref(&self) -> TableRef {
        TableRef { database: self.database.clone(), schema: self.schema.clone(), table: self.table.clone() }
    }
}

/// The database and schema a named diagram edits in: where its new tables go.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::app) struct Home {
    pub(in crate::app) database: String,
    pub(in crate::app) schema: Option<String>,
}

/// A saved entity position. Entities are matched by table identity, never by
/// index, so a changed table set cannot shift positions onto other tables.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::app) struct SavedEntity {
    pub(in crate::app) schema: Option<String>,
    pub(in crate::app) table: String,
    pub(in crate::app) x: f32,
    pub(in crate::app) y: f32,
    /// Fields written by newer builds (per-entity color, note, layer, ...).
    #[serde(flatten)]
    pub(in crate::app) extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::app) struct SavedDiagram {
    pub(in crate::app) version: u32,
    pub(in crate::app) key: DiagramKey,
    /// Positions the user chose (dragged, or restored from here); entities
    /// without an entry keep their automatic place.
    pub(in crate::app) entities: Vec<SavedEntity>,
    /// D2: logical (user-declared) relationships.
    pub(in crate::app) relations: Vec<LogicalRelation>,
    /// D2: dismissed relationship suggestions.
    pub(in crate::app) ignored: Vec<IgnoredLink>,
    /// D2: sticky notes.
    pub(in crate::app) notes: Vec<Note>,
    /// D2: named, colored groups of entities.
    pub(in crate::app) groups: Vec<Group>,
    /// D2: entity header colors.
    pub(in crate::app) colors: Vec<SavedColor>,
    /// D3: structure changes not applied to the database yet (the pending
    /// change-set of this diagram).
    pub(in crate::app) draft: Vec<Change>,
    /// D3: the changes an apply was running when the document was last written (empty when
    /// none is): what is still here after a crash is checked against the catalog on load.
    pub(in crate::app) applying: Vec<Change>,
    /// D3: tables removed from this diagram (the view only).
    pub(in crate::app) removed: Vec<TableKey>,
    /// Named diagrams: the name, the tables and where new tables go. Only [`LayoutStore::update_named`]
    /// changes them (a save of the view keeps what is stored), so a table added while the view is
    /// open is never lost to a save that began before it.
    pub(in crate::app) name: String,
    pub(in crate::app) members: Vec<Member>,
    pub(in crate::app) home: Option<Home>,
    /// Top-level fields written by newer builds.
    #[serde(flatten)]
    pub(in crate::app) extra: BTreeMap<String, serde_json::Value>,
}

impl Default for SavedDiagram {
    fn default() -> Self {
        Self {
            version: Self::VERSION,
            key: DiagramKey::default(),
            entities: Vec::new(),
            relations: Vec::new(),
            ignored: Vec::new(),
            notes: Vec::new(),
            groups: Vec::new(),
            colors: Vec::new(),
            draft: Vec::new(),
            applying: Vec::new(),
            removed: Vec::new(),
            name: String::new(),
            members: Vec::new(),
            home: None,
            extra: BTreeMap::new(),
        }
    }
}

impl SavedDiagram {
    /// Schema version this build reads and writes.
    pub(in crate::app) const VERSION: u32 = 1;

    /// This diagram with the positions of `graph`'s entities under `layout`.
    /// Everything else, including per-entity fields this build does not know,
    /// is carried over from `self`.
    pub(in crate::app) fn with_positions(self, graph: &DiagramGraph, layout: &DiagramLayout) -> Self {
        self.with_entities(graph, layout, |_| true)
    }

    /// Like [`Self::with_positions`] for the entities `keep` accepts only: the
    /// ones the user placed, so automatic places are never frozen into the file.
    fn with_entities(mut self, graph: &DiagramGraph, layout: &DiagramLayout, keep: impl Fn(usize) -> bool) -> Self {
        let mut previous: std::collections::HashMap<(Option<String>, String), BTreeMap<String, serde_json::Value>> =
            self.entities.drain(..).map(|e| ((e.schema, e.table), e.extra)).collect();
        self.version = Self::VERSION;
        self.entities = graph
            .entities
            .iter()
            .zip(&layout.rects)
            .enumerate()
            .filter(|(index, _)| keep(*index))
            .map(|(_, (entity, rect))| SavedEntity {
                extra: previous.remove(&(entity.table.schema.clone(), entity.table.table.clone())).unwrap_or_default(),
                schema: entity.table.schema.clone(),
                table: entity.table.table.clone(),
                x: rect.x,
                y: rect.y,
            })
            .collect();
        self
    }

    /// The whole document: the positions of the entities with `pinned[i]`
    /// and the annotations.
    pub(in crate::app) fn with_document(
        self,
        graph: &DiagramGraph,
        layout: &DiagramLayout,
        pinned: &[bool],
        annotations: &Annotations,
        draft: &Draft,
    ) -> Self {
        self.with_entities(graph, layout, |index| pinned.get(index).copied().unwrap_or(false))
            .with_annotations(annotations)
            .with_draft(draft)
    }

    /// This diagram with `annotations` in place of the saved ones.
    pub(in crate::app) fn with_annotations(mut self, annotations: &Annotations) -> Self {
        self.relations = annotations.relations.clone();
        self.ignored = annotations.ignored.clone();
        self.notes = annotations.notes.clone();
        self.groups = annotations.groups.clone();
        self.removed = annotations.removed.clone();
        self.colors = annotations
            .colors
            .iter()
            .map(|(table, color)| SavedColor { schema: table.schema.clone(), table: table.table.clone(), color: color.hex() })
            .collect();
        self
    }

    /// This diagram with `draft` as its pending structure changes.
    pub(in crate::app) fn with_draft(mut self, draft: &Draft) -> Self {
        self.draft = draft.changes.clone();
        self
    }

    /// This diagram with the changes an apply is running (`&[]`: none).
    pub(in crate::app) fn with_applying(mut self, changes: &[Change]) -> Self {
        self.applying = changes.to_vec();
        self
    }

    /// The saved pending structure changes.
    pub(in crate::app) fn draft(&self) -> Draft {
        Draft::from_changes(self.draft.clone())
    }

    /// The saved annotations. Colors that are not `#rrggbb` are dropped.
    pub(in crate::app) fn annotations(&self) -> Annotations {
        Annotations {
            relations: self.relations.clone(),
            ignored: self.ignored.clone(),
            notes: self.notes.clone(),
            groups: self.groups.clone(),
            removed: self.removed.clone(),
            colors: self
                .colors
                .iter()
                .filter_map(|c| {
                    let color = Rgb::parse(&c.color)?;
                    Some((TableKey { schema: c.schema.clone(), table: c.table.clone() }, color))
                })
                .collect(),
        }
    }

    /// A table the database renamed: its saved position follows.
    pub(in crate::app) fn rename_table(&mut self, from: &TableKey, to: &TableKey) {
        for entity in &mut self.entities {
            if entity.schema == from.schema && entity.table == from.table {
                entity.schema = to.schema.clone();
                entity.table = to.table.clone();
            }
        }
    }

    /// Adds the tables `add` that are not members yet; returns whether anything was added. The home
    /// of the diagram is the namespace of its first table.
    pub(in crate::app) fn add_members(&mut self, add: &[Member]) -> bool {
        let before = self.members.len();
        for member in add {
            if !self.members.contains(member) {
                self.members.push(member.clone());
            }
        }
        if self.home.is_none() {
            self.home = self.members.first().map(|first| Home { database: first.database.clone(), schema: first.schema.clone() });
        }
        self.members.len() != before
    }

    /// Takes the tables `remove` out of the members (their positions and annotations stay in the
    /// document: the table comes back where it was when it is added again).
    pub(in crate::app) fn remove_members(&mut self, remove: &[Member]) -> bool {
        let before = self.members.len();
        self.members.retain(|member| !remove.contains(member));
        self.members.len() != before
    }

    /// A member the database renamed.
    pub(in crate::app) fn rename_member(&mut self, from: &Member, to: &Member) {
        if let Some(member) = self.members.iter_mut().find(|member| *member == from) {
            *member = to.clone();
        }
    }

    /// The same diagram without any saved position (Re-layout).
    pub(in crate::app) fn without_positions(mut self) -> Self {
        self.entities.clear();
        self
    }

    /// Nothing left worth a file: no position, no annotation, no field of a
    /// newer build.
    pub(in crate::app) fn is_blank(&self) -> bool {
        self.entities.is_empty() && self.annotations().is_empty() && self.draft.is_empty() && self.applying.is_empty()
            && self.name.is_empty()
            && self.members.is_empty()
            && self.extra.is_empty()
    }

    /// A new diagram for `key` holding the positions of `layout`.
    pub(in crate::app) fn capture(key: &DiagramKey, graph: &DiagramGraph, layout: &DiagramLayout) -> Self {
        Self { key: key.clone(), ..Self::default() }.with_positions(graph, layout)
    }

    /// Moves the entities of `layout` that have a saved position there.
    /// Returns how many matched; entries of tables that are gone, and
    /// non-finite coordinates, are ignored.
    pub(in crate::app) fn apply(&self, graph: &DiagramGraph, layout: &mut DiagramLayout) -> usize {
        self.apply_entities(graph, layout).len()
    }

    /// [`Self::apply`], returning the indices of the entities it moved.
    pub(in crate::app) fn apply_entities(&self, graph: &DiagramGraph, layout: &mut DiagramLayout) -> Vec<usize> {
        let saved: std::collections::HashMap<(&Option<String>, &str), DiagramPoint> = self
            .entities
            .iter()
            .filter(|e| e.x.is_finite() && e.y.is_finite())
            .map(|e| ((&e.schema, e.table.as_str()), DiagramPoint { x: e.x, y: e.y }))
            .collect();
        let mut applied = Vec::new();
        for (index, (entity, rect)) in graph.entities.iter().zip(layout.rects.iter_mut()).enumerate() {
            let TableRef { schema, table, .. } = &entity.table;
            if let Some(at) = saved.get(&(schema, table.as_str())) {
                (rect.x, rect.y) = (at.x, at.y);
                applied.push(index);
            }
        }
        applied
    }
}

/// Why a diagram file could not be read or written.
#[derive(Debug)]
pub(in crate::app) enum StoreError {
    Io(io::Error),
    /// Not valid diagram JSON (a hand edit or a torn write).
    Corrupt(serde_json::Error),
    /// Written by a newer build; left untouched.
    Newer(u32),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(f, "{error}"),
            Self::Corrupt(error) => write!(f, "unreadable diagram layout: {error}"),
            Self::Newer(version) => write!(
                f,
                "diagram layout version {version} is newer than this build supports ({})",
                SavedDiagram::VERSION
            ),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<io::Error> for StoreError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// The diagrams of one app database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct LayoutStore {
    db: PathBuf,
}

impl LayoutStore {
    /// The store of the database `tablex.db` in `dir` (a folder of its own in tests).
    pub(in crate::app) fn new(dir: PathBuf) -> Self {
        Self { db: dir.join(engine_storage::app_db::FILE_NAME) }
    }

    /// The store of the app's own database, `<app data dir>/tablex.db`.
    pub(in crate::app) fn default_location() -> Option<Self> {
        Some(Self { db: engine_storage::app_db::default_path() })
    }

    /// The name of the document of `key`: the first 24 hex digits of the hash of the key (the
    /// name the diagram's file had).
    pub(in crate::app) fn name(&self, key: &DiagramKey) -> String {
        let identity = serde_json::to_vec(key).unwrap_or_default();
        let digest = Sha256::digest(identity);
        hex::encode(&digest[..12])
    }

    /// The document of `key`: kind and name. A named diagram is stored under its id.
    fn doc(&self, key: &DiagramKey) -> (&'static str, String) {
        match &key.named {
            Some(id) => (NAMED_DIAGRAM, id.clone()),
            None => (DIAGRAM, self.name(key)),
        }
    }

    /// `Ok(None)` when nothing was saved yet.
    pub(in crate::app) fn load(&self, key: &DiagramKey) -> Result<Option<SavedDiagram>, StoreError> {
        let (kind, name) = self.doc(key);
        let Some(text) = documents::get(&self.db, kind, &name).map_err(io::Error::other)? else {
            return Ok(None);
        };
        let saved: SavedDiagram = serde_json::from_str(&text).map_err(StoreError::Corrupt)?;
        if saved.version > SavedDiagram::VERSION {
            return Err(StoreError::Newer(saved.version));
        }
        // A colliding hash must not hand out another diagram's positions.
        Ok((saved.key == *key).then_some(saved))
    }

    /// Writes `diagram` in one transaction, so a crash never leaves a torn document. Refuses to
    /// replace a newer build's document.
    pub(in crate::app) fn save(&self, key: &DiagramKey, diagram: &SavedDiagram) -> Result<(), StoreError> {
        let _guard = key.named.as_ref().map(|_| named_lock());
        let stored = match self.load(key) {
            Err(newer @ StoreError::Newer(_)) => return Err(newer),
            Ok(stored) => stored,
            Err(_) => None,
        };
        let (kind, name) = self.doc(key);
        let mut diagram = diagram.clone();
        if key.named.is_some() {
            // A named diagram exists only through `create_named`, and its name and tables are
            // changed through `update_named` alone: a save of the view keeps what is stored (and
            // never brings a deleted diagram back).
            let Some(stored) = stored else { return Ok(()) };
            (diagram.name, diagram.members, diagram.home) = (stored.name, stored.members, stored.home);
        }
        let data = serde_json::to_string_pretty(&diagram).map_err(StoreError::Corrupt)?;
        documents::put(&self.db, kind, &name, &data).map_err(io::Error::other)?;
        Ok(())
    }

    /// Deletes the saved positions (Re-layout). Nothing saved is fine. A named diagram is never
    /// forgotten here: [`Self::delete_named`] removes it.
    pub(in crate::app) fn forget(&self, key: &DiagramKey) -> Result<(), StoreError> {
        if key.named.is_some() {
            return Ok(());
        }
        let (kind, name) = self.doc(key);
        documents::delete(&self.db, kind, &name).map_err(io::Error::other)?;
        Ok(())
    }

    // ---- named diagrams ----

    /// Every named diagram, ordered by name (case-insensitive), then id. A document this build
    /// cannot read (damaged, or written by a newer build) is left out and left alone.
    pub(in crate::app) fn list_named(&self) -> Result<Vec<NamedDiagram>, StoreError> {
        let rows = documents::list(&self.db, NAMED_DIAGRAM).map_err(io::Error::other)?;
        let mut found: Vec<NamedDiagram> = rows
            .into_iter()
            .filter_map(|(id, text)| {
                let saved: SavedDiagram = serde_json::from_str(&text).ok()?;
                (saved.version <= SavedDiagram::VERSION && saved.key.named.as_deref() == Some(id.as_str())).then(|| NamedDiagram::of(id, &saved))
            })
            .collect();
        sort_named(&mut found);
        Ok(found)
    }

    /// Stores a new named diagram (its tables, if it has any, with it).
    pub(in crate::app) fn insert_named(&self, diagram: &NamedDiagram) -> Result<(), StoreError> {
        let saved = SavedDiagram {
            key: diagram.key(),
            name: diagram.name.clone(),
            members: diagram.members.clone(),
            home: diagram.home.clone(),
            ..SavedDiagram::default()
        };
        let _guard = named_lock();
        let data = serde_json::to_string_pretty(&saved).map_err(StoreError::Corrupt)?;
        documents::put(&self.db, NAMED_DIAGRAM, &diagram.id, &data).map_err(io::Error::other)?;
        Ok(())
    }

    /// Changes the named diagram `id` with `change` in one step (nothing happens when it is gone or
    /// written by a newer build). Returns the diagram as it is stored afterwards.
    pub(in crate::app) fn update_named(&self, id: &str, change: impl FnOnce(&mut SavedDiagram)) -> Result<Option<NamedDiagram>, StoreError> {
        let _guard = named_lock();
        let Some(text) = documents::get(&self.db, NAMED_DIAGRAM, id).map_err(io::Error::other)? else {
            return Ok(None);
        };
        let mut saved: SavedDiagram = serde_json::from_str(&text).map_err(StoreError::Corrupt)?;
        if saved.version > SavedDiagram::VERSION {
            return Err(StoreError::Newer(saved.version));
        }
        change(&mut saved);
        let data = serde_json::to_string_pretty(&saved).map_err(StoreError::Corrupt)?;
        documents::put(&self.db, NAMED_DIAGRAM, id, &data).map_err(io::Error::other)?;
        Ok(Some(NamedDiagram::of(id.to_owned(), &saved)))
    }

    /// A copy of the named diagram `id` as `copy` under `name`: its tables, positions and
    /// annotations, not its pending structure changes (they belong to the one that was staged).
    pub(in crate::app) fn duplicate_named(&self, id: &str, copy: &str, name: &str) -> Result<Option<NamedDiagram>, StoreError> {
        let _guard = named_lock();
        let Some(text) = documents::get(&self.db, NAMED_DIAGRAM, id).map_err(io::Error::other)? else {
            return Ok(None);
        };
        let mut saved: SavedDiagram = serde_json::from_str(&text).map_err(StoreError::Corrupt)?;
        if saved.version > SavedDiagram::VERSION {
            return Err(StoreError::Newer(saved.version));
        }
        let copy = copy.to_owned();
        saved.key.named = Some(copy.clone());
        saved.name = name.to_owned();
        saved.draft.clear();
        saved.applying.clear();
        let data = serde_json::to_string_pretty(&saved).map_err(StoreError::Corrupt)?;
        documents::put(&self.db, NAMED_DIAGRAM, &copy, &data).map_err(io::Error::other)?;
        Ok(Some(NamedDiagram::of(copy, &saved)))
    }

    /// Deletes the named diagram `id` (its layout and annotations go with it; the tables stay on the
    /// server). Whether there was one.
    pub(in crate::app) fn delete_named(&self, id: &str) -> Result<bool, StoreError> {
        let _guard = named_lock();
        documents::delete(&self.db, NAMED_DIAGRAM, id).map_err(|error| StoreError::Io(io::Error::other(error)))
    }

    /// The stored text of `key`, as it is (tests).
    #[cfg(test)]
    pub(in crate::app) fn raw(&self, key: &DiagramKey) -> Option<String> {
        let (kind, name) = self.doc(key);
        documents::get(&self.db, kind, &name).unwrap()
    }

    /// Stores `text` as the document of `key` without looking at it (tests: a newer build's, a
    /// hand-edited, a torn one).
    #[cfg(test)]
    pub(in crate::app) fn put_raw(&self, key: &DiagramKey, text: &str) {
        let (kind, name) = self.doc(key);
        documents::put(&self.db, kind, &name, text).unwrap();
    }

    /// How many diagrams are stored (tests).
    #[cfg(test)]
    pub(in crate::app) fn count(&self) -> usize {
        documents::count(&self.db, DIAGRAM).unwrap()
    }
}

/// Serializes the read-modify-write of the named diagrams (the view saves and the app edits the
/// name and tables, both off the UI thread).
fn named_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A fresh id for a named diagram: 12 random hex digits.
pub(in crate::app) fn new_id() -> String {
    hex::encode(&uuid::Uuid::new_v4().as_bytes()[..6])
}

/// What the app keeps in memory of a named diagram: enough to list it, open it and fetch its
/// tables. The positions and annotations stay in the document, with the view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct NamedDiagram {
    pub(in crate::app) id: String,
    pub(in crate::app) connection: String,
    pub(in crate::app) name: String,
    pub(in crate::app) members: Vec<Member>,
    pub(in crate::app) home: Option<Home>,
}

impl NamedDiagram {
    /// A new, empty diagram of `connection`.
    pub(in crate::app) fn new(connection: &str, name: &str, home: Option<Home>) -> Self {
        Self { id: new_id(), connection: connection.to_owned(), name: name.to_owned(), members: Vec::new(), home }
    }

    fn of(id: String, saved: &SavedDiagram) -> Self {
        Self { id, connection: saved.key.connection.clone(), name: saved.name.clone(), members: saved.members.clone(), home: saved.home.clone() }
    }

    /// The key of the diagram's document.
    pub(in crate::app) fn key(&self) -> DiagramKey {
        DiagramKey { connection: self.connection.clone(), named: Some(self.id.clone()), ..DiagramKey::default() }
    }
}

/// The name of a diagram that is not one of `taken` (case-insensitive): `base`, else `base 2`, `base 3`...
pub(in crate::app) fn unique_name<'a>(base: &str, taken: impl Iterator<Item = &'a str>) -> String {
    let taken: Vec<&str> = taken.collect();
    let free = |candidate: &str| !taken.iter().any(|name| name.eq_ignore_ascii_case(candidate));
    if free(base) {
        return base.to_owned();
    }
    (2..).map(|n| format!("{base} {n}")).find(|candidate| free(candidate)).unwrap_or_default()
}

/// Orders diagrams for a list: by name without regard to case, then id.
pub(in crate::app) fn sort_named(list: &mut [NamedDiagram]) {
    list.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then_with(|| a.id.cmp(&b.id)));
}

/// How many diagrams the database in `dir` holds (0 when there is none yet; tests).
#[cfg(test)]
pub(in crate::app) fn stored_diagrams(dir: &std::path::Path) -> usize {
    let db = dir.join(engine_storage::app_db::FILE_NAME);
    if db.exists() {
        documents::count(&db, DIAGRAM).unwrap()
    } else {
        0
    }
}
