//! Geometry values for the Map view: what a cell or a column of geometry holds, read once into flat
//! buffers the map draws from.
//!
//! * [`parse`] reads the forms a database hands out: WKB and EWKB (PostgreSQL / PostGIS, DuckDB, Oracle
//!   spatial exports), MySQL / MariaDB's internal form (a 4-byte SRID, then WKB), SQL Server's own
//!   `geometry` / `geography` serialization, and WKT / EWKT text. Hex text of a binary form (what a
//!   PostGIS column prints) is decoded first.
//! * [`GeoSet`] keeps every shape of a result as three flat vectors (the coordinates, where each part
//!   ends, one small record per shape), so tens of thousands of shapes cost a few allocations in all
//!   and drawing walks plain slices. A multi-part value becomes one record per part, all of the same
//!   row.
//! * [`View`] is the pan / zoom transform and the tick maths of the axes. It is plain `f64` maths with no
//!   GPUI types, so it is tested without a window.
//! * [`tiles`] is the opt-in OpenStreetMap raster layer: tile maths, the disk cache and the fetch rules.

pub mod clip;
pub mod parse;
pub mod tiles;
pub mod view;

pub use parse::{Hint, ParseError, Parser};

use std::sync::OnceLock;
use std::ops::Range;

/// What a shape is drawn as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Point,
    Line,
    /// One exterior ring first, then the holes.
    Polygon,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Point => "Point",
            Self::Line => "LineString",
            Self::Polygon => "Polygon",
        }
    }
}

/// One drawable shape: a point, a line or a polygon with its holes.
#[derive(Debug, Clone, Copy)]
pub struct Shape {
    /// The display row of the value it came from (the row of the grid).
    pub row: u32,
    pub kind: Kind,
    /// Index of its first part in the part table; a point has one part of one coordinate.
    part_start: u32,
    part_count: u32,
    /// `[min x, min y, max x, max y]`.
    pub bbox: [f64; 4],
}

/// Everything the map draws, in flat buffers (see the module docs).
#[derive(Debug, Default)]
pub struct GeoSet {
    /// `x0, y0, x1, y1, ...` of every part, one after the other.
    coords: Vec<f64>,
    /// Where each part ends, as a count of coordinates (not of numbers) from the start of `coords`.
    part_ends: Vec<u32>,
    shapes: Vec<Shape>,
    bounds: Option<[f64; 4]>,
    srid: Option<u32>,
    /// Values that held no drawable shape because they were malformed or of a kind the map cannot draw.
    skipped: u32,
    /// Why the first of them was skipped, with its row.
    first_issue: Option<(u32, ParseError)>,
    /// The coordinates as Web Mercator metres, made on the first request (longitude / latitude data
    /// drawn over the OpenStreetMap layer).
    mercator: OnceLock<Vec<f64>>,
}

impl GeoSet {
    pub fn shapes(&self) -> &[Shape] {
        &self.shapes
    }

    pub fn len(&self) -> usize {
        self.shapes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.shapes.is_empty()
    }

    /// `[min x, min y, max x, max y]` of everything, in the data's own coordinates.
    pub fn bounds(&self) -> Option<[f64; 4]> {
        self.bounds
    }

    /// The first spatial reference id the values named (EWKB, `SRID=` text, MySQL, SQL Server).
    pub fn srid(&self) -> Option<u32> {
        self.srid
    }

    pub fn skipped(&self) -> u32 {
        self.skipped
    }

    pub fn first_issue(&self) -> Option<(u32, ParseError)> {
        self.first_issue
    }

    #[cfg(test)]
    pub fn vertex_count(&self) -> usize {
        self.coords.len() / 2
    }

    /// The numbers of part `index` in `coords` (or in [`Self::mercator`]).
    pub fn part_range(&self, index: u32) -> Range<usize> {
        let index = index as usize;
        let start = if index == 0 { 0 } else { self.part_ends[index - 1] as usize };
        2 * start..2 * self.part_ends[index] as usize
    }

    /// The parts of `shape`, as indices for [`Self::part_range`].
    pub fn parts_of(&self, shape: &Shape) -> Range<u32> {
        shape.part_start..shape.part_start + shape.part_count
    }

    pub fn coords(&self) -> &[f64] {
        &self.coords
    }

    /// The coordinates as Web Mercator metres: the data is taken as longitude / latitude degrees.
    pub fn mercator(&self) -> &[f64] {
        self.mercator.get_or_init(|| {
            let mut out = Vec::with_capacity(self.coords.len());
            for pair in self.coords.as_chunks::<2>().0 {
                out.push(view::mercator_x(pair[0]));
                out.push(view::mercator_y(pair[1]));
            }
            out
        })
    }

    /// Whether the data reads as longitude / latitude: a geographic SRID, or none and every value inside
    /// the globe.
    pub fn is_geographic(&self) -> bool {
        match self.srid {
            Some(srid) => matches!(srid, 4326 | 4269 | 4267 | 4258 | 4019 | 4619 | 4979 | 4283 | 4230),
            None => self
                .bounds
                .is_some_and(|b| b[0] >= -180.0 && b[2] <= 180.0 && b[1] >= -90.0 && b[3] <= 90.0),
        }
    }

    /// Whether the OpenStreetMap layer can sit under the data: SRID 4326 (degrees) or 3857 (Web Mercator).
    pub fn tile_projection(&self) -> Option<TileSource> {
        match self.srid {
            Some(4326) => Some(TileSource::Degrees),
            Some(3857 | 900913) => Some(TileSource::Metres),
            _ => None,
        }
    }

    /// Parses `text` (hex EWKB, WKT, ...) as a single value on row 0, for the value panel.
    pub fn from_text(text: &str, hint: Hint) -> Self {
        let mut builder = GeoBuilder::default();
        let mut parser = Parser::default();
        builder.set_row(0);
        builder.add_text(&mut parser, text, hint);
        builder.finish()
    }

    /// Parses `bytes` (WKB, MySQL, SQL Server) as a single value on row 0, for the value panel.
    pub fn from_bytes(bytes: &[u8], hint: Hint) -> Self {
        let mut builder = GeoBuilder::default();
        let mut parser = Parser::default();
        builder.set_row(0);
        builder.add_bytes(&mut parser, bytes, hint);
        builder.finish()
    }
}

/// How the data's coordinates map onto the tiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TileSource {
    /// SRID 4326: longitude / latitude degrees.
    Degrees,
    /// SRID 3857: Web Mercator metres.
    Metres,
}

/// A point to roll the builder back to when a value fails halfway.
#[derive(Debug, Clone, Copy)]
pub struct Checkpoint {
    coords: usize,
    parts: usize,
    shapes: usize,
    bounds: Option<[f64; 4]>,
}

/// Collects shapes into a [`GeoSet`]. The parsers write into it directly, so a value is read
/// once and never copied into an intermediate tree.
#[derive(Debug, Default)]
pub struct GeoBuilder {
    set: GeoSet,
    row: u32,
    open: Option<Open>,
}

#[derive(Debug)]
struct Open {
    kind: Kind,
    part_start: u32,
    bbox: [f64; 4],
    /// Index (in coordinates) where the current part began.
    part_from: usize,
}

const EMPTY_BOX: [f64; 4] = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];

impl GeoBuilder {
    pub fn set_row(&mut self, row: usize) {
        self.row = u32::try_from(row).unwrap_or(u32::MAX);
    }

    pub fn checkpoint(&self) -> Checkpoint {
        Checkpoint {
            coords: self.set.coords.len(),
            parts: self.set.part_ends.len(),
            shapes: self.set.shapes.len(),
            bounds: self.set.bounds,
        }
    }

    /// Whether a vertex added since `since` lies past latitude 90 degrees (north or south) when its y is read as one.
    pub fn latitude_past_90_since(&self, since: Checkpoint) -> bool {
        self.set.coords[2 * since.coords..].as_chunks::<2>().0.iter().any(|pair| pair[1].abs() > 90.0)
    }

    /// Drops everything added since `to` (including a shape left open by a failed value).
    pub fn rollback(&mut self, to: Checkpoint) {
        self.open = None;
        self.set.coords.truncate(to.coords);
        self.set.part_ends.truncate(to.parts);
        self.set.shapes.truncate(to.shapes);
        self.set.bounds = to.bounds;
    }

    pub fn note_srid(&mut self, srid: u32) {
        self.set.srid.get_or_insert(srid);
    }

    /// Starts a shape; its parts follow, then [`Self::end`].
    pub fn begin(&mut self, kind: Kind) {
        self.open = Some(Open {
            kind,
            part_start: self.set.part_ends.len() as u32,
            bbox: EMPTY_BOX,
            part_from: self.set.coords.len() / 2,
        });
    }

    /// Adds a vertex to the current part; a vertex that is not finite is left out.
    pub fn coord(&mut self, x: f64, y: f64) {
        let Some(open) = self.open.as_mut() else { return };
        if !(x.is_finite() && y.is_finite()) {
            return;
        }
        open.bbox[0] = open.bbox[0].min(x);
        open.bbox[1] = open.bbox[1].min(y);
        open.bbox[2] = open.bbox[2].max(x);
        open.bbox[3] = open.bbox[3].max(y);
        self.set.coords.push(x);
        self.set.coords.push(y);
    }

    /// Ends the current part (a line, or one ring of a polygon). A ring is left open (the closing
    /// vertex that repeats the first is dropped) and wound counter-clockwise when it is the exterior,
    /// clockwise when it is a hole, so one non-zero fill draws every polygon of a batch correctly,
    /// holes included, even where polygons overlap.
    pub fn end_part(&mut self) {
        let Some(open) = self.open.as_mut() else { return };
        let from = open.part_from;
        let mut to = self.set.coords.len() / 2;
        if open.kind == Kind::Polygon {
            if to - from >= 2 && self.set.coords[2 * from..2 * from + 2] == self.set.coords[2 * to - 2..2 * to] {
                self.set.coords.truncate(2 * to - 2);
                to -= 1;
            }
            if to - from < 3 {
                self.set.coords.truncate(2 * from);
                return;
            }
            let exterior = self.set.part_ends.len() as u32 == open.part_start;
            let slice = &mut self.set.coords[2 * from..2 * to];
            if (signed_area(slice) > 0.0) != exterior {
                reverse_pairs(slice);
            }
        } else if open.kind == Kind::Line && to - from < 2 {
            self.set.coords.truncate(2 * from);
            return;
        }
        if to > from {
            self.set.part_ends.push(to as u32);
        }
        open.part_from = to;
    }

    /// Closes the shape; false (and nothing is kept) when it came out empty.
    pub fn end(&mut self) -> bool {
        // A part still being written (the caller did not end it) belongs to the shape.
        if self.open.as_ref().is_some_and(|open| self.set.coords.len() / 2 > open.part_from) {
            self.end_part();
        }
        let Some(open) = self.open.take() else { return false };
        self.finish_shape(open)
    }

    fn finish_shape(&mut self, open: Open) -> bool {
        let part_count = self.set.part_ends.len() as u32 - open.part_start;
        if part_count == 0 || open.bbox[0] > open.bbox[2] {
            return false;
        }
        self.set.shapes.push(Shape {
            row: self.row,
            kind: open.kind,
            part_start: open.part_start,
            part_count,
            bbox: open.bbox,
        });
        let bounds = self.set.bounds.get_or_insert(open.bbox);
        bounds[0] = bounds[0].min(open.bbox[0]);
        bounds[1] = bounds[1].min(open.bbox[1]);
        bounds[2] = bounds[2].max(open.bbox[2]);
        bounds[3] = bounds[3].max(open.bbox[3]);
        true
    }

    /// Parses one text value (hex WKB, WKT, ...) as the current row. A value that cannot be read
    /// leaves nothing behind and is counted as skipped. Returns the shapes it added.
    pub fn add_text(&mut self, parser: &mut Parser, text: &str, hint: Hint) -> usize {
        let at = self.checkpoint();
        let result = parser.text(self, text, hint);
        self.settle(at, result)
    }

    /// Parses one binary value (WKB, MySQL, SQL Server) as the current row; see [`Self::add_text`].
    pub fn add_bytes(&mut self, parser: &mut Parser, bytes: &[u8], hint: Hint) -> usize {
        let at = self.checkpoint();
        let result = parser.bytes(self, bytes, hint);
        self.settle(at, result)
    }

    fn settle(&mut self, at: Checkpoint, result: Result<usize, ParseError>) -> usize {
        match result {
            Ok(added) => added,
            Err(error) => {
                self.rollback(at);
                self.set.skipped += 1;
                self.set.first_issue.get_or_insert((self.row, error));
                0
            }
        }
    }

    pub fn finish(mut self) -> GeoSet {
        self.open = None;
        self.set.coords.shrink_to_fit();
        self.set.part_ends.shrink_to_fit();
        self.set.shapes.shrink_to_fit();
        self.set
    }
}

/// Twice the signed area of a ring of `x, y` pairs (positive when counter-clockwise).
fn signed_area(ring: &[f64]) -> f64 {
    let n = ring.len() / 2;
    let mut sum = 0.0;
    // Relative to the first vertex: keeps the products small for coordinates far from the origin.
    let (ox, oy) = (ring[0], ring[1]);
    for i in 0..n {
        let j = (i + 1) % n;
        let (ax, ay) = (ring[2 * i] - ox, ring[2 * i + 1] - oy);
        let (bx, by) = (ring[2 * j] - ox, ring[2 * j + 1] - oy);
        sum += ax * by - bx * ay;
    }
    sum
}

fn reverse_pairs(ring: &mut [f64]) {
    let n = ring.len() / 2;
    for i in 0..n / 2 {
        let j = n - 1 - i;
        ring.swap(2 * i, 2 * j);
        ring.swap(2 * i + 1, 2 * j + 1);
    }
}

/// Whether a column of this declared type holds geometry, may hold it (look at the values), or does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnGeo {
    No,
    /// Declared as a spatial type.
    Declared(Hint),
    /// A text or binary column: geometry when its values look like it.
    Sniff(Hint),
}

/// Classifies a column by its declared type (`geometry(Point,4326)`, `geography`, `point`, `udt`, ...). SQL
/// Server's `geometry` and `geography` columns arrive under those names.
pub fn classify_column(type_name: &str) -> ColumnGeo {
    let lower = type_name.trim().to_ascii_lowercase();
    let base = lower
        .split(['(', ' ', ':', ','])
        .next()
        .unwrap_or_default()
        .trim_matches('"');
    let base = base.rsplit('.').next().unwrap_or(base);
    match base {
        "geography" => ColumnGeo::Declared(Hint::SqlServerGeography),
        "geometry" | "geom" | "st_geometry" => ColumnGeo::Declared(Hint::Geometry),
        // PostgreSQL's own `point`, `polygon`, `path`, `box`, `lseg` and `circle` print as `(x,y)` and the like.
        "point" | "linestring" | "polygon" | "multipoint" | "multilinestring" | "multipolygon" | "geometrycollection"
        | "geomcollection" | "geometry_collection" | "path" | "box" | "lseg" | "circle" => ColumnGeo::Declared(Hint::Auto),
        // A SQL Server driver that does not name the CLR type: `geometry`, `geography` and `hierarchyid` look alike.
        "udt" => ColumnGeo::Sniff(Hint::SqlServer),
        "text" | "varchar" | "character" | "char" | "bpchar" | "string" | "longtext" | "mediumtext" | "blob"
        | "longblob" | "mediumblob" | "tinyblob" | "bytea" | "binary" | "varbinary" | "bytes" | "unknown" | "" => {
            ColumnGeo::Sniff(Hint::Auto)
        }
        _ => ColumnGeo::No,
    }
}

#[cfg(test)]
mod tests;
