//! Fills the optional details of the stored map from the OpenStreetMap extract the app has anyway.
//! See [`livability_engine::map_details`] for what they are.

use crate::osm_extract::{Nodes, metres, stitch};
use anyhow::{Context, Result};
use livability_engine::geo::{BoundingBox, LatLon, lat_lon_to_world, point_in_polygon, polygon_area_sqm};
use livability_engine::map_details::{Shape, create, store};
use osmpbf::{Element, ElementReader, RelMemberType};
use rusqlite::Connection;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Cursor;
use std::path::Path;

/// Metres per pixel at zoom 0 in Melbourne.
const PIXEL_M: f64 = 123_700.0;

/// First zoom level at which an area covers this many pixels.
fn zoom_for(sqm: f64, pixels: f64) -> u8 {
    ((pixels * PIXEL_M * PIXEL_M / sqm.max(1.0)).log2() / 2.0).ceil().clamp(0.0, 20.0) as u8
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct AreaKind {
    layer: &'static str,
    kind: &'static str,
    /// Never shown before this zoom.
    from: u8,
}

fn area_kind<'a>(tag: impl Fn(&str) -> Option<&'a str>) -> Option<AreaKind> {
    let on = |layer, kind, from| Some(AreaKind { layer, kind, from });
    if tag("amenity") == Some("parking") {
        return if tag("parking") == Some("underground") { None } else { on("landuse", "parking", 13) };
    }
    if tag("natural") == Some("water") && (tag("intermittent") == Some("yes") || tag("seasonal").is_some_and(|v| v != "no")) {
        return on("dry", "", 8);
    }
    match (tag("leisure"), tag("landuse")) {
        (Some("pitch"), _) => match tag("surface") {
            Some("grass") => on("landuse", "grass_pitch", 15),
            Some("clay" | "en_tout_cas" | "clayduality") => on("landuse", "clay_pitch", 14),
            _ => None,
        },
        (Some("sports_centre"), _) => on("landuse", "sports_centre", 10),
        (_, Some("construction" | "brownfield" | "greenfield" | "landfill")) => on("landuse", "construction", 9),
        (_, Some("retail")) => on("landuse", "retail", 10),
        _ => None,
    }
}

fn world(line: &[LatLon]) -> Vec<[f64; 2]> {
    line.iter()
        .map(|&p| {
            let w = lat_lon_to_world(p);
            [w.x, w.y]
        })
        .collect()
}

/// A point well inside: the middle of the widest stretch halfway up.
fn inside(rings: &[Vec<LatLon>]) -> Option<LatLon> {
    let all: Vec<LatLon> = rings.iter().flatten().copied().collect();
    let lat = BoundingBox::from_points(&all).center().lat;
    let mut cuts: Vec<f64> = rings
        .iter()
        .flat_map(|r| r.iter().zip(r.iter().cycle().skip(1)))
        .filter(|(a, b)| (a.lat > lat) != (b.lat > lat))
        .map(|(a, b)| a.lon + (b.lon - a.lon) * (lat - a.lat) / (b.lat - a.lat))
        .collect();
    cuts.sort_by(f64::total_cmp);
    let widest = cuts.chunks_exact(2).max_by(|a, b| (a[1] - a[0]).total_cmp(&(b[1] - b[0])))?;
    Some(LatLon::new(lat, (widest[0] + widest[1]) / 2.0))
}

/// `outer` edges come first in `rings`; the rest are holes.
fn save_area<'a>(conn: &Connection, what: AreaKind, tag: impl Fn(&str) -> Option<&'a str>, rings: &[Vec<LatLon>], outer: usize) -> Result<()> {
    let sum = |r: &[Vec<LatLon>]| r.iter().map(|r| f64::from(polygon_area_sqm(r).abs())).sum::<f64>();
    let sqm = sum(&rings[..outer]) - sum(&rings[outer..]);
    let paths: Vec<_> = rings.iter().map(|r| world(r)).collect();
    let tags = [("kind", what.kind), ("name", tag("name").unwrap_or(""))];
    store(conn, what.layer, Shape::Area, zoom_for(sqm, 6.0).max(what.from), &tags, &paths)?;
    if what.kind == "parking"
        && let Some(at) = inside(rings)
    {
        let private = if matches!(tag("access"), Some("private" | "no" | "customers" | "permit" | "employees" | "staff")) { "yes" } else { "" };
        // Bays along a kerb would be a P every few metres.
        let kerb = matches!(tag("parking"), Some("street_side" | "lane"));
        let from = zoom_for(sqm, 900.0).clamp(if kerb { 18 } else { 14 }, if kerb { 18 } else { 17 });
        store(conn, "pois", Shape::Point, from, &[("kind", "car_park"), ("private", private)], &[world(&[at])])?;
    }
    Ok(())
}

struct Border {
    name: String,
    council: bool,
    ways: Vec<i64>,
}

/// Names left and right of a stretch of border, seen along it: `[suburb, council]` each.
type Sides = [[String; 2]; 2];

/// Which side of each way an area lies on.
fn borders(list: &[Border], refs_of: &HashMap<i64, Vec<i64>>, nodes: &Nodes) -> BTreeMap<i64, Sides> {
    let mut out: BTreeMap<i64, Sides> = BTreeMap::new();
    for b in list {
        let pieces = b.ways.iter().filter_map(|w| refs_of.get(w).cloned()).filter(|w| w.len() > 1).collect();
        let rings: Vec<Vec<LatLon>> = stitch(pieces).iter().filter_map(|r| nodes.ring(r)).collect();
        for way in &b.ways {
            let Some(line) = refs_of.get(way).map(|r| r.iter().filter_map(|&n| nodes.get(n)).collect::<Vec<_>>()) else { continue };
            let Some(longest) = line.windows(2).max_by(|a, b| metres(a[0], a[1]).total_cmp(&metres(b[0], b[1]))) else { continue };
            let (a, c) = (longest[0], longest[1]);
            // Two metres to the left of its middle.
            let by = 2.0 / metres(a, c).max(0.1);
            let shrink = a.lat.to_radians().cos();
            let left = LatLon::new((a.lat + c.lat) / 2.0 + (c.lon - a.lon) * shrink * by, (a.lon + c.lon) / 2.0 - (c.lat - a.lat) / shrink * by);
            let is_left = rings.iter().filter(|r| point_in_polygon(left, r)).count() % 2 == 1;
            out.entry(*way).or_default()[usize::from(!is_left)][usize::from(b.council)].clone_from(&b.name);
        }
    }
    out
}

/// Write the details next to the stored map, replacing the old ones once the new ones are complete.
pub fn write_map_details(pbf: &[u8], path: &Path) -> Result<String> {
    // Relations come last in the file, but say which ways are wanted.
    let mut areas: Vec<(AreaKind, HashMap<String, String>, Vec<i64>, Vec<i64>)> = Vec::new();
    let mut admin: Vec<Border> = Vec::new();
    ElementReader::new(Cursor::new(pbf)).for_each(|el| {
        let Element::Relation(rel) = el else { return };
        let tag = |k: &str| rel.tags().find(|t| t.0 == k).map(|t| t.1);
        let ways = |inner: bool| -> Vec<i64> {
            let own = rel.members().filter(|m| m.member_type == RelMemberType::Way && m.role().is_ok_and(|r| (r == "inner") == inner));
            own.map(|m| m.member_id).collect()
        };
        if let Some(kind) = area_kind(tag) {
            areas.push((kind, rel.tags().map(|(k, v)| (k.to_owned(), v.to_owned())).collect(), ways(false), ways(true)));
        } else if tag("boundary") == Some("administrative")
            && let (Some(level @ ("6" | "9")), Some(name)) = (tag("admin_level"), tag("name"))
        {
            admin.push(Border { name: name.to_owned(), council: level == "6", ways: ways(false) });
        }
    })?;
    let wanted: HashSet<i64> =
        areas.iter().flat_map(|a| a.2.iter().chain(&a.3)).chain(admin.iter().flat_map(|a| &a.ways)).copied().collect();

    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let part = path.with_extension("part");
    let _ = std::fs::remove_file(&part);
    let conn = create(&part)?;
    conn.execute_batch("BEGIN")?;
    let mut nodes = Nodes::default();
    let mut refs_of: HashMap<i64, Vec<i64>> = HashMap::new();
    let mut failed = None;
    let mut keep = |r: Result<()>| {
        if let Err(e) = r {
            failed.get_or_insert(e);
        }
    };
    fn point(conn: &Connection, at: LatLon, tags: &[(&str, &str)]) -> Result<()> {
        let tag = |k: &str| tags.iter().find(|t| t.0 == k).map(|t| t.1);
        let at = [world(&[at])];
        match (tag("power"), tag("highway"), tag("ref")) {
            (Some("tower"), ..) => store(conn, "power", Shape::Point, 15, &[("kind", "tower")], &at),
            (Some("pole"), ..) => store(conn, "power", Shape::Point, 17, &[("kind", "pole")], &at),
            (_, Some("motorway_junction"), Some(number)) => store(conn, "pois", Shape::Point, 12, &[("kind", "exit"), ("name", number)], &at),
            _ => Ok(()),
        }
    }
    ElementReader::new(Cursor::new(pbf)).for_each(|el| match el {
        Element::DenseNode(n) => {
            nodes.push(n.id(), n.decimicro_lat(), n.decimicro_lon());
            keep(point(&conn, LatLon::new(n.lat(), n.lon()), &n.tags().collect::<Vec<_>>()));
        }
        Element::Node(n) => {
            nodes.push(n.id(), n.decimicro_lat(), n.decimicro_lon());
            keep(point(&conn, LatLon::new(n.lat(), n.lon()), &n.tags().collect::<Vec<_>>()));
        }
        Element::Way(way) => {
            if wanted.contains(&way.id()) {
                refs_of.insert(way.id(), way.refs().collect());
            }
            let tags: Vec<_> = way.tags().collect();
            let tag = |k: &str| tags.iter().find(|t| t.0 == k).map(|t| t.1);
            let line = || world(&way.refs().filter_map(|r| nodes.get(r)).collect::<Vec<_>>());
            if let Some(kind) = area_kind(tag) {
                let refs: Vec<i64> = way.refs().collect();
                if refs.first() == refs.last()
                    && let Some(ring) = nodes.ring(&refs).filter(|r| r.len() >= 3)
                {
                    keep(save_area(&conn, kind, tag, &[ring], 1));
                }
            }
            if tag("highway") == Some("construction") {
                let tunnel = if tag("tunnel").is_some_and(|t| t != "no") { "yes" } else { "" };
                let what = tag("construction").unwrap_or("").trim_end_matches("_link");
                let tags = [("kind", "construction"), ("kind_detail", what), ("name", tag("name").unwrap_or("")), ("is_tunnel", tunnel)];
                keep(store(&conn, "roads", Shape::Line, 13, &tags, &[line()]));
            }
            match tag("power") {
                Some("line") => keep(store(&conn, "power", Shape::Line, 14, &[("kind", "line")], &[line()])),
                Some("minor_line") => keep(store(&conn, "power", Shape::Line, 16, &[("kind", "minor_line")], &[line()])),
                _ => {}
            }
        }
        Element::Relation(_) => {}
    })?;
    if let Some(e) = failed {
        return Err(e).context("writing the map details");
    }
    for (kind, tags, outer, inner) in areas {
        let rings = |ways: &[i64]| -> Vec<Vec<LatLon>> {
            let pieces = ways.iter().filter_map(|w| refs_of.get(w).cloned()).filter(|w| w.len() > 1).collect();
            stitch(pieces).iter().filter_map(|r| nodes.ring(r)).collect()
        };
        let mut all = rings(&outer);
        let count = all.len();
        all.extend(rings(&inner));
        if count > 0 {
            save_area(&conn, kind, |k| tags.get(k).map(String::as_str), &all, count)?;
        }
    }
    for (way, [left, right]) in borders(&admin, &refs_of, &nodes) {
        let line = world(&refs_of.get(&way).into_iter().flatten().filter_map(|&n| nodes.get(n)).collect::<Vec<_>>());
        let council = if left[1] != right[1] { "yes" } else { "" };
        let names = |i: usize| if left[i] == right[i] { ("", "") } else { (left[i].as_str(), right[i].as_str()) };
        let ((a, b), (c, d)) = (names(0), names(1));
        let tags = [("council", council), ("left", a), ("right", b), ("left_council", c), ("right_council", d)];
        store(&conn, "borders", Shape::Line, 12, &tags, &[line])?;
    }
    conn.execute("INSERT INTO about VALUES ('source', '© OpenStreetMap contributors, ODbL (BBBike extract)')", [])?;
    conn.execute_batch("COMMIT")?;
    let count: u64 = conn.query_row("SELECT count(*) FROM shapes", [], |r| r.get(0))?;
    drop(conn);
    std::fs::rename(&part, path).with_context(|| format!("putting the map details in place at {}", path.display()))?;
    Ok(format!("Map details: {count} shapes, {:.1} MB", std::fs::metadata(path)?.len() as f64 / 1e6))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(tags: &[(&str, &'static str)]) -> Option<&'static str> {
        area_kind(|k| tags.iter().find(|t| t.0 == k).map(|t| t.1)).map(|a| if a.kind.is_empty() { a.layer } else { a.kind })
    }

    #[test]
    fn areas_are_sorted_by_their_tags() {
        assert_eq!(kind(&[("leisure", "pitch"), ("surface", "grass")]), Some("grass_pitch"));
        assert_eq!(kind(&[("leisure", "pitch")]), None, "the basemap has it already");
        assert_eq!(kind(&[("natural", "water"), ("intermittent", "yes")]), Some("dry"));
        assert_eq!(kind(&[("natural", "water"), ("intermittent", "no")]), None);
        assert_eq!(kind(&[("amenity", "parking"), ("parking", "underground")]), None);
    }

    #[test]
    fn large_areas_show_from_further_away() {
        assert_eq!(zoom_for(810.0, 900.0), 17);
        assert!(zoom_for(80_000.0, 900.0) < zoom_for(8_000.0, 900.0));
    }

    #[test]
    fn border_names_stand_on_their_own_side() {
        // Two squares side by side, sharing the way 1 that runs north.
        let mut nodes = Nodes::default();
        let e7 = |v: f64| (v * 1e7) as i32;
        for (id, lat, lon) in [(1, -37.80, 145.00), (2, -37.79, 145.00), (3, -37.79, 144.99), (4, -37.80, 144.99), (5, -37.79, 145.01), (6, -37.80, 145.01)] {
            nodes.push(id, e7(lat), e7(lon));
        }
        let refs = HashMap::from([(1, vec![1, 2]), (2, vec![2, 3, 4, 1]), (3, vec![2, 5, 6, 1])]);
        let list = [("West", 2), ("East", 3)].map(|(name, own)| Border { name: name.into(), council: false, ways: vec![1, own] });
        let shared = &borders(&list, &refs, &nodes)[&1];
        assert_eq!((shared[0][0].as_str(), shared[1][0].as_str()), ("West", "East"));
    }

    #[test]
    fn the_p_of_a_car_park_is_inside_it() {
        // A U: its centre lies outside.
        let p = |x: f64, y: f64| LatLon::new(-37.8 + y / 1000.0, 145.0 + x / 1000.0);
        let u = vec![p(0., 0.), p(5., 0.), p(5., 5.), p(4., 5.), p(4., 1.), p(1., 1.), p(1., 5.), p(0., 5.)];
        assert!(point_in_polygon(inside(std::slice::from_ref(&u)).unwrap(), &u));
    }
}
