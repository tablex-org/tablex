//! The opt-in OpenStreetMap raster layer: which tiles cover a view, a disk cache with a size cap, and
//! the one request this app makes. Nothing here runs unless the user turned the setting on and the
//! data is in SRID 4326 or 3857.
//!
//! The tile usage policy (<https://operations.osmfoundation.org/policies/tiles/>) is kept by
//! construction: a `User-Agent` that names the app and its version, HTTPS, tiles cached on disk for
//! at least a week, no more than [`MAX_IN_FLIGHT`] requests at once, only the tiles under the view
//! (never a neighbour ring, never another zoom: no prefetch), none while the view is still moving,
//! a failed tile not asked for again for [`RETRY_AFTER`], and no zoom past [`MAX_ZOOM`].

use super::view::{View, HALF_WORLD};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

/// The deepest level the tile servers are asked for.
pub const MAX_ZOOM: u8 = 19;
/// Edge of a tile image, in logical pixels, at the zoom the layer picks.
pub const TILE_PIXELS: f64 = 256.0;
/// Requests that may run at once (the policy allows two per host from a desktop client).
pub const MAX_IN_FLIGHT: usize = 2;
/// A tile that failed is not asked for again before this.
pub const RETRY_AFTER: Duration = Duration::from_secs(60);
/// A cached tile this old is fetched again (the policy asks for at least seven days).
pub const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);
/// The disk cache is trimmed to this many bytes.
pub const CACHE_CAP_BYTES: u64 = 128 * 1024 * 1024;
/// Most tiles one view can ask for (a very wide window); the rest stay blank.
pub const MAX_VISIBLE: usize = 48;
/// The view must be still this long before any tile is requested.
pub const SETTLE: Duration = Duration::from_millis(250);
/// A tile larger than this is not a tile.
pub const MAX_TILE_BYTES: u64 = 512 * 1024;
/// Most pixels a side of a tile may have (OpenStreetMap's are 256): the decoded image is `width * height * 4` bytes.
pub const MAX_TILE_SIDE: u32 = 512;

pub const ATTRIBUTION: &str = "© OpenStreetMap contributors";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TileId {
    pub z: u8,
    pub x: u32,
    pub y: u32,
}

impl TileId {
    pub fn url(self) -> String {
        format!("https://tile.openstreetmap.org/{}/{}/{}.png", self.z, self.x, self.y)
    }

    /// Web Mercator metres: `[min x, min y, max x, max y]`.
    pub fn bounds(self) -> [f64; 4] {
        let size = 2.0 * HALF_WORLD / f64::from(1u32 << self.z);
        let x0 = -HALF_WORLD + f64::from(self.x) * size;
        let y1 = HALF_WORLD - f64::from(self.y) * size;
        [x0, y1 - size, x0 + size, y1]
    }
}

/// The level whose tiles are about [`TILE_PIXELS`] wide at `scale` pixels per metre.
pub fn zoom_for_scale(scale: f64) -> u8 {
    let world_pixels = scale * 2.0 * HALF_WORLD;
    let level = (world_pixels / TILE_PIXELS).log2().round();
    if level.is_finite() {
        level.clamp(0.0, f64::from(MAX_ZOOM)) as u8
    } else {
        0
    }
}

/// The tiles under `view` (a Web Mercator view), row by row. At most [`MAX_VISIBLE`], nearest the
/// centre first when there are more.
pub fn visible(view: &View) -> Vec<TileId> {
    let z = zoom_for_scale(view.scale);
    let count = 1u32 << z;
    let size = 2.0 * HALF_WORLD / f64::from(count);
    let [x0, y0, x1, y1] = view.visible();
    let column = |x: f64| ((x + HALF_WORLD) / size).floor();
    let row = |y: f64| ((HALF_WORLD - y) / size).floor();
    let (first_x, last_x) = (column(x0).max(0.0), column(x1).min(f64::from(count - 1)));
    let (first_y, last_y) = (row(y1).max(0.0), row(y0).min(f64::from(count - 1)));
    if first_x > last_x || first_y > last_y {
        return Vec::new();
    }
    let mut tiles: Vec<TileId> = Vec::new();
    for y in first_y as u32..=last_y as u32 {
        for x in first_x as u32..=last_x as u32 {
            tiles.push(TileId { z, x, y });
        }
    }
    if tiles.len() > MAX_VISIBLE {
        let (cx, cy) = (view.cx, view.cy);
        let distance = |tile: &TileId| {
            let b = tile.bounds();
            ((b[0] + b[2]) / 2.0 - cx).hypot((b[1] + b[3]) / 2.0 - cy)
        };
        tiles.sort_by(|a, b| distance(a).total_cmp(&distance(b)));
        tiles.truncate(MAX_VISIBLE);
    }
    tiles
}

/// `tablex/<version> (+<project address>)`: what the policy asks a client to call itself.
pub fn user_agent() -> String {
    format!("tablex/{} (+https://github.com/tablex-org/tablex)", env!("CARGO_PKG_VERSION"))
}

/// Where tiles are kept: the cache folder of the platform, or `tablex/cache` under `TABLEX_DATA_DIR`
/// when that is set (tests and portable setups keep everything under one folder).
pub fn cache_dir() -> Option<PathBuf> {
    engine_storage::paths::data_dir_override()
        .map(|dir| dir.join("tablex/cache/map-tiles"))
        .or_else(|| dirs::cache_dir().map(|dir| dir.join("tablex/map-tiles")))
}

/// Tiles on disk as `<dir>/<z>/<x>/<y>.png`, trimmed to a size cap.
#[derive(Debug, Clone)]
pub struct TileCache {
    dir: PathBuf,
    cap: u64,
}

/// A cached tile and whether it is still fresh.
#[derive(Debug)]
pub struct Cached {
    pub bytes: Vec<u8>,
    pub fresh: bool,
}

impl TileCache {
    pub fn new(dir: PathBuf, cap: u64) -> Self {
        Self { dir, cap }
    }

    fn path(&self, id: TileId) -> PathBuf {
        self.dir.join(id.z.to_string()).join(id.x.to_string()).join(format!("{}.png", id.y))
    }

    pub fn read(&self, id: TileId) -> Option<Cached> {
        let path = self.path(id);
        let age = std::fs::metadata(&path).ok()?.modified().ok().and_then(|m| SystemTime::now().duration_since(m).ok());
        let mut bytes = Vec::new();
        std::fs::File::open(&path).ok()?.take(MAX_TILE_BYTES + 1).read_to_end(&mut bytes).ok()?;
        (bytes.len() as u64 <= MAX_TILE_BYTES && is_tile(&bytes)).then_some(Cached { bytes, fresh: age.is_none_or(|age| age < MAX_AGE) })
    }

    /// Writes through a temporary file beside the tile, so a reader never sees half of one.
    pub fn write(&self, id: TileId, bytes: &[u8]) -> std::io::Result<()> {
        let path = self.path(id);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let temporary = path.with_extension(format!("tmp{}", std::process::id()));
        std::fs::write(&temporary, bytes)?;
        std::fs::rename(&temporary, &path).inspect_err(|_| {
            let _ = std::fs::remove_file(&temporary);
        })
    }

    /// Deletes the least recently written tiles until the cache fits its cap; returns the bytes kept.
    pub fn trim(&self) -> u64 {
        let mut files: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
        collect(&self.dir, &mut files, 0);
        let mut total: u64 = files.iter().map(|(_, size, _)| size).sum();
        if total <= self.cap {
            return total;
        }
        files.sort_by_key(|(modified, ..)| *modified);
        for (_, size, path) in files {
            if total <= self.cap {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                total -= size;
            }
        }
        total
    }
}

fn collect(dir: &Path, out: &mut Vec<(SystemTime, u64, PathBuf)>, depth: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_dir() && depth < 3 {
            collect(&path, out, depth + 1);
        } else if meta.is_file() {
            out.push((meta.modified().unwrap_or(SystemTime::UNIX_EPOCH), meta.len(), path));
        }
    }
}

pub fn is_png(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A])
}

/// A PNG whose header (the signature, then the IHDR chunk) says it is at most [`MAX_TILE_SIDE`] pixels a side.
/// Only the header is read, so a decompression bomb is refused before anything is decoded.
pub fn is_tile(bytes: &[u8]) -> bool {
    if !is_png(bytes) || bytes.get(12..16) != Some(b"IHDR") {
        return false;
    }
    let side = |at: std::ops::Range<usize>| bytes.get(at).and_then(|n| <[u8; 4]>::try_from(n).ok()).map(u32::from_be_bytes);
    matches!((side(16..20), side(20..24)), (Some(1..=MAX_TILE_SIDE), Some(1..=MAX_TILE_SIDE)))
}

/// Tiles written by this process, over every map: the disk cache is trimmed on the first and then on every
/// [`TRIM_EVERY`]th, however many views write (a count per view would let the cache outgrow its cap).
static WRITES: AtomicUsize = AtomicUsize::new(0);
const TRIM_EVERY: usize = 32;

/// `counter` counted one more write: this one is the one that trims.
fn trim_due(counter: &AtomicUsize) -> bool {
    counter.fetch_add(1, Ordering::Relaxed).is_multiple_of(TRIM_EVERY)
}

/// Called after a tile was written to `cache`.
pub fn trim_now_and_then(cache: &TileCache) {
    if trim_due(&WRITES) {
        cache.trim();
    }
}

/// The one client of the process: its connections to the tile server are kept alive between tiles.
fn client() -> Result<&'static zed_reqwest::blocking::Client, &'static str> {
    static CLIENT: OnceLock<Result<zed_reqwest::blocking::Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            zed_reqwest::blocking::Client::builder()
                .user_agent(user_agent())
                .connect_timeout(Duration::from_secs(8))
                .timeout(Some(Duration::from_secs(15)))
                .https_only(true)
                .redirect(zed_reqwest::redirect::Policy::limited(2))
                .build()
                .map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(String::as_str)
}

/// Fetches one tile from the OpenStreetMap servers (blocking: run it off the UI thread).
pub fn fetch(id: TileId) -> Result<Vec<u8>, String> {
    let client = client()?;
    let response = client.get(id.url()).send().map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Err(format!("tile server answered {}", response.status()));
    }
    let mut bytes = Vec::new();
    response.take(MAX_TILE_BYTES + 1).read_to_end(&mut bytes).map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_TILE_BYTES || !is_tile(&bytes) {
        return Err("the tile server did not send a tile".into());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The signature and an IHDR of `width` x `height`, padded to 40 bytes (a header, not an image).
    fn png_of(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13];
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.resize(40, 0);
        bytes
    }

    fn png() -> Vec<u8> {
        png_of(256, 256)
    }

    #[test]
    fn a_tile_is_a_png_of_at_most_512_pixels_a_side() {
        assert!(is_tile(&png()) && is_tile(&png_of(512, 512)) && is_tile(&png_of(1, 1)));
        for (w, h) in [(513, 256), (256, 513), (20_000, 20_000), (0, 256), (256, 0), (u32::MAX, 1)] {
            assert!(!is_tile(&png_of(w, h)), "{w}x{h}");
        }
        // Not IHDR first, too short to say, or not a PNG at all.
        let mut other = png();
        other[12..16].copy_from_slice(b"IDAT");
        assert!(!is_tile(&other));
        assert!(!is_tile(&png()[..23]));
        assert!(!is_tile(b"<html>"));
    }

    #[test]
    fn the_cache_refuses_an_oversized_file_and_an_oversized_header() {
        let dir = std::env::temp_dir().join(format!("tablex-tiles-{}", uuid::Uuid::new_v4()));
        let cache = TileCache::new(dir.clone(), u64::MAX);
        let id = TileId { z: 3, x: 1, y: 1 };
        cache.write(id, &png_of(20_000, 20_000)).unwrap();
        assert!(cache.read(id).is_none(), "a tile that says it is huge");
        let mut big = png();
        big.resize(MAX_TILE_BYTES as usize + 1, 0);
        cache.write(id, &big).unwrap();
        assert!(cache.read(id).is_none(), "a file over the byte cap");
        big.truncate(MAX_TILE_BYTES as usize);
        cache.write(id, &big).unwrap();
        assert!(cache.read(id).is_some(), "a file at the cap is a tile");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn zoom_follows_the_scale_and_stops_at_nineteen() {
        let world = 2.0 * HALF_WORLD;
        assert_eq!(zoom_for_scale(256.0 / world), 0);
        assert_eq!(zoom_for_scale(256.0 * 4.0 / world), 2);
        assert_eq!(zoom_for_scale(1.0e9), MAX_ZOOM);
        assert_eq!(zoom_for_scale(1.0e-9), 0);
        assert_eq!(zoom_for_scale(f64::NAN), 0);
    }

    #[test]
    fn tile_bounds_tile_the_world() {
        assert_eq!(TileId { z: 0, x: 0, y: 0 }.bounds(), [-HALF_WORLD, -HALF_WORLD, HALF_WORLD, HALF_WORLD]);
        let b = TileId { z: 1, x: 1, y: 0 }.bounds();
        assert_eq!(b, [0.0, 0.0, HALF_WORLD, HALF_WORLD]);
        assert_eq!(TileId { z: 3, x: 4, y: 5 }.url(), "https://tile.openstreetmap.org/3/4/5.png");
    }

    #[test]
    fn a_view_asks_only_for_the_tiles_under_it_at_one_level() {
        // A 512 x 512 view at world scale 2 tiles across: z1, and only the tiles it touches.
        let scale = 512.0 / (2.0 * HALF_WORLD);
        let view = View { cx: 0.0, cy: 0.0, scale, width: 512.0, height: 512.0 };
        let tiles = visible(&view);
        assert!(tiles.iter().all(|t| t.z == 1));
        assert_eq!(tiles.len(), 4);
        let small = View { cx: HALF_WORLD / 2.0, cy: HALF_WORLD / 2.0, scale, width: 100.0, height: 100.0 };
        assert_eq!(visible(&small), vec![TileId { z: 1, x: 1, y: 0 }]);
        // Off the world: nothing.
        let away = View { cx: 5.0 * HALF_WORLD, cy: 0.0, scale, width: 100.0, height: 100.0 };
        assert!(visible(&away).is_empty());
        // A huge window is capped.
        let wide = View { cx: 0.0, cy: 0.0, scale: scale * 64.0, width: 6000.0, height: 6000.0 };
        assert_eq!(visible(&wide).len(), MAX_VISIBLE);
    }

    #[test]
    fn the_cache_is_trimmed_on_the_first_write_and_then_every_thirty_second_of_the_process() {
        let counter = AtomicUsize::new(0);
        let due: Vec<usize> = (0..70).filter(|_| trim_due(&counter)).collect();
        assert_eq!(due, vec![0, 32, 64]);
    }

    #[test]
    fn every_tile_goes_through_the_one_client() {
        let (a, b) = (client().expect("client"), client().expect("client"));
        assert!(std::ptr::eq(a, b));
    }

    #[test]
    fn the_user_agent_names_the_app_and_its_version() {
        let agent = user_agent();
        assert!(agent.starts_with("tablex/"), "{agent}");
        assert!(agent.contains(env!("CARGO_PKG_VERSION")));
        assert!(agent.contains("https://"), "a contact address, as the policy asks: {agent}");
    }

    #[test]
    fn the_cache_round_trips_and_is_trimmed_oldest_first() {
        let dir = std::env::temp_dir().join(format!("tablex-tiles-{}", uuid::Uuid::new_v4()));
        let cache = TileCache::new(dir.clone(), 100);
        let a = TileId { z: 3, x: 1, y: 1 };
        let b = TileId { z: 3, x: 2, y: 1 };
        assert!(cache.read(a).is_none());
        cache.write(a, &png()).unwrap();
        let hit = cache.read(a).unwrap();
        assert!(hit.fresh);
        assert_eq!(hit.bytes, png());
        // Not a PNG: never served from disk.
        std::fs::write(dir.join("3/1/1.png"), b"<html>").unwrap();
        assert!(cache.read(a).is_none());
        cache.write(a, &png()).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        cache.write(b, &png()).unwrap();
        // 80 bytes of tiles: over a cap of 60, the older one goes.
        let kept = TileCache::new(dir.clone(), 60).trim();
        assert_eq!(kept, 40);
        assert!(cache.read(a).is_none() && cache.read(b).is_some());
        assert_eq!(std::fs::read_dir(dir.join("3/2")).unwrap().count(), 1, "no temporary file is left behind");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
