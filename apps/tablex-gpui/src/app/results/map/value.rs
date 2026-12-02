//! The "Map" view of one cell's value in the value panel (Details tab): a geometry in WKB / EWKB (hex
//! text or bytes), MySQL's internal form, SQL Server's serialization, or WKT, drawn from the value itself.
//! Chosen with the Text / Hex switch of the value header (`BinaryMode::Map`); any other cell opens on
//! its own default view. The value is read once per cell and bytes (see [`ValueKey`]).

use super::super::binary_view::BinaryMode;
use super::*;
use crate::binary_value::PREVIEW_CAP_BYTES;

/// What a drawn value was read from: the cell and the address of its bytes (a staged edit or a new page at
/// the same cell is another buffer).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ValueKey {
    position: CellPosition,
    len: usize,
    address: usize,
}

/// A value up to this long is read in the frame that asks for it; a longer one on the background executor.
const INLINE_BYTES: usize = 64 * 1024;

/// A value to read away from the frame: owned, so the grid is free to move on meanwhile.
enum Owned {
    Bytes(Vec<u8>),
    Text(String),
}

/// How the value of the cell is read.
enum Read {
    Now(Arc<GeoSet>),
    Later(Owned, Hint),
    TooLarge,
}

/// Per-tab state of the value panel's map (`DetailUiState::geo`).
#[derive(Default)]
pub(in crate::app) struct GeoValueState {
    view: Option<gpui::Entity<MapView>>,
    key: Option<ValueKey>,
    /// A long value being read; a newer cell, or leaving Map, drops it (and with it the answer).
    pending: Option<Task<()>>,
    /// Values read (tests).
    #[cfg(test)]
    pub(in crate::app) reads: usize,
}

impl GeoValueState {
    /// The map belongs to a window: made again, in the window that shows the panel, when next drawn.
    /// Also what leaving the Map view does: its tiles and shapes go with the entity.
    pub(in crate::app) fn forget(&mut self) {
        self.view = None;
        self.key = None;
        self.pending = None;
    }

    #[cfg(test)]
    pub(in crate::app) fn view_for_test(&self) -> Option<gpui::Entity<MapView>> {
        self.view.clone()
    }
}

impl AppRoot {
    /// Whether the selected cell holds geometry the panel can draw: the column is declared spatial, or the value
    /// reads as geometry. `row` is a display row, `source_column` a source column.
    pub(in crate::app) fn cell_geo_hint(&self, tab: &Tab, row: usize, source_column: usize) -> Option<Hint> {
        if tab.query_mode.is_mongo() || tab.query_mode.is_redis() {
            return None;
        }
        let grid = self.grid(tab.id);
        let position = CellPosition { row, column: source_column };
        if grid.cell_is_null(position) {
            return None;
        }
        let type_name = grid.native_type(source_column).or_else(|| grid.column_type(source_column)).unwrap_or_default();
        match classify_column(type_name) {
            ColumnGeo::No => None,
            ColumnGeo::Declared(hint) => Some(hint),
            ColumnGeo::Sniff(hint) => cell_looks_like_geometry(grid, position, hint).then_some(hint),
        }
    }

    /// The Map view is chosen for the selected cell, and the cell holds geometry.
    pub(in crate::app) fn geo_map_shown(&self, tab_id: u64, detail: &CellDetail) -> bool {
        detail.geo.is_some()
            && self.view(tab_id).detail_ui.binary.chosen == Some((detail.position, BinaryMode::Map))
    }

    /// Called every frame of a tab's results: reads the selected cell's value into the panel's map when the
    /// Map view is on, and keeps the setting in step. With any other view on, the map is released.
    pub(in crate::app) fn sync_geo_value(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let editing = self.view(tab_id).detail_ui.edit.is_some();
        let osm = self.settings.results.map_osm_tiles;
        let shown = self.selected_cell_detail(tab_id).is_some_and(|detail| !editing && self.geo_map_shown(tab_id, detail));
        if !shown {
            let state = &mut self.view_mut(tab_id).detail_ui.geo;
            if state.view.is_some() || state.pending.is_some() {
                state.forget();
            }
            return;
        }
        let read = {
            let Some(detail) = self.selected_cell_detail(tab_id) else { return };
            let hint = detail.geo.unwrap_or_default();
            let bytes = if detail.binary.is_some() { self.cell_detail_bytes(tab_id, detail) } else { None };
            let (len, address) = match bytes {
                Some(bytes) => (bytes.len(), bytes.as_ptr() as usize),
                None => (detail.value.len(), detail.value.as_ptr() as usize),
            };
            let key = ValueKey { position: detail.position, len, address };
            if self.view(tab_id).detail_ui.geo.key == Some(key) && self.view(tab_id).detail_ui.geo.view.is_some() {
                None
            } else {
                let read = if len > PREVIEW_CAP_BYTES {
                    Read::TooLarge
                } else if len > INLINE_BYTES {
                    Read::Later(match bytes {
                        Some(bytes) => Owned::Bytes(bytes.to_vec()),
                        None => Owned::Text(detail.value.to_string()),
                    }, hint)
                } else {
                    Read::Now(Arc::new(match bytes {
                        Some(bytes) => GeoSet::from_bytes(bytes, hint),
                        None => GeoSet::from_text(&detail.value, hint),
                    }))
                };
                Some((key, read))
            }
        };
        let state = &mut self.view_mut(tab_id).detail_ui.geo;
        if let Some((key, read)) = read {
            let map = state.view.get_or_insert_with(|| cx.new(|cx| MapView::new(false, cx))).clone();
            state.key = Some(key);
            state.pending = None;
            #[cfg(test)]
            {
                state.reads += 1;
            }
            let (set, notice) = match read {
                Read::Now(set) => (Some(set), None),
                Read::TooLarge => (None, Some(t!("map.too_large", limit = crate::binary_value::format_size(PREVIEW_CAP_BYTES)).into_owned())),
                Read::Later(owned, hint) => {
                    // The map says it is reading until the shapes come.
                    state.pending = Some(cx.spawn(async move |this, cx| {
                        let set = cx
                            .background_executor()
                            .spawn(async move {
                                Arc::new(match owned {
                                    Owned::Bytes(bytes) => GeoSet::from_bytes(&bytes, hint),
                                    Owned::Text(text) => GeoSet::from_text(&text, hint),
                                })
                            })
                            .await;
                        let _ = this.update(cx, |this, cx| this.geo_value_read(tab_id, key, set, cx));
                    }));
                    (None, None)
                }
            };
            map.update(cx, |map, cx| {
                map.notice = notice;
                map.set_osm(osm, cx);
                map.set_data(set, cx);
            });
        } else if let Some(map) = state.view.clone() {
            map.update(cx, |map, cx| map.set_osm(osm, cx));
        }
    }

    /// A long value was read away from the frame: drawn if it is still the cell the panel shows.
    fn geo_value_read(&mut self, tab_id: u64, key: ValueKey, set: Arc<GeoSet>, cx: &mut Context<Self>) {
        let state = &self.view(tab_id).detail_ui.geo;
        if state.key != Some(key) {
            return;
        }
        if let Some(map) = state.view.clone() {
            map.update(cx, |map, cx| map.set_data(Some(set), cx));
        }
    }

    /// The value box of a geometry cell on its Map view.
    pub(in crate::app) fn render_geo_value(&self, tab_id: u64) -> AnyElement {
        match self.view(tab_id).detail_ui.geo.view.clone() {
            Some(map) => div().debug_selector(|| "cell-detail-geo".into()).size_full().child(map).into_any_element(),
            None => div().into_any_element(),
        }
    }
}
