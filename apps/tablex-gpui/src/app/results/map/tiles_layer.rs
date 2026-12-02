//! The OpenStreetMap layer of a [`MapView`]: which tiles to ask for, when, and the tiles on screen.
//! The rules of the tile usage policy live in `geo::tiles`; this file applies them to a view:
//!
//! * tiles on disk are read at any time (no network), tiles from the network are asked for only
//!   once the view has been still for [`SETTLE`], at most [`MAX_IN_FLIGHT`] at once;
//! * only the tiles under the view at the one zoom level it needs (no neighbour ring, no other
//!   level, nothing ahead of a pan);
//! * a tile that failed waits [`RETRY_AFTER`]; decoded tiles are kept for a short while in memory.
//!
//! A tile is decoded here, on the background executor, and drawn as a `RenderImage` this layer owns:
//! it never goes through GPUI's app-wide image cache (which keeps an entry until it is removed by
//! hand), so a tile that leaves `loaded` is freed, and its sprite is dropped from the atlas.

use super::view::MapView;
use super::*;
use crate::geo::tiles::{self, TileCache, TileId, CACHE_CAP_BYTES, MAX_IN_FLIGHT, RETRY_AFTER, SETTLE};
use gpui::StyledImage as _;

/// Decoded tiles kept in memory.
pub(in crate::app) const MAX_LOADED: usize = 96;
/// Disk reads that may run at once.
const MAX_PROBES: usize = 8;

pub(in crate::app) type Fetcher = Arc<dyn Fn(TileId) -> Result<Vec<u8>, String> + Send + Sync>;

struct Loaded {
    image: Arc<gpui::RenderImage>,
    used: u64,
}

enum Outcome {
    Tile(Arc<gpui::RenderImage>),
    /// Not on disk (or too old) and the network was not allowed yet.
    Miss,
    Failed,
}

pub(in crate::app) struct TileLayer {
    cache: Option<Arc<TileCache>>,
    fetcher: Fetcher,
    loaded: HashMap<TileId, Loaded>,
    /// Tiles let go without a window at hand: their sprites go from the window's atlas at the next draw.
    retired: Vec<Arc<gpui::RenderImage>>,
    /// Tiles being read or fetched; a task dropped with the view stops waiting for its tile.
    inflight: HashMap<TileId, Task<()>>,
    network_inflight: usize,
    /// Tiles whose disk read missed while the view was moving: not read again until it settles.
    probed: HashSet<TileId>,
    failed: HashMap<TileId, Instant>,
    pub(super) last_change: Instant,
    settle_timer: Option<Task<()>>,
    clock: u64,
    /// Requests sent to the tile server so far.
    pub(super) requests: usize,
    /// Reads of the disk cache started so far.
    pub(super) probes: usize,
}

impl TileLayer {
    pub(super) fn new() -> Self {
        Self {
            cache: tiles::cache_dir().map(|dir| Arc::new(TileCache::new(dir, CACHE_CAP_BYTES))),
            fetcher: Arc::new(tiles::fetch),
            loaded: HashMap::new(),
            retired: Vec::new(),
            inflight: HashMap::new(),
            network_inflight: 0,
            probed: HashSet::new(),
            failed: HashMap::new(),
            last_change: Instant::now(),
            settle_timer: None,
            clock: 0,
            requests: 0,
            probes: 0,
        }
    }

    #[cfg(test)]
    pub(in crate::app) fn with_backend(&mut self, fetcher: Fetcher, cache: Option<Arc<TileCache>>) {
        self.fetcher = fetcher;
        self.cache = cache;
    }

    /// The layer is switched off: the decoded tiles and the bookkeeping go; the disk cache stays. The sprites
    /// of the tiles leave `window`'s atlas now, or at the next draw when there is no window at hand.
    pub(super) fn release(&mut self, window: Option<&mut Window>, cx: &mut gpui::App) {
        self.retired.extend(self.loaded.drain().map(|(_, loaded)| loaded.image));
        self.drop_retired(window, cx);
        self.probed.clear();
        self.failed.clear();
        self.settle_timer = None;
    }

    /// Drops the sprites of the retired tiles (needs a window to be complete: the one being drawn is out of reach of the app).
    fn drop_retired(&mut self, mut window: Option<&mut Window>, cx: &mut gpui::App) {
        if window.is_some() {
            for image in self.retired.drain(..) {
                cx.drop_image(image, window.as_deref_mut());
            }
        }
    }

    /// The map is closed: every tile it still holds goes, in every window that is not being updated.
    pub(super) fn close(&mut self, cx: &mut gpui::App) {
        self.release(None, cx);
        for image in self.retired.drain(..) {
            cx.drop_image(image, None);
        }
    }

    #[cfg(test)]
    pub(in crate::app) fn loaded_count(&self) -> usize {
        self.loaded.len()
    }

    /// Every tile under `view` is decoded (tests).
    #[cfg(test)]
    pub(in crate::app) fn covers_for_test(&self, view: &crate::geo::view::View) -> bool {
        tiles::visible(view).iter().all(|id| self.loaded.contains_key(id))
    }

    /// A round of requests is over: nothing is being read or fetched, and each tile under `view` is either
    /// decoded or has failed (tests). Counting requests before this is a snapshot of a chain still running.
    #[cfg(test)]
    pub(in crate::app) fn round_done_for_test(&self, view: &crate::geo::view::View) -> bool {
        self.inflight.is_empty() && tiles::visible(view).iter().all(|id| self.loaded.contains_key(id) || self.failed.contains_key(id))
    }

    /// The decoded tiles kept now (tests).
    #[cfg(test)]
    pub(in crate::app) fn loaded_images_for_test(&self) -> Vec<Arc<gpui::RenderImage>> {
        self.loaded.values().map(|loaded| loaded.image.clone()).collect()
    }
}

/// The tile's PNG as a decoded image (a blocking job: not on the UI thread).
fn decode(bytes: Vec<u8>, renderer: gpui::SvgRenderer) -> Outcome {
    if !tiles::is_tile(&bytes) {
        return Outcome::Failed;
    }
    match gpui::Image::from_bytes(gpui::ImageFormat::Png, bytes).to_image_data(renderer) {
        Ok(image) => Outcome::Tile(image),
        Err(_) => Outcome::Failed,
    }
}

/// Reads the tile from disk or, when allowed, from the server (and keeps it on disk).
fn job(
    cache: Option<Arc<TileCache>>,
    fetcher: Fetcher,
    id: TileId,
    network: bool,
    renderer: gpui::SvgRenderer,
) -> Outcome {
    let cached = cache.as_ref().and_then(|cache| cache.read(id));
    if let Some(hit) = cached.as_ref().filter(|hit| hit.fresh) {
        return decode(hit.bytes.clone(), renderer);
    }
    if !network {
        return Outcome::Miss;
    }
    match fetcher(id) {
        Ok(bytes) => {
            if let Some(cache) = &cache {
                if cache.write(id, &bytes).is_ok() {
                    tiles::trim_now_and_then(cache);
                }
            }
            decode(bytes, renderer)
        }
        // The server is out of reach: an old tile is better than none.
        Err(_) => match cached {
            Some(old) => decode(old.bytes, renderer),
            None => Outcome::Failed,
        },
    }
}

impl MapView {
    /// Starts what the view needs and returns the tiles that are ready, positioned.
    pub(super) fn tile_elements(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        if !self.tile_layer_active() || self.view.width < 2.0 {
            self.tiles.release(Some(window), cx);
            return Vec::new();
        }
        self.tiles.drop_retired(Some(window), cx);
        let wanted = tiles::visible(&self.view);
        let settled = self.tiles.last_change.elapsed() >= SETTLE;
        self.tiles.clock += 1;
        let clock = self.tiles.clock;
        let mut elements = Vec::new();
        for id in &wanted {
            let ready = self.tiles.loaded.get_mut(id).map(|loaded| {
                loaded.used = clock;
                loaded.image.clone()
            });
            if let Some(image) = ready {
                elements.push(self.tile_element(*id, image));
                continue;
            }
            if self.tiles.inflight.contains_key(id) {
                continue;
            }
            if let Some(at) = self.tiles.failed.get(id) {
                if at.elapsed() < RETRY_AFTER {
                    continue;
                }
                self.tiles.failed.remove(id);
            }
            // The server only once the view is still; the disk cache always.
            if settled {
                if self.tiles.network_inflight >= MAX_IN_FLIGHT {
                    continue;
                }
            } else if self.tiles.probed.contains(id) || self.tiles.inflight.len() >= MAX_PROBES {
                continue;
            }
            self.start_tile(*id, settled, cx);
        }
        if !settled && self.tiles.settle_timer.is_none() {
            let wait = SETTLE.saturating_sub(self.tiles.last_change.elapsed());
            self.tiles.settle_timer = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(wait + Duration::from_millis(10)).await;
                let _ = this.update(cx, |this, cx| {
                    this.tiles.settle_timer = None;
                    cx.notify();
                });
            }));
        }
        if self.tiles.loaded.len() > MAX_LOADED {
            let mut by_use: Vec<(u64, TileId)> = self.tiles.loaded.iter().map(|(id, l)| (l.used, *id)).collect();
            by_use.sort_unstable();
            for (_, id) in by_use.into_iter().take(self.tiles.loaded.len() - MAX_LOADED) {
                if let Some(evicted) = self.tiles.loaded.remove(&id) {
                    cx.drop_image(evicted.image, Some(window));
                }
            }
        }
        elements
    }

    fn start_tile(&mut self, id: TileId, network: bool, cx: &mut Context<Self>) {
        if network {
            self.tiles.network_inflight += 1;
            self.tiles.requests += 1;
        } else {
            self.tiles.probes += 1;
        }
        let (cache, fetcher, renderer) = (self.tiles.cache.clone(), self.tiles.fetcher.clone(), cx.svg_renderer());
        let task = cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move { smol::unblock(move || job(cache, fetcher, id, network, renderer)).await })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.tiles.inflight.remove(&id);
                if network {
                    this.tiles.network_inflight = this.tiles.network_inflight.saturating_sub(1);
                }
                match outcome {
                    Outcome::Tile(image) => {
                        let used = this.tiles.clock;
                        this.tiles.loaded.insert(id, Loaded { image, used });
                        this.tiles.probed.remove(&id);
                    }
                    Outcome::Miss => {
                        this.tiles.probed.insert(id);
                    }
                    Outcome::Failed => {
                        this.tiles.failed.insert(id, Instant::now());
                    }
                }
                cx.notify();
            });
        });
        self.tiles.inflight.insert(id, task);
    }

    fn tile_element(&self, id: TileId, image: Arc<gpui::RenderImage>) -> AnyElement {
        let b = id.bounds();
        let (x0, y0) = self.view.to_screen(b[0], b[3]);
        let (x1, y1) = self.view.to_screen(b[2], b[1]);
        let (left, top) = (x0.round() as f32, y0.round() as f32);
        let (width, height) = (x1.round() as f32 - left, y1.round() as f32 - top);
        gpui::img(image)
            .debug_selector(move || format!("map-tile-{}-{}-{}", id.z, id.x, id.y))
            .absolute()
            .left(px(left))
            .top(px(top))
            .w(px(width))
            .h(px(height))
            .object_fit(gpui::ObjectFit::Fill)
            .into_any_element()
    }
}
