use super::parse::{bytes_look_like_geometry, bytes_look_like_sql_server, text_looks_like_geometry};
use super::*;

type Xy = (f64, f64);

/// A geometry to encode, whatever the byte layout.
enum G {
    P(Xy),
    L(Vec<Xy>),
    Poly(Vec<Vec<Xy>>),
    Multi(u32, Vec<G>),
}

struct Enc {
    little: bool,
    out: Vec<u8>,
}

impl Enc {
    fn u32(&mut self, v: u32) {
        self.out.extend(if self.little { v.to_le_bytes() } else { v.to_be_bytes() });
    }

    fn f64(&mut self, v: f64) {
        self.out.extend(if self.little { v.to_le_bytes() } else { v.to_be_bytes() });
    }

    fn xy(&mut self, (x, y): Xy, z: bool) {
        self.f64(x);
        self.f64(y);
        if z {
            self.f64(99.0);
        }
    }

    /// `ewkb`: flag bits (Z and SRID in the type word); else ISO codes (1000 + type for Z).
    fn geometry(&mut self, g: &G, srid: Option<u32>, z: bool, ewkb: bool) {
        self.out.push(u8::from(self.little));
        let code = match g {
            G::P(_) => 1,
            G::L(_) => 2,
            G::Poly(_) => 3,
            G::Multi(code, _) => *code,
        };
        let mut word = code;
        if z {
            word |= if ewkb { 0x8000_0000 } else { 1000 };
        }
        if srid.is_some() {
            word |= 0x2000_0000;
        }
        self.u32(word);
        if let Some(srid) = srid {
            self.u32(srid);
        }
        match g {
            G::P(p) => self.xy(*p, z),
            G::L(points) => {
                self.u32(points.len() as u32);
                points.iter().for_each(|p| self.xy(*p, z));
            }
            G::Poly(rings) => {
                self.u32(rings.len() as u32);
                for ring in rings {
                    self.u32(ring.len() as u32);
                    ring.iter().for_each(|p| self.xy(*p, z));
                }
            }
            G::Multi(_, members) => {
                self.u32(members.len() as u32);
                // Members carry their own header and no SRID.
                members.iter().for_each(|m| self.geometry(m, None, z, ewkb));
            }
        }
    }
}

fn wkb(g: &G, little: bool, srid: Option<u32>, z: bool, ewkb: bool) -> Vec<u8> {
    let mut enc = Enc { little, out: Vec::new() };
    enc.geometry(g, srid, z, ewkb);
    enc.out
}

fn square() -> Vec<Xy> {
    vec![(0.0, 0.0), (4.0, 0.0), (4.0, 4.0), (0.0, 4.0), (0.0, 0.0)]
}

fn hole() -> Vec<Xy> {
    vec![(1.0, 1.0), (1.0, 3.0), (3.0, 3.0), (3.0, 1.0), (1.0, 1.0)]
}

/// One of each OGC type, as the shapes a value of it makes.
fn samples() -> Vec<(G, usize, Kind)> {
    vec![
        (G::P((1.0, 2.0)), 1, Kind::Point),
        (G::L(vec![(0.0, 0.0), (1.0, 1.0), (2.0, 0.5)]), 1, Kind::Line),
        (G::Poly(vec![square(), hole()]), 1, Kind::Polygon),
        (G::Multi(4, vec![G::P((1.0, 1.0)), G::P((2.0, 2.0)), G::P((3.0, 3.0))]), 3, Kind::Point),
        (G::Multi(5, vec![G::L(vec![(0.0, 0.0), (1.0, 1.0)]), G::L(vec![(5.0, 5.0), (6.0, 5.0)])]), 2, Kind::Line),
        (G::Multi(6, vec![G::Poly(vec![square()]), G::Poly(vec![square(), hole()])]), 2, Kind::Polygon),
        (G::Multi(7, vec![G::P((1.0, 1.0)), G::L(vec![(0.0, 0.0), (3.0, 3.0)]), G::Poly(vec![square()])]), 3, Kind::Point),
    ]
}

fn kinds(set: &GeoSet) -> Vec<Kind> {
    set.shapes().iter().map(|s| s.kind).collect()
}

/// Every shape's parts lie inside the coordinate buffer and inside the shape's box.
fn assert_sound(set: &GeoSet) {
    for shape in set.shapes() {
        assert!(shape.bbox[0] <= shape.bbox[2] && shape.bbox[1] <= shape.bbox[3]);
        for part in set.parts_of(shape) {
            let range = set.part_range(part);
            assert!(range.end <= set.coords().len() && range.start <= range.end);
            for pair in set.coords()[range].as_chunks::<2>().0 {
                assert!(pair[0] >= shape.bbox[0] && pair[0] <= shape.bbox[2]);
                assert!(pair[1] >= shape.bbox[1] && pair[1] <= shape.bbox[3]);
            }
        }
    }
}

#[test]
fn wkb_of_every_type_in_both_byte_orders_and_with_z() {
    for (geometry, shapes, first_kind) in samples() {
        for little in [true, false] {
            for (z, ewkb) in [(false, true), (true, true), (true, false)] {
                let bytes = wkb(&geometry, little, None, z, ewkb);
                let set = GeoSet::from_bytes(&bytes, Hint::Auto);
                assert_eq!(set.len(), shapes, "little {little} z {z} ewkb {ewkb}");
                assert_eq!(set.skipped(), 0);
                assert_eq!(kinds(&set)[0], first_kind);
                assert_sound(&set);
                assert!(set.srid().is_none());
            }
        }
    }
}

#[test]
fn a_point_keeps_its_coordinates_and_the_z_value_is_left_out() {
    let set = GeoSet::from_bytes(&wkb(&G::P((105.8, 21.0)), true, None, true, true), Hint::Auto);
    assert_eq!(set.bounds(), Some([105.8, 21.0, 105.8, 21.0]));
    assert_eq!(set.coords(), &[105.8, 21.0]);
}

#[test]
fn ewkb_carries_the_srid_and_postgis_hex_is_read() {
    // `SELECT 'SRID=4326;POINT(1 2)'::geometry` as PostGIS prints it.
    let set = GeoSet::from_text("0101000020E6100000000000000000F03F0000000000000040", Hint::Auto);
    assert_eq!((set.len(), set.srid()), (1, Some(4326)));
    assert_eq!(set.bounds(), Some([1.0, 2.0, 1.0, 2.0]));
    assert_eq!(set.tile_projection(), Some(TileSource::Degrees));
    assert!(set.is_geographic());
    // The same, lower case, behind `\x` and `0x`, and big endian.
    for text in [
        "0101000020e6100000000000000000f03f0000000000000040",
        "\\x0101000020E6100000000000000000F03F0000000000000040",
        "0x0101000020E6100000000000000000F03F0000000000000040",
    ] {
        assert_eq!(GeoSet::from_text(text, Hint::Auto).srid(), Some(4326), "{text}");
    }
    let big = wkb(&G::Poly(vec![square()]), false, Some(3857), false, true);
    let set = GeoSet::from_bytes(&big, Hint::Auto);
    assert_eq!((set.len(), set.srid()), (1, Some(3857)));
    assert_eq!(set.tile_projection(), Some(TileSource::Metres));
}

#[test]
fn mysql_internal_form_is_an_srid_then_wkb() {
    let mut value = 4326u32.to_le_bytes().to_vec();
    value.extend(wkb(&G::L(vec![(10.0, 20.0), (11.0, 21.0)]), true, None, false, true));
    for hint in [Hint::MySql, Hint::Auto] {
        let set = GeoSet::from_bytes(&value, hint);
        assert_eq!((set.len(), set.srid(), set.skipped()), (1, Some(4326), 0), "{hint:?}");
        assert_eq!(set.bounds(), Some([10.0, 20.0, 11.0, 21.0]));
    }
    // SRID 0 (the default of a column with none): the value starts with four zero bytes.
    let mut value = 0u32.to_le_bytes().to_vec();
    value.extend(wkb(&G::P((3.0, 4.0)), true, None, false, true));
    let set = GeoSet::from_bytes(&value, Hint::Auto);
    assert_eq!((set.len(), set.srid()), (1, None));
    assert_eq!(set.bounds(), Some([3.0, 4.0, 3.0, 4.0]));
}

#[test]
fn mysql_drivers_print_wkt_with_the_srid_in_front() {
    let set = GeoSet::from_text("SRID=4326;POINT (105.85 21.03)", Hint::Auto);
    assert_eq!((set.len(), set.srid()), (1, Some(4326)));
    // The shape the driver prints for a kind it does not decode: the whole internal value in hex.
    let mut value = 0u32.to_le_bytes().to_vec();
    value.extend(wkb(&G::P((3.0, 4.0)), true, None, false, true));
    let hex: String = value.iter().map(|b| format!("{b:02X}")).collect();
    let set = GeoSet::from_text(&format!("WKB(0x{hex})"), Hint::Auto);
    assert_eq!(set.bounds(), Some([3.0, 4.0, 3.0, 4.0]));
}

// ---- SQL Server -------------------------------------------------------------------------------------

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend(v.to_le_bytes());
}

fn put_f64(out: &mut Vec<u8>, v: f64) {
    out.extend(v.to_le_bytes());
}

/// SQL Server header: SRID, version 1, properties.
fn mssql_header(srid: u32, version: u8, props: u8) -> Vec<u8> {
    let mut out = Vec::new();
    put_u32(&mut out, srid);
    out.push(version);
    out.push(props);
    out
}

/// The general layout: points, figures `(attribute, first point)`, shapes `(parent, first figure, type)`.
fn mssql_general(srid: u32, version: u8, points: &[Xy], figures: &[(u8, u32)], shapes: &[(i32, i32, u8)]) -> Vec<u8> {
    let mut out = mssql_header(srid, version, 0x04);
    put_u32(&mut out, points.len() as u32);
    for (a, b) in points {
        put_f64(&mut out, *a);
        put_f64(&mut out, *b);
    }
    put_u32(&mut out, figures.len() as u32);
    for (attribute, first) in figures {
        out.push(*attribute);
        put_u32(&mut out, *first);
    }
    put_u32(&mut out, shapes.len() as u32);
    for (parent, figure, kind) in shapes {
        out.extend(parent.to_le_bytes());
        out.extend(figure.to_le_bytes());
        out.push(*kind);
    }
    out
}

#[test]
fn sql_server_single_point_and_single_segment() {
    // `geometry::Point(1, 2, 0)`: properties valid + single point.
    let mut point = mssql_header(0, 1, 0x0C);
    put_f64(&mut point, 1.0);
    put_f64(&mut point, 2.0);
    let set = GeoSet::from_bytes(&point, Hint::SqlServer);
    assert_eq!((set.len(), set.bounds(), set.srid()), (1, Some([1.0, 2.0, 1.0, 2.0]), None));
    // The same with Z and M values after the coordinates.
    let mut zm = mssql_header(0, 1, 0x0F);
    for v in [1.0, 2.0, 7.0, 8.0] {
        put_f64(&mut zm, v);
    }
    assert_eq!(GeoSet::from_bytes(&zm, Hint::SqlServer).bounds(), Some([1.0, 2.0, 1.0, 2.0]));
    // A single line segment: properties valid + line.
    let mut line = mssql_header(32634, 1, 0x14);
    for v in [0.0, 0.0, 10.0, 5.0] {
        put_f64(&mut line, v);
    }
    let set = GeoSet::from_bytes(&line, Hint::SqlServer);
    assert_eq!((kinds(&set), set.bounds(), set.srid()), (vec![Kind::Line], Some([0.0, 0.0, 10.0, 5.0]), Some(32634)));
}

#[test]
fn sql_server_polygon_with_a_hole_and_multi_shapes() {
    let ring: Vec<Xy> = square();
    let inner: Vec<Xy> = hole();
    let points: Vec<Xy> = ring.iter().chain(inner.iter()).copied().collect();
    // Polygon: exterior ring (attribute 2) then interior ring (attribute 0).
    let polygon = mssql_general(0, 1, &points, &[(2, 0), (0, 5)], &[(-1, 0, 3)]);
    let set = GeoSet::from_bytes(&polygon, Hint::SqlServer);
    assert_eq!((kinds(&set), set.skipped()), (vec![Kind::Polygon], 0));
    assert_eq!(set.bounds(), Some([0.0, 0.0, 4.0, 4.0]));
    assert_eq!(set.parts_of(&set.shapes()[0]).len(), 2, "exterior and hole");
    assert_sound(&set);
    // MultiPolygon of two squares: the container shape draws nothing, each polygon its own.
    let other: Vec<Xy> = square().iter().map(|(x, y)| (x + 10.0, *y)).collect();
    let both: Vec<Xy> = ring.iter().chain(other.iter()).copied().collect();
    let multi = mssql_general(4326, 2, &both, &[(2, 0), (2, 5)], &[(-1, 0, 6), (0, 0, 3), (0, 1, 3)]);
    let set = GeoSet::from_bytes(&multi, Hint::SqlServerGeometry);
    assert_eq!((kinds(&set), set.srid()), (vec![Kind::Polygon, Kind::Polygon], Some(4326)));
    assert_eq!(set.bounds(), Some([0.0, 0.0, 14.0, 4.0]));
    // MultiPoint and a collection with a line.
    let pts = [(1.0, 1.0), (2.0, 2.0), (5.0, 0.0), (6.0, 3.0)];
    let mp = mssql_general(0, 1, &pts[..2], &[(1, 0), (1, 1)], &[(-1, 0, 4), (0, 0, 1), (0, 1, 1)]);
    assert_eq!(kinds(&GeoSet::from_bytes(&mp, Hint::SqlServer)), vec![Kind::Point, Kind::Point]);
    let collection = mssql_general(0, 1, &pts, &[(1, 0), (1, 1), (1, 2)], &[(-1, 0, 7), (0, 0, 1), (0, 1, 1), (0, 2, 2)]);
    assert_eq!(kinds(&GeoSet::from_bytes(&collection, Hint::SqlServer)), vec![Kind::Point, Kind::Point, Kind::Line]);
    let lines = mssql_general(0, 1, &pts, &[(1, 0), (1, 2)], &[(-1, 0, 5), (0, 0, 2), (0, 1, 2)]);
    assert_eq!(kinds(&GeoSet::from_bytes(&lines, Hint::SqlServer)), vec![Kind::Line, Kind::Line]);
}

#[test]
fn sql_server_geography_stores_latitude_first() {
    // Hanoi: latitude 21.03, longitude 105.85. Point(lat, lon, srid) is serialised lat first.
    let mut point = mssql_header(4326, 1, 0x0C);
    put_f64(&mut point, 21.03);
    put_f64(&mut point, 105.85);
    // By the declared type, and by the geographic SRID alone.
    for hint in [Hint::SqlServerGeography, Hint::SqlServer, Hint::Auto] {
        let set = GeoSet::from_bytes(&point, hint);
        assert_eq!(set.bounds(), Some([105.85, 21.03, 105.85, 21.03]), "{hint:?}");
    }
    // Declared geometry keeps the stored order.
    let set = GeoSet::from_bytes(&point, Hint::SqlServerGeometry);
    assert_eq!(set.bounds(), Some([21.03, 105.85, 21.03, 105.85]));
}

/// A SQL Server single point: SRID, then the two numbers as stored.
fn mssql_point(srid: u32, first: f64, second: f64) -> Vec<u8> {
    let mut point = mssql_header(srid, 1, 0x0C);
    put_f64(&mut point, first);
    put_f64(&mut point, second);
    point
}

#[test]
fn a_declared_geometry_column_is_read_as_x_y_whatever_its_srid_and_a_declared_geography_as_latitude_first() {
    use ColumnGeo::*;
    assert_eq!(classify_column("geometry"), Declared(Hint::Geometry));
    assert_eq!(classify_column("geography"), Declared(Hint::SqlServerGeography));
    // A planar value with a geographic SRID: x = 105.85, y = 21.03 stored as x then y.
    let planar = mssql_point(4326, 105.85, 21.03);
    for name in ["geometry", "GEOMETRY"] {
        let Declared(hint) = classify_column(name) else { panic!("{name}") };
        assert_eq!(GeoSet::from_bytes(&planar, hint).bounds(), Some([105.85, 21.03, 105.85, 21.03]), "{name}");
    }
    // The same SRID but x = 21.03, y = 55.0 (a valid latitude in both orders): a declared geometry is not swapped.
    let ambiguous = mssql_point(4326, 21.03, 55.0);
    assert_eq!(GeoSet::from_bytes(&ambiguous, Hint::Geometry).bounds(), Some([21.03, 55.0, 21.03, 55.0]));
    // A geography stores latitude first.
    let Declared(hint) = classify_column("geography") else { panic!() };
    assert_eq!(GeoSet::from_bytes(&ambiguous, hint).bounds(), Some([55.0, 21.03, 55.0, 21.03]));
    // A declared geometry still reads PostGIS and MySQL forms first.
    let hex = "0101000020E6100000000000000000F03F0000000000000040";
    assert_eq!(GeoSet::from_text(hex, Hint::Geometry).bounds(), Some([1.0, 2.0, 1.0, 2.0]));
    let mut mysql = 4326u32.to_le_bytes().to_vec();
    mysql.extend(wkb(&G::P((3.0, 4.0)), true, None, false, false));
    assert_eq!(GeoSet::from_bytes(&mysql, Hint::Geometry).bounds(), Some([3.0, 4.0, 3.0, 4.0]));
}

#[test]
fn an_unnamed_value_read_as_geography_that_leaves_the_globe_is_read_again_as_geometry() {
    // x = 105.85, y = 21.03 with a geographic SRID: as a geography its latitude would be 105.85.
    let planar = mssql_point(4326, 105.85, 21.03);
    for hint in [Hint::SqlServer, Hint::Auto] {
        let set = GeoSet::from_bytes(&planar, hint);
        assert_eq!((set.bounds(), set.srid(), set.skipped()), (Some([105.85, 21.03, 105.85, 21.03]), Some(4326), 0), "{hint:?}");
    }
    // A polygon too: one vertex that would be past latitude 90 is enough.
    let ring: Vec<Xy> = vec![(10.0, 20.0), (95.0, 30.0), (30.0, 40.0), (10.0, 20.0)];
    let polygon = mssql_general(4326, 1, &ring, &[(2, 0)], &[(-1, 0, 3)]);
    let set = GeoSet::from_bytes(&polygon, Hint::SqlServer);
    assert_eq!((set.bounds(), set.len(), set.srid()), (Some([10.0, 20.0, 95.0, 40.0]), 1, Some(4326)), "x, y as stored");
    // Inside the globe it stays a geography (latitude first), as before.
    let valid = mssql_point(4326, 21.03, 105.85);
    assert_eq!(GeoSet::from_bytes(&valid, Hint::SqlServer).bounds(), Some([105.85, 21.03, 105.85, 21.03]));
    // A declared geography is never second-guessed.
    assert_eq!(GeoSet::from_bytes(&planar, Hint::SqlServerGeography).bounds(), Some([21.03, 105.85, 21.03, 105.85]));
}

#[test]
fn an_empty_shape_owns_no_figures_and_the_shape_before_it_keeps_its_own() {
    // GEOMETRYCOLLECTION (LINESTRING (0 0, 1 1), POINT EMPTY, LINESTRING (5 5, 6 6)): the empty point's first figure is -1.
    let points: Vec<Xy> = vec![(0.0, 0.0), (1.0, 1.0), (5.0, 5.0), (6.0, 6.0)];
    let collection = mssql_general(0, 1, &points, &[(1, 0), (1, 2)], &[(-1, 0, 7), (0, 0, 2), (0, -1, 1), (0, 1, 2)]);
    let set = GeoSet::from_bytes(&collection, Hint::SqlServerGeometry);
    assert_eq!((kinds(&set), set.skipped()), (vec![Kind::Line, Kind::Line], 0));
    assert_eq!(set.vertex_count(), 4, "no vertex is read twice");
    for shape in set.shapes() {
        assert_eq!(set.parts_of(shape).len(), 1);
    }
    assert_eq!(set.bounds(), Some([0.0, 0.0, 6.0, 6.0]));
    // Empty shapes at the end, and several in a row.
    let trailing = mssql_general(0, 1, &points, &[(1, 0), (1, 2)], &[(-1, 0, 7), (0, 0, 2), (0, 1, 2), (0, -1, 1), (0, -1, 2)]);
    let set = GeoSet::from_bytes(&trailing, Hint::SqlServerGeometry);
    assert_eq!((kinds(&set), set.vertex_count()), (vec![Kind::Line, Kind::Line], 4));
    let leading = mssql_general(0, 1, &points, &[(1, 0), (1, 2)], &[(-1, 0, 7), (0, -1, 1), (0, -1, 2), (0, 0, 2), (0, 1, 2)]);
    let set = GeoSet::from_bytes(&leading, Hint::SqlServerGeometry);
    assert_eq!((kinds(&set), set.vertex_count()), (vec![Kind::Line, Kind::Line], 4));
}

#[test]
fn postgresql_geometric_text_forms_are_drawn() {
    let read = |text: &str| GeoSet::from_text(text, Hint::Auto);
    let point = read("(1.5,-2.5)");
    assert_eq!((kinds(&point), point.bounds(), point.srid()), (vec![Kind::Point], Some([1.5, -2.5, 1.5, -2.5]), None));
    // polygon and closed path
    for text in ["((0,0),(4,0),(4,4),(0,4))", " ((0,0), (4,0), (4,4), (0,4)) "] {
        let polygon = read(text);
        assert_eq!((kinds(&polygon), polygon.bounds(), polygon.skipped()), (vec![Kind::Polygon], Some([0.0, 0.0, 4.0, 4.0]), 0), "{text}");
        assert_eq!(polygon.vertex_count(), 4);
    }
    // open path and lseg
    let open = read("[(0,0),(1,1),(2,0)]");
    assert_eq!((kinds(&open), open.vertex_count()), (vec![Kind::Line], 3));
    let segment = read("[(0,0),(3,3)]");
    assert_eq!((kinds(&segment), segment.bounds()), (vec![Kind::Line], Some([0.0, 0.0, 3.0, 3.0])));
    // two vertices in parentheses are a segment, not an area
    assert_eq!(kinds(&read("((0,0),(3,3))")), vec![Kind::Line]);
    // box: two corners, as PostgreSQL prints them (upper right first)
    let rectangle = read("(4,3),(1,0)");
    assert_eq!((kinds(&rectangle), rectangle.bounds(), rectangle.vertex_count()), (vec![Kind::Polygon], Some([1.0, 0.0, 4.0, 3.0]), 4));
    // circle: its centre
    let circle = read("<(2,3),5>");
    assert_eq!((kinds(&circle), circle.bounds()), (vec![Kind::Point], Some([2.0, 3.0, 2.0, 3.0])));
    // exponents and a column declared as one of these types
    assert_eq!(read("(1e3,2.5E-1)").bounds(), Some([1000.0, 0.25, 1000.0, 0.25]));
    for name in ["point", "polygon", "path", "box", "lseg", "circle"] {
        assert!(matches!(classify_column(name), ColumnGeo::Declared(_)), "{name}");
    }
    // Not drawn: a `line` has no extent; broken text is refused, never half drawn.
    for text in ["{1,2,3}", "(1,2", "((1,2),(3,4)", "(1,2) x", "<(1,2)>", "[]", "(,)", "(NaN,1)"] {
        let set = read(text);
        assert_eq!((set.len(), set.skipped()), (0, 1), "{text}");
    }
}

#[test]
fn sql_server_curves_are_reported_not_drawn() {
    let curve = mssql_general(0, 2, &[(0.0, 0.0), (1.0, 1.0), (2.0, 0.0)], &[(3, 0)], &[(-1, 0, 8)]);
    let set = GeoSet::from_bytes(&curve, Hint::SqlServer);
    assert_eq!((set.len(), set.skipped()), (0, 1));
    assert_eq!(set.first_issue().map(|(_, e)| e), Some(ParseError::Unsupported("curve")));
    assert_eq!(set.first_issue().unwrap().1.to_string(), "unsupported shape: curve");
    // A WKB curve (CircularString) too.
    let mut circular = vec![1u8];
    circular.extend(8u32.to_le_bytes());
    circular.extend(0u32.to_le_bytes());
    let set = GeoSet::from_bytes(&circular, Hint::Auto);
    assert_eq!((set.len(), set.skipped()), (0, 1));
    assert!(matches!(set.first_issue(), Some((_, ParseError::Unsupported(_)))));
}

/// `bytes` as a hex string, for the byte strings a server prints.
fn unhex(hex: &str) -> Vec<u8> {
    (0..hex.len() / 2).map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap()).collect()
}

/// MySQL's internal form of a point: SRID, little-endian WKB.
fn mysql_point(srid: u32, x: f64, y: f64) -> Vec<u8> {
    let mut value = srid.to_le_bytes().to_vec();
    value.extend(wkb(&G::P((x, y)), true, None, false, false));
    value
}

#[test]
fn a_sql_server_point_with_a_whole_number_x_is_not_taken_for_a_mysql_curve() {
    // As MySQL's SRID + WKB, `SRID 01 0C x0 x1 x2 x3 ...` is a little-endian value of type 0x0C | x0 << 8 | ...: 12 (a curve) when the
    // low three bytes of x are zero, and that used to end the reading as "curve or surface collection".
    for (name, hex, srid, at) in [
        ("POINT(100 200)", "00000000010C00000000000059400000000000006940", None, [100.0, 200.0]),
        ("geometry::Point(1, 2, 0)", "00000000010C000000000000F03F0000000000000040", None, [1.0, 2.0]),
        // geometry::STGeomFromText('POINT(500000 4649776)', 32633)
        ("POINT(500000 4649776)", "797F0000010C0000000080841E4100000000CCBC5141", Some(32633), [500000.0, 4649776.0]),
    ] {
        let bytes = unhex(hex);
        assert_eq!(bytes.len(), 22, "{name}");
        for hint in [Hint::Geometry, Hint::SqlServerGeometry, Hint::SqlServer, Hint::Auto, Hint::MySql] {
            let set = GeoSet::from_bytes(&bytes, hint);
            assert_eq!((set.len(), set.skipped(), set.first_issue()), (1, 0, None), "{name} {hint:?}");
            assert_eq!(set.bounds(), Some([at[0], at[1], at[0], at[1]]), "{name} {hint:?}");
            assert_eq!(set.srid(), srid, "{name} {hint:?}");
        }
    }
}

#[test]
fn no_point_of_one_form_reads_as_a_point_of_another() {
    const SRIDS: [u32; 9] = [0, 1, 256, 3857, 4326, 32633, 65536, 0x0100_0000, 0xE610_0000];
    const NUMBERS: [f64; 19] = [
        0.0, 1.0, 2.0, 100.0, 200.0, -100.0, 255.0, 256.0, 65536.0, 16_777_216.0, 500_000.0, 4_649_776.0, 1.5, 0.5, 105.85, 21.03, -0.0, 1e10, 12.0,
    ];
    let planar = |srid: u32| !(4000..5000).contains(&srid);
    for srid in SRIDS {
        for x in NUMBERS {
            for y in NUMBERS {
                let expected = Some([x, y, x, y]);
                let mysql = mysql_point(srid, x, y);
                let sql_server = mssql_point(srid, x, y);
                // A value of one form is read as that form's value whatever the hint puts first (only a SQL Server value that is
                // guessed to be a geography, from a geographic SRID with no hint to say otherwise, swaps its numbers).
                for hint in [Hint::Auto, Hint::MySql, Hint::Geometry, Hint::SqlServer, Hint::SqlServerGeometry, Hint::SqlServerGeography] {
                    let set = GeoSet::from_bytes(&mysql, hint);
                    assert_eq!((set.bounds(), set.skipped()), (expected, 0), "MySQL {srid} {x} {y} {hint:?}");
                    if matches!(hint, Hint::SqlServerGeography) || (matches!(hint, Hint::Auto | Hint::MySql | Hint::SqlServer) && !planar(srid)) {
                        continue;
                    }
                    let set = GeoSet::from_bytes(&sql_server, hint);
                    assert_eq!((set.bounds(), set.skipped()), (expected, 0), "SQL Server {srid} {x} {y} {hint:?}");
                }
            }
        }
    }
}

#[test]
fn when_no_form_reads_a_value_the_first_forms_error_is_reported_and_a_shape_not_drawn_wins_over_it() {
    // Nothing reads it: the error is the one of the form the hint puts first.
    let junk = [0xFFu8; 12];
    for (hint, first) in [(Hint::Auto, ParseError::Invalid("byte order")), (Hint::SqlServer, ParseError::Invalid("version"))] {
        let set = GeoSet::from_bytes(&junk, hint);
        assert_eq!((set.len(), set.skipped(), set.first_issue().map(|(_, e)| e)), (0, 1, Some(first)), "{hint:?}");
    }
    // A SQL Server curve under a hint that tries WKB first is still a curve, not "not a geometry".
    let curve = mssql_general(0, 2, &[(0.0, 0.0), (1.0, 1.0), (2.0, 0.0)], &[(3, 0)], &[(-1, 0, 8)]);
    for hint in [Hint::Geometry, Hint::Auto, Hint::MySql] {
        let set = GeoSet::from_bytes(&curve, hint);
        assert_eq!(set.first_issue().map(|(_, e)| e), Some(ParseError::Unsupported("curve")), "{hint:?}");
    }
}

#[test]
fn an_empty_sql_server_value_is_no_shape_and_no_error() {
    let mut empty = mssql_header(4326, 1, 0x04);
    put_u32(&mut empty, 0);
    let set = GeoSet::from_bytes(&empty, Hint::SqlServer);
    assert_eq!((set.len(), set.skipped()), (0, 0));
}

// ---- WKT --------------------------------------------------------------------------------------------

#[test]
fn wkt_of_every_type() {
    let cases = [
        ("POINT (1 2)", 1),
        ("point(1 2)", 1),
        ("POINT Z (1 2 3)", 1),
        ("POINTZ(1 2 3)", 1),
        ("POINT ZM (1 2 3 4)", 1),
        ("POINT M (1 2 3)", 1),
        ("LINESTRING (0 0, 1 1, 2 0.5)", 1),
        ("LINESTRING Z (0 0 1, 1 1 2)", 1),
        ("POLYGON ((0 0, 4 0, 4 4, 0 4, 0 0), (1 1, 1 3, 3 3, 3 1, 1 1))", 1),
        ("MULTIPOINT ((1 2), (3 4))", 2),
        ("MULTIPOINT (1 2, 3 4, 5 6)", 3),
        ("MULTILINESTRING ((0 0, 1 1), (2 2, 3 3))", 2),
        ("MULTIPOLYGON (((0 0, 1 0, 1 1, 0 0)), ((5 5, 6 5, 6 6, 5 5)))", 2),
        ("GEOMETRYCOLLECTION (POINT (1 2), LINESTRING (0 0, 1 1), POLYGON ((0 0, 1 0, 1 1, 0 0)))", 3),
        ("GEOMETRYCOLLECTION (GEOMETRYCOLLECTION (POINT (1 2)), POINT (3 4))", 2),
        ("POINT EMPTY", 0),
        ("GEOMETRYCOLLECTION EMPTY", 0),
        ("LINESTRING (1e2 -2.5E-1, 3 4)", 1),
        ("  POINT(1 2)  ", 1),
        ("SRID=4326;POINT(1 2)", 1),
        ("srid=3857;MULTIPOINT((1 2),(3 4))", 2),
    ];
    for (text, shapes) in cases {
        let set = GeoSet::from_text(text, Hint::Auto);
        assert_eq!((set.len(), set.skipped()), (shapes, 0), "{text}");
        assert!(text_looks_like_geometry(text), "{text}");
        assert_sound(&set);
    }
    assert_eq!(GeoSet::from_text("SRID=3857;POINT(1 2)", Hint::Auto).srid(), Some(3857));
    assert_eq!(GeoSet::from_text("LINESTRING (1e2 -2.5E-1, 3 4)", Hint::Auto).bounds(), Some([3.0, -0.25, 100.0, 4.0]));
}

#[test]
fn text_that_is_not_geometry_is_refused_not_guessed() {
    for text in [
        "", "hello", "POINT", "POINT (", "POINT (1)", "POINT (1 2", "POINT (a b)", "POLYGON ((0 0, 1 1)", "POINT (1 2) trailing",
        "SRID=;POINT(1 2)", "SRID=4326 POINT(1 2)", "MULTIPOINT ((1 2), )", "CIRCULARSTRING (0 0, 1 1, 2 0)", "(1, 2",
        "0123456789abcdef", "0x", "\\x0g",
    ] {
        let set = GeoSet::from_text(text, Hint::Auto);
        assert_eq!(set.len(), 0, "{text:?}");
        assert!(set.skipped() <= 1);
    }
    // PostgreSQL's `(x,y)` is read in a column declared `point`, but a text column holding it is not geometry.
    assert!(!text_looks_like_geometry("(1,2)"));
    assert!(matches!(
        GeoSet::from_text("CIRCULARSTRING (0 0, 1 1, 2 0)", Hint::Auto).first_issue(),
        Some((_, ParseError::Unsupported(_)))
    ));
}

#[test]
fn detection_by_the_first_bytes() {
    assert!(text_looks_like_geometry("0101000020E6100000000000000000F03F0000000000000040"));
    assert!(text_looks_like_geometry("\\x0101000000000000000000F03F0000000000000040"));
    assert!(text_looks_like_geometry("SRID=4326;POINT(1 2)"));
    assert!(text_looks_like_geometry("WKB(0x00000000010100000000000000000000)"));
    assert!(text_looks_like_geometry("MULTIPOLYGON EMPTY"));
    assert!(text_looks_like_geometry("POLYGON ZM ((0 0 0 0, 1 0 0 0, 1 1 0 0, 0 0 0 0))"));
    for text in ["", "abc", "Point of sale", "POINTS (1 2)", "0123456789abcdef0123", "d41d8cd98f00b204e9800998ecf8427e", "{\"type\":\"Point\"}"] {
        assert!(!text_looks_like_geometry(text), "{text}");
    }
    assert!(bytes_look_like_geometry(&wkb(&G::P((1.0, 2.0)), true, None, false, true)));
    assert!(bytes_look_like_geometry(&wkb(&G::P((1.0, 2.0)), false, None, false, true)));
    let mut mysql = 0u32.to_le_bytes().to_vec();
    mysql.extend(wkb(&G::P((1.0, 2.0)), true, None, false, true));
    assert!(bytes_look_like_geometry(&mysql));
    assert!(!bytes_look_like_geometry(b"\x89PNG\r\n\x1a\n"));
    assert!(!bytes_look_like_geometry(&[]));
    assert!(!bytes_look_like_geometry(&[1, 99, 0, 0, 0]));
}

#[test]
fn sql_server_values_are_recognised_by_their_header() {
    let mut point = mssql_header(4326, 1, 0x0C);
    put_f64(&mut point, 21.0);
    put_f64(&mut point, 105.0);
    assert!(bytes_look_like_sql_server(&point));
    let ring: Vec<Xy> = square();
    let polygon = mssql_general(0, 2, &ring, &[(2, 0)], &[(-1, 0, 3)]);
    assert!(bytes_look_like_sql_server(&polygon));
    // Shorter than its count says, a bad version, noise, a `hierarchyid`-sized blob.
    assert!(!bytes_look_like_sql_server(&polygon[..20]));
    assert!(!bytes_look_like_sql_server(&[0, 0, 0, 0, 9, 4, 0, 0, 0, 0]));
    assert!(!bytes_look_like_sql_server(&[0x5a, 0xc0]));
    assert!(!bytes_look_like_sql_server(&point[..point.len() - 1]));
}

#[test]
fn columns_are_told_by_their_declared_type() {
    use ColumnGeo::*;
    for name in ["geometry", "GEOMETRY", "geometry(Point,4326)", "public.geometry", "point", "Polygon", "multipolygon", "geometrycollection", "st_geometry"] {
        assert!(matches!(classify_column(name), Declared(_)), "{name}");
    }
    assert_eq!(classify_column("geography(Point,4326)"), Declared(Hint::SqlServerGeography));
    assert_eq!(classify_column("geometry(Point,4326)"), Declared(Hint::Geometry));
    assert_eq!(classify_column("hierarchyid"), No);
    assert_eq!(classify_column("udt"), Sniff(Hint::SqlServer));
    // A CLR type other than geometry and geography: the values decide, whatever the type is called.
    for name in ["udt:point", "udt:path", "udt:hierarchyid", "UDT:Polygon"] {
        assert_eq!(classify_column(name), Sniff(Hint::SqlServer), "{name}");
    }
    for name in ["bytea", "blob", "text", "varbinary(255)", "binary"] {
        assert!(matches!(classify_column(name), Sniff(_)), "{name}");
    }
    for name in ["integer", "bigint", "timestamp", "jsonb", "uuid", "numeric(10,2)"] {
        assert_eq!(classify_column(name), No, "{name}");
    }
}

// ---- the builder ------------------------------------------------------------------------------------

#[test]
fn rings_are_wound_for_one_non_zero_fill_and_the_closing_vertex_is_dropped() {
    // The exterior given clockwise, the hole counter-clockwise: both come out the other way.
    let clockwise: Vec<Xy> = square().into_iter().rev().collect();
    let counter: Vec<Xy> = hole().into_iter().rev().collect();
    let hole_cw: Vec<Xy> = hole();
    let set = GeoSet::from_bytes(&wkb(&G::Poly(vec![clockwise, counter]), true, None, false, true), Hint::Auto);
    let shape = set.shapes()[0];
    let parts: Vec<_> = set.parts_of(&shape).map(|p| &set.coords()[set.part_range(p)]).collect();
    assert_eq!(parts[0].len(), 8, "four vertices: the repeated first one is dropped");
    assert!(super::signed_area(parts[0]) > 0.0, "the exterior runs counter-clockwise");
    assert!(super::signed_area(parts[1]) < 0.0, "the hole runs clockwise");
    // A hole already clockwise stays as it is.
    let set = GeoSet::from_bytes(&wkb(&G::Poly(vec![square(), hole_cw]), true, None, false, true), Hint::Auto);
    let parts: Vec<_> = set.parts_of(&set.shapes()[0]).map(|p| &set.coords()[set.part_range(p)]).collect();
    assert!(super::signed_area(parts[1]) < 0.0);
}

#[test]
fn a_multi_value_is_one_shape_per_part_on_the_same_row() {
    let mut builder = GeoBuilder::default();
    let mut parser = Parser::default();
    builder.set_row(7);
    builder.add_text(&mut parser, "MULTIPOINT ((1 2), (3 4))", Hint::Auto);
    builder.set_row(8);
    builder.add_text(&mut parser, "POINT (5 6)", Hint::Auto);
    let set = builder.finish();
    assert_eq!(set.shapes().iter().map(|s| s.row).collect::<Vec<_>>(), vec![7, 7, 8]);
    assert_eq!(set.vertex_count(), 3);
}

#[test]
fn a_value_that_fails_halfway_leaves_nothing_behind() {
    let mut builder = GeoBuilder::default();
    let mut parser = Parser::default();
    builder.set_row(0);
    assert_eq!(builder.add_text(&mut parser, "POINT (1 1)", Hint::Auto), 1);
    builder.set_row(1);
    // Two good members, then a broken one.
    assert_eq!(builder.add_text(&mut parser, "GEOMETRYCOLLECTION (POINT (50 50), POINT (90 90), POINT (x", Hint::Auto), 0);
    builder.set_row(2);
    assert_eq!(builder.add_text(&mut parser, "POINT (2 2)", Hint::Auto), 1);
    let set = builder.finish();
    assert_eq!((set.len(), set.skipped()), (2, 1));
    assert_eq!(set.first_issue().map(|(row, _)| row), Some(1));
    assert_eq!(set.bounds(), Some([1.0, 1.0, 2.0, 2.0]), "the failed value does not widen the bounds");
    assert_eq!(set.coords(), &[1.0, 1.0, 2.0, 2.0]);
}

#[test]
fn non_finite_vertices_and_empty_points_are_left_out() {
    let nan = wkb(&G::P((f64::NAN, f64::NAN)), true, None, false, true);
    assert_eq!(GeoSet::from_bytes(&nan, Hint::Auto).len(), 0);
    let line = wkb(&G::L(vec![(0.0, 0.0), (f64::INFINITY, 1.0), (2.0, 2.0)]), true, None, false, true);
    let set = GeoSet::from_bytes(&line, Hint::Auto);
    assert_eq!(set.coords(), &[0.0, 0.0, 2.0, 2.0]);
}

#[test]
fn the_mercator_buffer_is_made_once_and_matches_the_formula() {
    let set = GeoSet::from_text("POINT (105.85 21.03)", Hint::Auto);
    let merc = set.mercator();
    assert_eq!(merc.len(), 2);
    assert!((merc[0] - view::mercator_x(105.85)).abs() < 1e-6);
    assert!((merc[1] - view::mercator_y(21.03)).abs() < 1e-6);
    assert!(std::ptr::eq(set.mercator().as_ptr(), merc.as_ptr()));
}

// ---- malformed input never panics ------------------------------------------------------------------

fn corpus() -> Vec<(Vec<u8>, Hint)> {
    let mut out = Vec::new();
    for (geometry, ..) in samples() {
        for little in [true, false] {
            out.push((wkb(&geometry, little, Some(4326), true, true), Hint::Auto));
            out.push((wkb(&geometry, little, None, false, false), Hint::Auto));
        }
        let mut mysql = 4326u32.to_le_bytes().to_vec();
        mysql.extend(wkb(&geometry, true, None, false, true));
        out.push((mysql, Hint::MySql));
    }
    let ring: Vec<Xy> = square().into_iter().chain(hole()).collect();
    out.push((mssql_general(4326, 1, &ring, &[(2, 0), (0, 5)], &[(-1, 0, 3)]), Hint::SqlServer));
    out.push((mssql_general(0, 2, &ring, &[(2, 0), (2, 5)], &[(-1, 0, 6), (0, 0, 3), (0, 1, 3)]), Hint::SqlServerGeography));
    let mut point = mssql_header(0, 1, 0x0C);
    put_f64(&mut point, 1.0);
    put_f64(&mut point, 2.0);
    out.push((point, Hint::SqlServer));
    out
}

/// A small deterministic generator (the tests need no `rand`).
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

#[test]
fn truncated_and_corrupted_binary_values_never_panic() {
    let mut random = Lcg(0x5eed);
    for (bytes, hint) in corpus() {
        // Every prefix.
        for cut in 0..=bytes.len() {
            for hint in [hint, Hint::Auto, Hint::MySql, Hint::SqlServer, Hint::Geometry, Hint::SqlServerGeography] {
                let set = GeoSet::from_bytes(&bytes[..cut], hint);
                assert_sound(&set);
            }
        }
        // Single byte flips and a few random overwrites.
        for at in 0..bytes.len() {
            for value in [0u8, 0x01, 0x7f, 0xff] {
                let mut copy = bytes.clone();
                copy[at] = value;
                assert_sound(&GeoSet::from_bytes(&copy, hint));
            }
        }
        for _ in 0..200 {
            let mut copy = bytes.clone();
            for _ in 0..3 {
                let at = random.next() as usize % copy.len();
                copy[at] = random.next() as u8;
            }
            assert_sound(&GeoSet::from_bytes(&copy, hint));
        }
    }
    // Noise.
    for _ in 0..500 {
        let len = random.next() as usize % 80;
        let noise: Vec<u8> = (0..len).map(|_| random.next() as u8).collect();
        assert_sound(&GeoSet::from_bytes(&noise, Hint::Auto));
        assert_sound(&GeoSet::from_bytes(&noise, Hint::SqlServer));
    }
}

#[test]
fn truncated_and_corrupted_text_never_panics() {
    let texts = [
        "POLYGON ((0 0, 4 0, 4 4, 0 4, 0 0), (1 1, 1 3, 3 3, 3 1, 1 1))",
        "SRID=4326;MULTIPOLYGON (((0 0, 1 0, 1 1, 0 0)), ((5 5, 6 5, 6 6, 5 5)))",
        "GEOMETRYCOLLECTION (POINT (1 2), LINESTRING Z (0 0 1, 1 1 2), MULTIPOINT ((1 2), (3 4)))",
        "0101000020E6100000000000000000F03F0000000000000040",
        "WKB(0x00000000010100000000000000000000)",
        "((0,0),(4,0),(4,4),(0,4))",
        "[(0,0),(1,1),(2,0)]",
        "(4,3),(1,0)",
        "<(2,3),5>",
    ];
    for text in texts {
        let chars: Vec<char> = text.chars().collect();
        for cut in 0..=chars.len() {
            let prefix: String = chars[..cut].iter().collect();
            assert_sound(&GeoSet::from_text(&prefix, Hint::Auto));
        }
        for at in 0..chars.len() {
            for replacement in ['(', ')', ',', ' ', 'x', '9', '-', 'é', '\u{0}'] {
                let mut copy = chars.clone();
                copy[at] = replacement;
                let mutated: String = copy.iter().collect();
                assert_sound(&GeoSet::from_text(&mutated, Hint::Auto));
            }
        }
    }
}

#[test]
fn counts_that_the_bytes_cannot_hold_are_refused_before_any_loop() {
    // A line string of four billion points in twenty bytes.
    let mut bytes = vec![1u8];
    bytes.extend(2u32.to_le_bytes());
    bytes.extend(u32::MAX.to_le_bytes());
    bytes.extend([0u8; 16]);
    let set = GeoSet::from_bytes(&bytes, Hint::Auto);
    assert_eq!((set.len(), set.skipped()), (0, 1));
    // The same for the SQL Server counts.
    let mut value = mssql_header(0, 1, 0x04);
    put_u32(&mut value, u32::MAX);
    assert_eq!(GeoSet::from_bytes(&value, Hint::SqlServer).skipped(), 1);
}

#[test]
fn deeply_nested_collections_are_refused_without_overflowing_the_stack() {
    let mut bytes = Vec::new();
    for _ in 0..5_000 {
        bytes.push(1);
        bytes.extend(7u32.to_le_bytes());
        bytes.extend(1u32.to_le_bytes());
    }
    let set = GeoSet::from_bytes(&bytes, Hint::Auto);
    assert_eq!((set.len(), set.skipped()), (0, 1));
    let text = format!("{}POINT (1 2){}", "GEOMETRYCOLLECTION (".repeat(5_000), ")".repeat(5_000));
    assert_eq!(GeoSet::from_text(&text, Hint::Auto).skipped(), 1);
}

#[test]
fn a_figure_table_that_points_back_over_itself_cannot_make_the_reader_quadratic() {
    // Every shape claims all the figures: a sound value never does.
    let points: Vec<Xy> = (0..200).map(|i| (f64::from(i), 0.0)).collect();
    let figures: Vec<(u8, u32)> = (0..100).map(|i| (1, i * 2)).collect();
    let shapes: Vec<(i32, i32, u8)> = (0..2_000).map(|i| (-1, if i % 2 == 0 { 0 } else { 100 }, 2)).collect();
    let bytes = mssql_general(0, 1, &points, &figures, &shapes);
    let started = std::time::Instant::now();
    let set = GeoSet::from_bytes(&bytes, Hint::SqlServer);
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
    assert!(set.len() <= 2_000 * 100);
}
