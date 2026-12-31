//! How date-times read in a result's grid, display only: the per-column format of a table's
//! integer (epoch) and date-time columns ("Show as Date-Time…" / "Time Zone…" in the column header
//! menu), and the "Show date-times in" / pattern settings with the connection's own override.
//!
//! The raw value is never touched: editing a cell shows and edits what the database holds, copy and
//! export use the raw text, sorting and filtering run on the database. The grid page converts
//! lazily, one visible cell at a time, through a [`TimeColumns`] this module builds once per result
//! (`apply_time_display`) with every zone already looked up.
//!
//! A column's format is saved per connection, database, schema, table and column name: one document
//! of the kind `column-time` per connection in the app database (see
//! [`engine_storage::documents`]). Fields this build does not know are kept and written back; a
//! document of a newer version, or one that cannot be read, is left as it is (nothing is saved over it).

use super::*;
use crate::grid::GridSource as _;
use crate::settings::connection::OverrideValue;
use crate::time_zone::{self, Pattern, Resolved, TimeColumns, TimeFormat, TimeKind, Zone};
use engine_storage::documents::{self, COLUMN_TIME};
use gpui_component::dialog::DialogFooter;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

const VERSION: u32 = 1;

/// Where a column's format is kept: the table it belongs to and its name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub(in crate::app) struct ColumnKey {
    pub(in crate::app) database: String,
    /// Empty when the tab names no schema.
    pub(in crate::app) schema: String,
    pub(in crate::app) table: String,
    pub(in crate::app) column: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct SavedColumn {
    database: String,
    schema: String,
    table: String,
    column: String,
    format: TimeFormat,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

impl SavedColumn {
    fn is(&self, key: &ColumnKey) -> bool {
        self.database == key.database && self.schema == key.schema && self.table == key.table && self.column == key.column
    }
}

/// The saved formats of one connection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::app) struct ColumnTimeDoc {
    version: u32,
    columns: Vec<SavedColumn>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
    /// Why nothing may be saved: the stored document is newer than this build or unreadable.
    #[serde(skip)]
    locked: Option<String>,
}

impl Default for ColumnTimeDoc {
    fn default() -> Self {
        Self { version: VERSION, columns: Vec::new(), extra: BTreeMap::new(), locked: None }
    }
}

impl ColumnTimeDoc {
    pub(in crate::app) fn load(db: &std::path::Path, connection: &str) -> Self {
        let text = match documents::get(db, COLUMN_TIME, connection) {
            Ok(Some(text)) => text,
            Ok(None) => return Self::default(),
            Err(error) => return Self { locked: Some(error.to_string()), ..Self::default() },
        };
        match serde_json::from_str::<Self>(&text) {
            Ok(doc) if doc.version > VERSION => {
                Self { locked: Some("written by a newer version of tablex".into()), ..doc }
            }
            Ok(doc) => doc,
            Err(error) => Self { locked: Some(error.to_string()), ..Self::default() },
        }
    }

    pub(in crate::app) fn find(&self, key: &ColumnKey) -> Option<&TimeFormat> {
        self.columns.iter().find(|saved| saved.is(key)).map(|saved| &saved.format)
    }

    /// Sets or (`None`) clears the format of a column; refused while the document is locked.
    pub(in crate::app) fn set(&mut self, key: &ColumnKey, format: Option<TimeFormat>) -> Result<(), String> {
        if let Some(reason) = &self.locked {
            return Err(reason.clone());
        }
        match (self.columns.iter().position(|saved| saved.is(key)), format) {
            (Some(at), Some(format)) => self.columns[at].format = format,
            (Some(at), None) => {
                self.columns.remove(at);
            }
            (None, Some(format)) => self.columns.push(SavedColumn {
                database: key.database.clone(),
                schema: key.schema.clone(),
                table: key.table.clone(),
                column: key.column.clone(),
                format,
                extra: BTreeMap::new(),
            }),
            (None, None) => {}
        }
        Ok(())
    }

    pub(in crate::app) fn save(&self, db: &std::path::Path, connection: &str) -> Result<(), String> {
        let text = serde_json::to_string(self).map_err(|error| error.to_string())?;
        documents::put(db, COLUMN_TIME, connection, &text).map_err(|error| error.to_string())
    }
}

/// What the header menu offers for a column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum TimeMenu {
    /// An integer column: "Show as Date-Time…" (the unit matters).
    Integer,
    /// A date-time column: "Time Zone…".
    DateTime,
}

/// The dialog of one column's format (an entity of the dialog; its controls are the shared form).
pub(in crate::app) struct ColumnTimeDialog {
    form: super::time_format_form::TimeFormatForm,
    kind: TimeMenu,
    /// The first value of the column that is not NULL, to show what the choices make of it.
    sample: Option<String>,
}

impl Render for ColumnTimeDialog {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let format = self.form.format.borrow().clone();
        let example = self.sample.as_ref().map(|raw| {
            let shown = match format.resolve().and_then(|resolved| resolved.convert(raw)) {
                Ok(converted) => converted.text,
                Err(error) => time_zone::error_text(&error),
            };
            format!("{raw}  →  {shown}")
        });
        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .debug_selector(|| "column-time-dialog".into())
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(theme::text_muted())
                    .child(match self.kind {
                        TimeMenu::Integer => t!("time_zone.column_help_integer"),
                        TimeMenu::DateTime => t!("time_zone.column_help_date_time"),
                    }),
            )
            .child(self.form.controls("column-time", self.kind == TimeMenu::Integer, self.kind == TimeMenu::DateTime))
            .children(example.map(|example| {
                div()
                    .debug_selector(|| "column-time-example".into())
                    .font_family("Menlo")
                    .text_size(px(11.0))
                    .text_color(theme::text())
                    .whitespace_normal()
                    .child(example)
            }))
    }
}

/// The integer column types (an epoch can live in them).
fn is_integer_column(column_type: Option<&str>, native: Option<&str>) -> bool {
    if matches!(column_type, Some("int32" | "int64")) {
        return true;
    }
    native.is_some_and(|native| {
        let lower = native.to_ascii_lowercase();
        (lower.starts_with("int") && !lower.starts_with("interval")) || lower.starts_with("bigint") || lower.starts_with("uint")
    })
}

/// What chose the zone a column's date-times are shown in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum ZoneSource {
    /// The column's own date-time format.
    Column,
    /// Settings → Results → Show date-times in.
    Settings,
    /// The connection's override of that setting.
    Connection,
}

/// The zone a column header names: the column's values are shown moved to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct ZoneMark {
    pub(in crate::app) zone: gpui::SharedString,
    pub(in crate::app) source: ZoneSource,
}

impl ZoneMark {
    /// The header tooltip: where the zone comes from and that the stored values are unchanged.
    pub(in crate::app) fn tooltip(&self) -> String {
        match self.source {
            ZoneSource::Column => t!("time_zone.mark_column", zone = self.zone),
            ZoneSource::Settings => t!("time_zone.mark_settings", zone = self.zone),
            ZoneSource::Connection => t!("time_zone.mark_connection", zone = self.zone),
        }
        .to_string()
    }
}

impl AppRoot {
    /// Loads the saved formats of `connection` once.
    fn ensure_column_times(&mut self, connection: &str) {
        if !self.column_times.contains_key(connection) {
            let doc = ColumnTimeDoc::load(&engine_storage::app_db::default_path(), connection);
            self.column_times.insert(connection.to_owned(), doc);
        }
    }

    /// The table a table-data tab shows, as the key of its columns.
    fn column_key_base(&self, tab_id: u64) -> Option<ColumnKey> {
        let tab = self.workspace.tab(tab_id)?;
        (tab.query_mode.is_table_data() && !tab.connection_id.is_empty() && !tab.collection.is_empty()).then(|| ColumnKey {
            database: tab.database.clone(),
            schema: tab.schema.clone().unwrap_or_default(),
            table: tab.collection.clone(),
            column: String::new(),
        })
    }

    /// The tab's connection is ClickHouse, whose driver delivers every `DateTime` as the UTC instant.
    fn utc_instants(&self, tab_id: u64) -> bool {
        self.workspace.tab(tab_id).is_some_and(|tab| {
            self.saved_connections.iter().any(|saved| saved.matches_id(&tab.connection_id) && saved.kind == ConnectionKind::Clickhouse)
        })
    }

    /// The native type name of a source column, else the one the driver reported.
    fn time_native_type(&self, tab_id: u64, source: usize) -> Option<String> {
        let grid = self.grid(tab_id);
        grid.native_type(source).map(str::to_owned).or_else(|| match grid.source() {
            GridContentSource::Arrow(arrow) => arrow.driver_type(source).map(str::to_owned),
            GridContentSource::Bson(_) => None,
        })
    }

    /// The kind of date-time the column shown at `display_column` holds.
    pub(in crate::app) fn time_kind_shown(&self, tab_id: u64, display_column: usize) -> Option<time_zone::TimeKind> {
        let source = self.source_column_for_display(tab_id, display_column)?;
        let native = self.time_native_type(tab_id, source);
        time_zone::time_kind(self.grid(tab_id).column_type(source), native.as_deref(), self.utc_instants(tab_id))
    }

    /// What the header menu offers for the column shown at `display_column`.
    pub(in crate::app) fn time_menu_of(&self, tab_id: u64, display_column: usize) -> Option<TimeMenu> {
        self.column_key_base(tab_id)?;
        let source = self.source_column_for_display(tab_id, display_column)?;
        let grid = self.grid(tab_id);
        let native = self.time_native_type(tab_id, source);
        if time_zone::time_kind(grid.column_type(source), native.as_deref(), self.utc_instants(tab_id)).is_some() {
            Some(TimeMenu::DateTime)
        } else {
            is_integer_column(grid.column_type(source), native.as_deref()).then_some(TimeMenu::Integer)
        }
    }

    pub(in crate::app) fn column_key(&self, tab_id: u64, display_column: usize) -> Option<(String, ColumnKey)> {
        let mut key = self.column_key_base(tab_id)?;
        let source = self.source_column_for_display(tab_id, display_column)?;
        key.column = self.grid(tab_id).column_name(source)?.to_owned();
        Some((self.workspace.tab(tab_id)?.connection_id.clone(), key))
    }

    /// The pattern and zone the settings (and the connection's override) give date-time columns:
    /// for a naive column (the pattern only) and for an instant (the pattern and the zone). `None`
    /// where nothing changes.
    /// The settings' format of an instant column (and the connection's override of its zone).
    pub(in crate::app) fn default_instant_format(&self, connection: &str) -> TimeFormat {
        let results = &self.settings.results;
        let zone = match self.connection_policy.profile(connection).and_then(|profile| profile.overrides.get(engine_connect::profile::DATETIME_ZONE)) {
            Some(OverrideValue::Text(text)) => Zone::from(text.clone()),
            _ => Zone::from(results.datetime_zone.clone()),
        };
        let pattern = match results.datetime_pattern() {
            crate::settings::DateTimePattern::Source => Pattern::Source,
            crate::settings::DateTimePattern::Iso => Pattern::DateTime,
            crate::settings::DateTimePattern::IsoMillis => Pattern::DateTimeMillis,
            crate::settings::DateTimePattern::WithOffset => Pattern::DateTimeOffset,
        };
        TimeFormat { target: zone, pattern, ..TimeFormat::default() }
    }

    /// The zone and pattern "View as" writes a Unix timestamp of `source_column` in: what the grid shows that
    /// column in (its own format), else what the settings and the connection's override give an instant.
    pub(in crate::app) fn view_as_display_zone(&self, tab_id: u64, source_column: usize) -> Option<Resolved> {
        let own = self.grid(tab_id).source().time_columns().and_then(|columns| columns.get(source_column).cloned());
        own.or_else(|| {
            let connection = &self.workspace.tab(tab_id)?.connection_id;
            self.default_instant_format(connection).resolve().ok()
        })
    }

    /// The zone the MySQL or MariaDB session the tab `tab_id` reads on renders its `TIMESTAMP` values in,
    /// as the server said (see [`detect_session_zone`]): its own session's, else the connection's shared one.
    pub(in crate::app) fn session_zone_of(&self, tab_id: u64, connection: &str) -> Option<&Zone> {
        match self.own_session(tab_id, connection) {
            Some(own) => match &own.zone {
                Some(zone) => zone.as_ref(),
                None => self.driver_runtime.connect_zones.get(connection),
            },
            None => self.driver_runtime.session_zones.get(connection),
        }
    }

    /// The zone a column's dialog starts with for reading a value without an offset: the zone the server
    /// said the connection's shared session runs in (MySQL and MariaDB: it follows a `SET time_zone`), else
    /// the connection's session time zone when this build knows it by name, else UTC.
    pub(in crate::app) fn default_read_as(&self, connection: &str) -> Zone {
        self.driver_runtime.session_zones.get(connection).cloned().unwrap_or_else(|| {
            self.connection_policy
                .profile(connection)
                .and_then(|profile| profile.overrides.session_time_zone())
                .map(Zone::from)
                .filter(|zone| match zone {
                    Zone::Named(name) => time_zone::is_zone_name(name) || time_zone::parse_offset(name).is_some(),
                    Zone::Utc => true,
                    Zone::Keep | Zone::Local => false,
                })
                .unwrap_or_default()
        })
    }

    /// Gives the tab's grid page the conversions of its date-time columns: the column's own format
    /// where it has one, else what the settings say for its kind. Run when a result is shown and
    /// when a setting, an override or a column's format changes.
    pub(in crate::app) fn apply_time_display(&mut self, tab_id: u64) {
        self.apply_time_display_to(tab_id, false);
    }

    /// As [`Self::apply_time_display`]; `refresh_detail` also rebuilds an open value pane, for a
    /// zone or format that changed under a result already shown.
    fn apply_time_display_to(&mut self, tab_id: u64, refresh_detail: bool) {
        let Some(tab) = self.workspace.tab(tab_id) else {
            return;
        };
        let connection = tab.connection_id.clone();
        let base = self.column_key_base(tab_id);
        if base.is_some() {
            self.ensure_column_times(&connection);
        }
        let instant_format = self.default_instant_format(&connection);
        let resolve = |format: TimeFormat| (!format.is_identity()).then(|| format.resolve().ok()).flatten();
        let naive = resolve(TimeFormat { target: Zone::Keep, ..instant_format.clone() });
        // A MySQL or MariaDB TIMESTAMP is an instant the server writes in its session's zone
        // (without an offset): read in that zone, it moves like any instant. A DATETIME has no zone.
        let session_timestamp = self
            .session_zone_of(tab_id, &connection)
            .and_then(|zone| resolve(TimeFormat { read_as: zone.clone(), ..instant_format.clone() }));
        let instant = resolve(instant_format);
        let from_connection = self.connection_zone_override(&connection);
        let utc_instants = self.utc_instants(tab_id);
        let doc = self.column_times.get(&connection);
        let grid = self.grid(tab_id);
        let columns: Vec<Option<(Resolved, ZoneSource)>> = (0..grid.column_count())
            .map(|source| {
                let name = grid.column_name(source)?;
                if let (Some(base), Some(doc)) = (&base, doc) {
                    let key = ColumnKey { column: name.to_owned(), ..base.clone() };
                    if let Some(format) = doc.find(&key) {
                        return format.resolve().ok().map(|resolved| (resolved, ZoneSource::Column));
                    }
                }
                let native = self.time_native_type(tab_id, source);
                let setting = if from_connection { ZoneSource::Connection } else { ZoneSource::Settings };
                if let Some(format) = session_timestamp.as_ref().filter(|_| native.as_deref().is_some_and(|native| native.eq_ignore_ascii_case("timestamp"))) {
                    return Some((format.clone(), setting));
                }
                match time_zone::time_kind(grid.column_type(source), native.as_deref(), utc_instants)? {
                    TimeKind::Naive => naive.clone().map(|resolved| (resolved, setting)),
                    TimeKind::Instant => instant.clone().map(|resolved| (resolved, setting)),
                }
            })
            .collect();
        // The headers name the zone a column is moved to, so a converted display is never mistaken
        // for what the database returned.
        let marks: Vec<Option<ZoneMark>> = columns
            .iter()
            .map(|column| {
                let (resolved, source) = column.as_ref()?;
                Some(ZoneMark { zone: resolved.shown_in()?.to_owned().into(), source: *source })
            })
            .collect();
        let columns = columns.into_iter().map(|column| column.map(|(resolved, _)| resolved)).collect();
        grid.source().set_time_columns(Some(Arc::new(TimeColumns::new(columns))));
        let marks = marks.iter().any(Option::is_some).then(|| std::rc::Rc::new(marks));
        let moved = marks.is_some() || self.view(tab_id).grid_ui.zone_marks.is_some();
        self.view_mut(tab_id).grid_ui.zone_marks = marks;
        // The value pane shows a moved date-time as the grid does (a new page rebuilds it anyway).
        if moved && refresh_detail && self.workspace.runtime(tab_id).is_some_and(|runtime| runtime.cell_detail.open) {
            self.refresh_cell_detail(tab_id);
        }
    }

    /// Whether the connection's overrides set the zone date-times are shown in.
    fn connection_zone_override(&self, connection: &str) -> bool {
        self.connection_policy
            .profile(connection)
            .is_some_and(|profile| matches!(profile.overrides.get(engine_connect::profile::DATETIME_ZONE), Some(OverrideValue::Text(_))))
    }

    /// Every open result again: a setting, a connection's override or a format changed.
    pub(in crate::app) fn refresh_time_displays(&mut self, cx: &mut Context<Self>) {
        let ids: Vec<u64> = self.workspace.tabs().iter().map(|tab| tab.id).collect();
        for tab_id in ids {
            self.apply_time_display_to(tab_id, true);
        }
        cx.notify();
    }

    /// Opens the format dialog of the column shown at `display_column`.
    pub(in crate::app) fn open_column_time_dialog(
        &mut self,
        tab_id: u64,
        display_column: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (Some(kind), Some((connection, key))) =
            (self.time_menu_of(tab_id, display_column), self.column_key(tab_id, display_column))
        else {
            return;
        };
        self.ensure_column_times(&connection);
        let saved = self.column_times.get(&connection).and_then(|doc| doc.find(&key)).cloned();
        let sample = self.source_column_for_display(tab_id, display_column).and_then(|source| {
            let grid = self.grid(tab_id);
            (0..grid.row_count().min(200)).find_map(|row| {
                let position = CellPosition { row, column: source };
                (!grid.cell_is_null(position)).then(|| grid.full_cell_text(position)).flatten()
            })
        });
        self.show_column_time_dialog(connection, key, kind, sample, saved, window, cx);
    }

    /// The dialog itself (also what the capture sweep opens, with a made-up column).
    #[allow(clippy::too_many_arguments)]
    pub(in crate::app) fn show_column_time_dialog(
        &mut self,
        connection: String,
        key: ColumnKey,
        kind: TimeMenu,
        sample: Option<String>,
        saved: Option<TimeFormat>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let initial = saved
            .clone()
            .unwrap_or_else(|| TimeFormat { read_as: self.default_read_as(&connection), ..TimeFormat::default() });
        let dialog = cx.new(|cx| ColumnTimeDialog {
            form: super::time_format_form::TimeFormatForm::new(&initial, window, cx),
            kind,
            sample,
        });
        let root = cx.entity().downgrade();
        let title = t!("time_zone.column_title", column = key.column.clone()).to_string();
        let has_saved = saved.is_some();
        window.open_dialog(cx, move |dialog_ui, _, cx| {
            let format = dialog.read(cx).form.format.clone();
            let (apply_root, clear_root) = (root.clone(), root.clone());
            let (apply_key, clear_key) = (key.clone(), key.clone());
            let (apply_connection, clear_connection) = (connection.clone(), connection.clone());
            dialog_ui
                .title(title.clone())
                .w(px(440.0))
                .child(dialog.clone())
                .footer(
                    DialogFooter::new()
                        .when(has_saved, |footer| {
                            footer.child(
                                Button::new("column-time-clear")
                                    .label(t!("time_zone.clear_format"))
                                    .compact()
                                    .ghost()
                                    .debug_selector(|| "column-time-clear".into())
                                    .on_click(move |_, window, cx| {
                                        let (root, connection, key) = (clear_root.clone(), clear_connection.clone(), clear_key.clone());
                                        let _ = root.update(cx, |this, cx| {
                                            this.set_column_time_format(&connection, &key, None, cx)
                                        });
                                        window.close_dialog(cx);
                                    }),
                            )
                        })
                        .child(
                            Button::new("column-time-cancel")
                                .label(t!("app_text.cancel"))
                                .compact()
                                .ghost()
                                .debug_selector(|| "column-time-cancel".into())
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("column-time-apply")
                                .label(t!("time_zone.apply"))
                                .compact()
                                .primary()
                                .debug_selector(|| "column-time-apply".into())
                                .on_click(move |_, window, cx| {
                                    let chosen = format.borrow().clone();
                                    let (root, connection, key) = (apply_root.clone(), apply_connection.clone(), apply_key.clone());
                                    let _ = root.update(cx, |this, cx| {
                                        this.set_column_time_format(&connection, &key, Some(chosen), cx)
                                    });
                                    window.close_dialog(cx);
                                }),
                        ),
                )
        });
    }

    /// Saves (or clears) a column's format and shows it in every open result of the table.
    pub(in crate::app) fn set_column_time_format(
        &mut self,
        connection: &str,
        key: &ColumnKey,
        format: Option<TimeFormat>,
        cx: &mut Context<Self>,
    ) {
        self.ensure_column_times(connection);
        let Some(doc) = self.column_times.get_mut(connection) else {
            return;
        };
        if let Err(reason) = doc.set(key, format) {
            let message = t!("time_zone.not_saved", reason = reason).to_string();
            self.report_warning(Area::App, Some(connection), message);
            return;
        }
        let (doc, connection) = (doc.clone(), connection.to_owned());
        cx.background_spawn(async move {
            let _ = doc.save(&engine_storage::app_db::default_path(), &connection);
        })
        .detach();
        self.refresh_time_displays(cx);
    }
}

impl AppRoot {
    /// Asks `session` of `connection` for its time zone off the UI thread, and shows the results in it
    /// when the answer lands. `at_connect`: the session just connected, so its zone is also the one a
    /// session of the connection starts in.
    pub(in crate::app) fn detect_session_zone_later(
        &mut self,
        connection: String,
        session: Arc<engine_driver_host::SharedDriverSession>,
        at_connect: bool,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let probe = Arc::clone(&session);
            let zone = cx.background_executor().spawn(async move { smol::unblock(move || detect_session_zone(&probe)).await }).await;
            let _ = this.update(cx, |this, cx| this.session_zone_detected(&connection, &session, zone, at_connect, cx));
        })
        .detach();
    }

    /// The answer of [`Self::detect_session_zone_later`]. Dropped when the session is no longer the shared
    /// session of the connection or a tab's own (it disconnected, or the connection reconnected, meanwhile).
    pub(in crate::app) fn session_zone_detected(
        &mut self,
        connection: &str,
        session: &Arc<engine_driver_host::SharedDriverSession>,
        zone: Option<Zone>,
        at_connect: bool,
        cx: &mut Context<Self>,
    ) {
        fn put(zones: &mut HashMap<String, Zone>, connection: &str, zone: Option<Zone>) -> bool {
            match zone {
                Some(zone) => zones.insert(connection.to_owned(), zone.clone()) != Some(zone),
                None => zones.remove(connection).is_some(),
            }
        }
        let runtime = &mut self.driver_runtime;
        let changed = if runtime.sessions.get(connection).is_some_and(|shared| Arc::ptr_eq(shared, session)) {
            if at_connect {
                put(&mut runtime.connect_zones, connection, zone.clone());
            }
            put(&mut runtime.session_zones, connection, zone)
        } else if let Some(own) = runtime.tab_sessions.values_mut().find(|own| own.connection == connection && Arc::ptr_eq(&own.session, session)) {
            let changed = own.zone.as_ref() != Some(&zone);
            own.zone = Some(zone);
            changed
        } else {
            return;
        };
        if changed {
            self.refresh_time_displays(cx);
        }
    }

    /// After a statement of the tab `tab_id`, run on `session`, ended well: when it set the session's
    /// `time_zone` (MySQL and MariaDB), the server's answer for that session is asked again. A tab on a
    /// session of its own changes that session's zone only; on the shared one, the connection's.
    pub(in crate::app) fn note_time_zone_statement(&mut self, request: &SqlRun, session: &Arc<engine_driver_host::SharedDriverSession>, cx: &mut Context<Self>) {
        if request.kind != RunKind::Sql {
            return;
        }
        let Some(kind) = self.saved_of(&request.connection).map(|saved| saved.kind).filter(|kind| matches!(kind, ConnectionKind::Mysql | ConnectionKind::Mariadb)) else {
            return;
        };
        let Some(comments) = super::smart_commit::comments_of(kind, &self.sql_lex(request.tab_id)) else {
            return;
        };
        if super::file_run::head::sets_time_zone(request.sql.as_bytes(), comments) {
            self.detect_session_zone_later(request.connection.clone(), Arc::clone(session), false, cx);
        }
    }
}

/// What a MySQL or MariaDB session says its zone is (`@@session.time_zone`, and its distance from
/// UTC for `SYSTEM`); `None` when the server does not say. Blocking: run it off the UI thread
/// (`AppRoot::detect_session_zone_later`).
pub(in crate::app) fn detect_session_zone(session: &engine_driver_host::SharedDriverSession) -> Option<Zone> {
    // The zone's name, its distance from UTC now, and in mid-January and mid-July 2025 (the wall
    // clock FROM_UNIXTIME gives, less the instant): a SYSTEM zone that changes its clocks differs.
    const SQL: &str = "SELECT @@session.time_zone, TIMESTAMPDIFF(SECOND, UTC_TIMESTAMP(), NOW()), \
        TIMESTAMPDIFF(SECOND, '1970-01-01 00:00:00', FROM_UNIXTIME(1736942400)) - 1736942400, \
        TIMESTAMPDIFF(SECOND, '1970-01-01 00:00:00', FROM_UNIXTIME(1752580800)) - 1752580800";
    let mut session = session.lock().ok()?;
    let rows = super::data_import::writer::query_rows(&mut session, None, SQL, 1)?;
    let row = rows.into_iter().next()?;
    let name = row.first().cloned().flatten().unwrap_or_default();
    let offsets: Vec<Option<i64>> =
        (1..4).map(|at| row.get(at).cloned().flatten().and_then(|seconds| seconds.trim().parse::<i64>().ok())).collect();
    time_zone::session_zone(&name, &offsets)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time_zone::Unit;

    fn key(column: &str) -> ColumnKey {
        ColumnKey { database: "shop".into(), schema: "public".into(), table: "orders".into(), column: column.into() }
    }

    #[test]
    fn a_document_keeps_one_format_per_column_and_what_it_does_not_know() {
        let mut doc = ColumnTimeDoc::default();
        doc.set(&key("created_at"), Some(TimeFormat { unit: Unit::Millis, target: Zone::Utc, ..TimeFormat::default() })).unwrap();
        doc.set(&key("created_at"), Some(TimeFormat { unit: Unit::Seconds, ..TimeFormat::default() })).unwrap();
        doc.set(&key("updated_at"), Some(TimeFormat::default())).unwrap();
        assert_eq!(doc.columns.len(), 2);
        assert_eq!(doc.find(&key("created_at")).map(|format| format.unit), Some(Unit::Seconds));
        assert!(doc.find(&ColumnKey { table: "other".into(), ..key("created_at") }).is_none(), "formats are per table");
        doc.set(&key("updated_at"), None).unwrap();
        assert!(doc.find(&key("updated_at")).is_none());

        // A later build's fields are written back; missing ones default.
        let text = r#"{"version":1,"future":{"a":1},"columns":[{"database":"d","table":"t","column":"c","format":{"unit":"micros","future":true},"note":"x"}]}"#;
        let loaded: ColumnTimeDoc = serde_json::from_str(text).unwrap();
        assert_eq!(loaded.columns[0].format.unit, Unit::Micros);
        assert_eq!(loaded.columns[0].schema, "");
        let written: Value = serde_json::from_str(&serde_json::to_string(&loaded).unwrap()).unwrap();
        assert_eq!(written["future"], serde_json::json!({"a": 1}));
        assert_eq!(written["columns"][0]["note"], "x");

        // Nanoseconds are saved as `nanos`; a build that lacks the unit cannot read the document, so it locks it.
        let mut doc = ColumnTimeDoc::default();
        doc.set(&key("at_ns"), Some(TimeFormat { unit: Unit::Nanos, ..TimeFormat::default() })).unwrap();
        let text = serde_json::to_string(&doc).unwrap();
        assert!(text.contains(r#""unit":"nanos""#), "{text}");
        assert_eq!(serde_json::from_str::<ColumnTimeDoc>(&text).unwrap().find(&key("at_ns")).map(|format| format.unit), Some(Unit::Nanos));
    }

    #[test]
    fn a_newer_or_unreadable_document_is_never_saved_over() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("tablex.db");
        documents::put(&db, COLUMN_TIME, "newer", r#"{"version":9,"columns":[]}"#).unwrap();
        documents::put(&db, COLUMN_TIME, "broken", "{ not json").unwrap();
        for connection in ["newer", "broken"] {
            let mut doc = ColumnTimeDoc::load(&db, connection);
            assert!(doc.set(&key("c"), Some(TimeFormat::default())).is_err(), "{connection}");
        }
        let mut fresh = ColumnTimeDoc::load(&db, "none");
        fresh.set(&key("c"), Some(TimeFormat::default())).unwrap();
        fresh.save(&db, "none").unwrap();
        assert_eq!(ColumnTimeDoc::load(&db, "none").find(&key("c")), Some(&TimeFormat::default()));
    }

    #[test]
    fn integer_columns_are_found_by_type() {
        assert!(is_integer_column(Some("int64"), None));
        assert!(is_integer_column(Some("string"), Some("BIGINT UNSIGNED")));
        assert!(is_integer_column(Some("string"), Some("integer")));
        assert!(!is_integer_column(Some("string"), Some("interval")));
        assert!(!is_integer_column(Some("number"), Some("numeric")));
        assert!(!is_integer_column(Some("string"), Some("text")));
    }
}
