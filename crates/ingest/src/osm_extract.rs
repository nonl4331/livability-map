//! Reads buildings, suburbs, streets and supermarkets out of one OpenStreetMap city extract.
//!
//! A single weekly file replaces hundreds of map-area requests: the OSM editing API is not meant
//! for bulk reads. OSM has almost every building near the CBD but only about a third of them beyond
//! 6 km, so Microsoft's footprints (detected from aerial imagery, ODbL) fill the gaps.

use anyhow::{Context, Result};
use flate2::read::GzDecoder;
use livability_engine::buildings::{BuildingFootprint, BuildingType, default_melbourne_h3};
use livability_engine::geo::{BoundingBox, LatLon, MELBOURNE_CENTER, haversine_km, point_in_polygon, polygon_centroid};
use livability_engine::routing::{flood_risk_at, melbourne_flood_zones};
use livability_engine::streets::{Field, StreetGraph, Supermarket};
use livability_engine::suburbs::{SuburbLayer, SuburbRecord};
use livability_engine::timetable::WALK_M_PER_MIN;
use crate::street_ways::{StreetWay, build_streets, street_way};
use osmpbf::{Element, ElementReader, RelMemberType};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use serde::Deserialize;
use std::io::{BufRead, BufReader, Cursor};
use crate::addresses::NO_ADDRESS;
use crate::gtfs::simplify_mask;

pub const EXTRACT_URL: &str = "https://download.bbbike.org/osm/bbbike/Melbourne/Melbourne.osm.pbf";

/// CSV index of Microsoft's files: `Location,QuadKey,Url,Size,UploadDate`.
pub const DETECTED_INDEX_URL: &str =
    "https://minedbuildings.z5.web.core.windows.net/global-buildings/dataset-links.csv";
/// Zoom-9 tiles covering [`COVERAGE_KM`] around the CBD.
const DETECTED_TILES: [&str; 4] = ["311223103", "311223112", "311223121", "311223130"];
/// Detected outlines smaller than this are mostly sheds and carports.
const DETECTED_MIN_SQM: f32 = 30.0;

/// Buildings are kept for every suburb centred within this distance of the CBD.
pub const COVERAGE_KM: f64 = 15.0;
/// Such suburbs reach a little further out.
const CONTEXT_KM: f64 = COVERAGE_KM + 7.0;
/// Suburb outlines may be this many metres off the surveyed line.
const OUTLINE_TOLERANCE_M: f64 = 6.0;
/// Addresses per suburb from which its typical trips are worked out.
const SAMPLES: usize = 48;
/// Stations and shopping centres are entered from several sides.
const BIG_PLACE_RADIUS_M: f32 = 80.0;

const M_PER_DEG: f64 = 111_195.0;
const COS_MELBOURNE: f64 = 0.7899;

/// Noise beside a road (dB) by OSM class. These levels are modelling assumptions, not measurements.
fn road_peak_db(highway: &str) -> Option<f32> {
    Some(match highway {
        "motorway" => 76.0,
        "trunk" => 73.0,
        "motorway_link" | "trunk_link" | "primary" => 71.0,
        "secondary" => 68.0,
        "tertiary" => 63.0,
        _ => return None,
    })
}
const BACKGROUND_DB: f32 = 49.0;
/// A road stops mattering this far away; also the size of the road grid squares.
const ROAD_REACH_M: f64 = 240.0;

struct Road {
    line: [LatLon; 2],
    peak_db: f32,
}

struct Stop {
    at: LatLon,
    name: String,
    is_station: bool,
}

struct Suburb {
    name: String,
    bbox: BoundingBox,
    rings: Vec<Vec<LatLon>>,
}

struct RawBuilding {
    /// `None` for outlines detected from imagery.
    id: Option<i64>,
    polygon: Vec<LatLon>,
    tags: HashMap<String, String>,
}

/// Points or segments bucketed into squares of `size_m`.
pub(crate) struct Grid<T> {
    size_m: f64,
    cells: HashMap<(i32, i32), Vec<T>>,
}

impl<T> Grid<T> {
    pub(crate) fn new(size_m: f64) -> Self {
        Self { size_m, cells: HashMap::new() }
    }

    pub(crate) fn key(&self, p: LatLon) -> (i32, i32) {
        (
            (p.lat * M_PER_DEG / self.size_m).floor() as i32,
            (p.lon * M_PER_DEG * COS_MELBOURNE / self.size_m).floor() as i32,
        )
    }

    pub(crate) fn insert(&mut self, key: (i32, i32), item: T) {
        self.cells.entry(key).or_default().push(item);
    }

    /// Everything in the squares from `a` to `b`, widened by `pad` squares.
    pub(crate) fn around(&self, a: LatLon, b: LatLon, pad: i32) -> impl Iterator<Item = &T> {
        let ((y0, x0), (y1, x1)) = (self.key(a), self.key(b));
        (y0.min(y1) - pad..=y0.max(y1) + pad)
            .flat_map(move |y| (x0.min(x1) - pad..=x0.max(x1) + pad).map(move |x| (y, x)))
            .filter_map(|k| self.cells.get(&k))
            .flatten()
    }
}

pub(crate) fn metres(a: LatLon, b: LatLon) -> f64 {
    ((a.lon - b.lon) * COS_MELBOURNE).hypot(a.lat - b.lat) * M_PER_DEG
}

/// Node positions. The file lists nodes in ascending id order, so lookups are binary searches.
#[derive(Default)]
pub(crate) struct Nodes(Vec<(i64, i32, i32)>);

impl Nodes {
    pub(crate) fn push(&mut self, id: i64, lat_e7: i32, lon_e7: i32) {
        self.0.push((id, lat_e7, lon_e7));
    }

    pub(crate) fn get(&self, id: i64) -> Option<LatLon> {
        let i = self.0.binary_search_by_key(&id, |n| n.0).ok()?;
        let (_, lat, lon) = self.0[i];
        Some(LatLon::new(f64::from(lat) / 1e7, f64::from(lon) / 1e7))
    }

    /// An open ring (no repeated last point), or `None` if any node is missing.
    pub(crate) fn ring(&self, refs: &[i64]) -> Option<Vec<LatLon>> {
        let body = if refs.len() > 1 && refs.first() == refs.last() { &refs[1..] } else { refs };
        body.iter().map(|&id| self.get(id)).collect()
    }
}

fn owned<'a>(tags: impl Iterator<Item = (&'a str, &'a str)>) -> HashMap<String, String> {
    tags.map(|(k, v)| (k.to_owned(), v.to_owned())).collect()
}

/// Join boundary ways end to end into closed rings. Pieces that never close are dropped.
pub(crate) fn stitch(mut ways: Vec<Vec<i64>>) -> Vec<Vec<i64>> {
    let mut rings = Vec::new();
    while let Some(mut ring) = ways.pop() {
        while ring.first() != ring.last() {
            let tail = *ring.last().expect("ways are not empty");
            let Some(i) = ways.iter().position(|w| w.first() == Some(&tail) || w.last() == Some(&tail))
            else {
                break;
            };
            let mut next = ways.swap_remove(i);
            if next.first() != Some(&tail) {
                next.reverse();
            }
            ring.extend_from_slice(&next[1..]);
        }
        if ring.len() > 3 && ring.first() == ring.last() {
            rings.push(ring);
        }
    }
    rings
}

fn is_stop<'a>(tags: impl Iterator<Item = (&'a str, &'a str)>) -> bool {
    let mut tags = tags;
    tags.any(|t| {
        matches!(
            t,
            ("railway", "station" | "halt" | "tram_stop") | ("highway", "bus_stop")
        )
    })
}

fn is_station<'a>(mut tags: impl Iterator<Item = (&'a str, &'a str)>) -> bool {
    tags.any(|t| matches!(t, ("railway", "station" | "halt")))
}

/// Which of the big chains a shop belongs to, if any.
fn supermarket_chain(tag: impl Fn(&str) -> Option<String>) -> Option<&'static str> {
    if tag("shop").as_deref() != Some("supermarket") {
        return None;
    }
    let name = tag("brand").or_else(|| tag("name"))?.to_lowercase();
    let mut words = name.split(|c: char| !c.is_alphanumeric());
    let first = words.next()?;
    match first {
        "woolworths" => Some("Woolworths"),
        "coles" => Some("Coles"),
        "aldi" => Some("Aldi"),
        "iga" | "ritchies" => Some("IGA"),
        _ => words.any(|w| w == "iga").then_some("IGA"),
    }
}

fn read_supermarket(at: LatLon, tag: impl Fn(&str) -> Option<String>) -> Option<Supermarket> {
    let chain = supermarket_chain(&tag)?;
    let mut name = tag("name").unwrap_or_else(|| chain.to_owned());
    if let Some(branch) = tag("branch").filter(|b| !name.contains(b.as_str())) {
        name = format!("{name} {branch}");
    }
    Some(Supermarket { chain: chain.to_owned(), name, coord: at })
}

/// A shop is sometimes drawn both as a building and as a point inside it.
fn drop_doubles(mut found: Vec<Supermarket>) -> Vec<Supermarket> {
    // Longest name first: it says the most.
    found.sort_by(|a, b| b.name.len().cmp(&a.name.len()).then(a.coord.lat.total_cmp(&b.coord.lat)));
    let mut kept: Vec<Supermarket> = Vec::new();
    for s in found {
        if !kept.iter().any(|k| k.chain == s.chain && metres(k.coord, s.coord) < 120.0) {
            kept.push(s);
        }
    }
    kept
}

/// Everything read from the file, before buildings are described.
#[derive(Default)]
struct Extract {
    buildings: Vec<RawBuilding>,
    suburbs: Vec<Suburb>,
    councils: Vec<Suburb>,
    streets: StreetGraph,
    /// Midpoints of ordinary streets, where addresses are.
    street_points: Vec<LatLon>,
    supermarkets: Vec<Supermarket>,
    postcodes: Vec<(LatLon, String)>,
    stops: Vec<Stop>,
    roads: Vec<Road>,
    /// Address points: many buildings carry no address of their own.
    addresses: Vec<(LatLon, String)>,
}

fn read(pbf: &[u8]) -> Result<Extract> {
    // Pass 1: relations come last in the file but name the ways to look for.
    let mut suburb_ways: Vec<(String, Vec<i64>)> = Vec::new();
    let mut council_ways: Vec<(String, Vec<i64>)> = Vec::new();
    let mut shop_ways: HashMap<i64, HashMap<String, String>> = HashMap::new();
    let mut courtyard_tags: HashMap<i64, HashMap<String, String>> = HashMap::new();
    ElementReader::new(Cursor::new(pbf)).for_each(|el| {
        let Element::Relation(rel) = el else { return };
        let tags = owned(rel.tags());
        let tag = |k: &str| tags.get(k).map(String::as_str);
        let outer = || {
            rel.members()
                .filter(|m| m.member_type == RelMemberType::Way && m.role().is_ok_and(|r| r != "inner"))
                .map(|m| m.member_id)
        };
        if tag("shop") == Some("supermarket")
            && let Some(way) = outer().next()
        {
            shop_ways.insert(way, tags.clone());
        }
        if tag("boundary") == Some("administrative")
            && let (Some(level @ ("6" | "9")), Some(name)) = (tag("admin_level"), tag("name"))
        {
            let list = if level == "9" { &mut suburb_ways } else { &mut council_ways };
            list.push((name.to_owned(), outer().collect()));
        } else if tag("building").is_some() {
            for way in outer() {
                courtyard_tags.insert(way, tags.clone());
            }
        }
    })?;
    let boundary_ids: HashSet<i64> = suburb_ways.iter().chain(&council_ways).flat_map(|(_, w)| w.iter().copied()).collect();

    // Pass 2: nodes, then the ways built from them.
    let mut nodes = Nodes::default();
    let mut boundary_refs: HashMap<i64, Vec<i64>> = HashMap::new();
    let mut out = Extract::default();
    let mut street_ways: Vec<StreetWay> = Vec::new();
    fn read_node<'a>(
        out: &mut Extract,
        at: LatLon,
        tags: impl Iterator<Item = (&'a str, &'a str)> + Clone,
    ) {
        if tags.clone().next().is_none() {
            return;
        }
        let get = |k: &str| tags.clone().find(|t| t.0 == k).map(|t| t.1);
        out.supermarkets.extend(read_supermarket(at, |k| get(k).map(str::to_owned)));
        if let Some(code) = get("addr:postcode") {
            out.postcodes.push((at, code.to_owned()));
        }
        if let (Some(number), Some(street)) = (get("addr:housenumber"), get("addr:street")) {
            out.addresses.push((at, format!("{number} {street}")));
        }
        if is_stop(tags.clone()) {
            let name = get("name").unwrap_or("Unnamed stop").to_owned();
            out.stops.push(Stop { at, name, is_station: is_station(tags) });
        }
    }
    ElementReader::new(Cursor::new(pbf)).for_each(|el| match el {
        Element::DenseNode(n) => {
            nodes.push(n.id(), n.decimicro_lat(), n.decimicro_lon());
            let tags: Vec<_> = n.tags().collect();
            read_node(&mut out, LatLon::new(n.lat(), n.lon()), tags.iter().copied());
        }
        Element::Node(n) => {
            nodes.push(n.id(), n.decimicro_lat(), n.decimicro_lon());
            let tags: Vec<_> = n.tags().collect();
            read_node(&mut out, LatLon::new(n.lat(), n.lon()), tags.iter().copied());
        }
        Element::Way(way) => {
            let id = way.id();
            if boundary_ids.contains(&id) {
                boundary_refs.insert(id, way.refs().collect());
            }
            let tag = |k: &str| way.tags().find(|t| t.0 == k).map(|t| t.1);
            let courtyard = courtyard_tags.get(&id);
            if let Some(market) = shop_ways.get(&id).cloned().or_else(|| {
                (tag("shop") == Some("supermarket")).then(|| owned(way.tags()))
            }) {
                let pts: Vec<LatLon> = way.refs().filter_map(|r| nodes.get(r)).collect();
                let at = BoundingBox::from_points(&pts).center();
                out.supermarkets.extend(read_supermarket(at, |k| market.get(k).cloned()));
            }
            street_ways.extend(street_way(&way));
            let building = tag("building").or(courtyard.map(|t| t["building"].as_str()));
            let near = |km: f64| {
                way.refs()
                    .next()
                    .and_then(|r| nodes.get(r))
                    .is_some_and(|p| haversine_km(p, MELBOURNE_CENTER) <= km)
            };
            if building.is_some_and(|b| b != "no" && b != "roof") && near(CONTEXT_KM) {
                let refs: Vec<i64> = way.refs().collect();
                if refs.first() == refs.last()
                    && let Some(polygon) = nodes.ring(&refs).filter(|r| r.len() >= 3)
                {
                    let mut tags = courtyard.cloned().unwrap_or_default();
                    tags.extend(owned(way.tags()));
                    out.buildings.push(RawBuilding { id: Some(id), polygon, tags });
                }
            } else if let Some(peak_db) = tag("highway").and_then(road_peak_db)
                && tag("tunnel").is_none_or(|t| t == "no")
            {
                let pts: Vec<LatLon> = way.refs().filter_map(|r| nodes.get(r)).collect();
                out.roads.extend(pts.windows(2).map(|w| Road { line: [w[0], w[1]], peak_db }));
            } else if is_stop(way.tags()) {
                // Some stations are drawn as an outline rather than a point.
                let pts: Vec<LatLon> = way.refs().filter_map(|r| nodes.get(r)).collect();
                let name = tag("name").unwrap_or("Unnamed stop").to_owned();
                let at = BoundingBox::from_points(&pts).center();
                out.stops.push(Stop { at, name, is_station: is_station(way.tags()) });
            }
        }
        Element::Relation(_) => {}
    })?;

    // Thin out each boundary way on its own, so that neighbours keep sharing the same line.
    for refs in boundary_refs.values_mut() {
        if let Some(path) = refs.iter().map(|&id| nodes.get(id)).collect::<Option<Vec<_>>>() {
            let mut keep = simplify_mask(&path, OUTLINE_TOLERANCE_M).into_iter();
            refs.retain(|_| keep.next().unwrap_or(true));
        }
    }
    let is_suburb = suburb_ways.len();
    for (i, (name, ways)) in suburb_ways.into_iter().chain(council_ways).enumerate() {
        let pieces = ways.iter().filter_map(|w| boundary_refs.get(w).cloned());
        let rings: Vec<Vec<LatLon>> =
            stitch(pieces.collect()).iter().filter_map(|r| nodes.ring(r)).collect();
        if !rings.is_empty() {
            let all: Vec<LatLon> = rings.iter().flatten().copied().collect();
            let area = Suburb { name, bbox: BoundingBox::from_points(&all), rings };
            if i < is_suburb { out.suburbs.push(area) } else { out.councils.push(area) }
        }
    }
    out.street_points = street_ways
        .iter()
        .filter(|w| w.is_address_street())
        .filter_map(|w| {
            // Halfway along: ends are junctions, often with a much busier road.
            let (a, b) = (nodes.get(w.refs[(w.refs.len() - 1) / 2])?, nodes.get(w.refs[w.refs.len() / 2])?);
            Some(LatLon::new((a.lat + b.lat) / 2.0, (a.lon + b.lon) / 2.0))
        })
        .collect();
    out.streets = build_streets(&street_ways, &nodes);
    out.supermarkets = drop_doubles(std::mem::take(&mut out.supermarkets));
    for m in &mut out.supermarkets {
        if let Some(home) = out.suburbs.iter().find(|s| s.contains(m.coord))
            && !m.name.contains(&home.name)
        {
            m.name = format!("{}, {}", m.name, home.name);
        }
    }
    Ok(out)
}

fn road_noise_db(at: LatLon, roads: &Grid<Road>) -> f32 {
    let mut worst = BACKGROUND_DB;
    for road in roads.around(at, at, 1) {
        let [a, b] = road.line;
        let (bx, by) = ((b.lon - a.lon) * COS_MELBOURNE, b.lat - a.lat);
        let (px, py) = ((at.lon - a.lon) * COS_MELBOURNE, at.lat - a.lat);
        let t = ((px * bx + py * by) / (bx * bx + by * by).max(1e-18)).clamp(0.0, 1.0);
        let d_m = ((px - t * bx).hypot(py - t * by) * M_PER_DEG) as f32;
        if f64::from(d_m) < ROAD_REACH_M {
            worst = worst.max(road.peak_db - (d_m / 18.0).min(18.0));
        }
    }
    worst
}

/// Download links for the detected-building tiles around Melbourne.
pub fn detected_urls(index_csv: &[u8]) -> Result<Vec<String>> {
    let text = std::str::from_utf8(index_csv).context("building index is not text")?;
    DETECTED_TILES
        .iter()
        .map(|tile| {
            text.lines()
                .map(|l| l.split(',').collect::<Vec<_>>())
                .find(|f| f.len() >= 3 && f[0] == "Australia" && f[1] == *tile)
                .map(|f| f[2].to_owned())
                .with_context(|| format!("building index has no tile {tile}"))
        })
        .collect()
}

/// Outer rings near the covered suburbs from one gzipped file of GeoJSON lines.
pub fn read_detected(gz: &[u8]) -> Result<Vec<Vec<LatLon>>> {
    #[derive(Deserialize)]
    struct Feature {
        geometry: Geometry,
    }
    #[derive(Deserialize)]
    struct Geometry {
        coordinates: Vec<Vec<[f64; 2]>>,
    }
    let mut out = Vec::new();
    for line in BufReader::new(GzDecoder::new(gz)).lines() {
        let feature: Feature = serde_json::from_str(&line?).context("reading a detected building")?;
        let Some(ring) = feature.geometry.coordinates.first() else { continue };
        let mut ring: Vec<LatLon> = ring.iter().map(|&[lon, lat]| LatLon::new(lat, lon)).collect();
        if ring.first() == ring.last() {
            ring.pop();
        }
        if ring.len() >= 3 && metres(ring[0], MELBOURNE_CENTER) <= CONTEXT_KM * 1000.0 {
            out.push(ring);
        }
    }
    Ok(out)
}

/// Detected outlines that do not overlap a building OSM already has.
fn fill_gaps(osm: &[RawBuilding], detected: Vec<Vec<LatLon>>) -> Vec<RawBuilding> {
    let corners = |ring: &[LatLon]| {
        let bb = BoundingBox::from_points(ring);
        (LatLon::new(bb.min_lat, bb.min_lon), LatLon::new(bb.max_lat, bb.max_lon))
    };
    let mut grid: Grid<usize> = Grid::new(60.0);
    for (i, b) in osm.iter().enumerate() {
        let (lo, hi) = corners(&b.polygon);
        let ((y0, x0), (y1, x1)) = (grid.key(lo), grid.key(hi));
        for y in y0..=y1 {
            for x in x0..=x1 {
                grid.insert((y, x), i);
            }
        }
    }
    let touches = |a: &[LatLon], b: &[LatLon]| {
        point_in_polygon(polygon_centroid(a), b) || a.iter().any(|&p| point_in_polygon(p, b))
    };
    detected
        .into_par_iter()
        .filter(|ring| {
            let (lo, hi) = corners(ring);
            let area = BoundingBox::from_points(ring);
            !grid.around(lo, hi, 0).any(|&i| {
                let known = &osm[i].polygon;
                area.intersects(&BoundingBox::from_points(known))
                    && (touches(ring, known) || touches(known, ring))
            })
        })
        .map(|polygon| RawBuilding {
            id: None,
            polygon,
            tags: HashMap::from([("building".to_owned(), "yes".to_owned())]),
        })
        .collect()
}

/// What one extract says about the region.
pub struct Region {
    pub suburbs: SuburbLayer,
    pub buildings: Vec<BuildingFootprint>,
    pub streets: StreetGraph,
    pub supermarkets: Vec<Supermarket>,
}

impl Suburb {
    fn contains(&self, p: LatLon) -> bool {
        self.bbox.contains(p) && self.rings.iter().any(|r| point_in_polygon(p, r))
    }

    /// The main part; a few suburbs have detached scraps.
    fn outline(&self) -> &[LatLon] {
        let area = |r: &Vec<LatLon>| livability_engine::geo::polygon_area_sqm(r).abs();
        self.rings.iter().max_by(|a, b| area(a).total_cmp(&area(b))).expect("suburbs have a ring")
    }
}

/// `count` entries spread evenly over a list.
fn spread_over(points: &[LatLon], count: usize) -> Vec<LatLon> {
    let n = points.len();
    if n <= count { points.to_vec() } else { (0..count).map(|i| points[i * n / count]).collect() }
}

fn most_common(items: impl Iterator<Item = String>) -> Option<String> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    items.for_each(|i| *counts.entry(i).or_default() += 1);
    counts.into_iter().max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(&a.0))).map(|(i, _)| i)
}

/// Real suburbs, each with the built-in figures written for it, or for the neighbour it was drawn
/// as part of, or none.
fn suburbs_from(raw: &Extract, estimates: &SuburbLayer, roads: &Grid<Road>, markets: &Field) -> SuburbLayer {
    let mut suburbs: Vec<SuburbRecord> = raw
        .suburbs
        .par_iter()
        .map(|area| {
            let outline = area.outline().to_vec();
            let mut inside: Vec<LatLon> =
                raw.street_points.iter().copied().filter(|&p| area.contains(p)).collect();
            inside.sort_by(|a, b| a.lat.total_cmp(&b.lat).then(a.lon.total_cmp(&b.lon)));
            let mut samples = spread_over(&inside, SAMPLES);
            let middle = polygon_centroid(&outline);
            let centroid = if point_in_polygon(middle, &outline) {
                middle
            } else {
                inside
                    .iter()
                    .copied()
                    .min_by(|a, b| metres(*a, middle).total_cmp(&metres(*b, middle)))
                    .unwrap_or(outline[0])
            };
            if samples.is_empty() {
                samples.push(centroid);
            }

            let known_as = if area.name == "Melbourne" { "Melbourne CBD" } else { &area.name };
            let own = estimates.suburbs.iter().find(|s| s.name == known_as);
            let figures = own.or_else(|| estimates.find_at(centroid).map(|i| &estimates.suburbs[i]));
            let slug = || area.name.to_lowercase().replace(|c: char| !c.is_ascii_alphanumeric(), "_");
            let from = |get: fn(&SuburbRecord) -> f32| figures.map_or(0.0, get);
            let mut walks: Vec<f32> = samples
                .iter()
                .map(|&p| walk_metres(markets, &raw.streets, p).0)
                .filter(|m| m.is_finite())
                .collect();
            walks.sort_by(f32::total_cmp);
            let noise: f32 = samples.iter().map(|&p| road_noise_db(p, roads)).sum();
            let mut rec = SuburbRecord {
                id: own.map_or_else(slug, |s| s.id.clone()),
                name: known_as.to_owned(),
                postcode: own.map(|s| s.postcode.clone()).unwrap_or_else(|| {
                    most_common(raw.postcodes.iter().filter(|(p, _)| area.contains(*p)).map(|(_, c)| c.clone()))
                        .unwrap_or_default()
                }),
                lga: own.map(|s| s.lga.clone()).unwrap_or_else(|| {
                    let council = raw.councils.iter().find(|c| c.contains(centroid));
                    let name = council.map_or("", |c| c.name.as_str());
                    name.trim_start_matches("City of ").trim_start_matches("Shire of ").to_owned()
                }),
                centroid,
                median_rent_2br: from(|s| s.median_rent_2br),
                median_rent_3br: from(|s| s.median_rent_3br),
                crime_per_100k: from(|s| s.crime_per_100k),
                walkability_idx: from(|s| s.walkability_idx),
                canopy_pct: from(|s| s.canopy_pct),
                avg_noise_db: noise / samples.len() as f32,
                amenity_density: from(|s| s.amenity_density),
                school_score: from(|s| s.school_score),
                flood_exposure: from(|s| s.flood_exposure),
                figures_from: figures.map(|s| s.name.clone()),
                supermarket_walk_m: walks.get(walks.len() / 2).copied(),
                samples,
                bbox: area.bbox,
                polygon: outline,
                world_polygon: Vec::new(),
                tri_indices: Vec::new(),
            };
            rec.rebuild_geometry();
            rec
        })
        .collect();
    suburbs.sort_by(|a, b| a.name.cmp(&b.name));
    SuburbLayer { suburbs }
}

/// Metres on foot from `at` to the closest place a field was spread from, and which place.
fn walk_metres(field: &Field, streets: &StreetGraph, at: LatLon) -> (f32, u32) {
    let (minutes, place) = field.at(streets.link(at), 1.0 / WALK_M_PER_MIN);
    (minutes * WALK_M_PER_MIN, place)
}

/// Walking times from everywhere to the nearest of `places`.
fn walks_to(streets: &StreetGraph, places: impl Iterator<Item = (LatLon, f32)>) -> Field {
    streets.walk_field(places.enumerate().flat_map(|(i, (at, radius))| {
        streets.entrances(at, radius).into_iter().map(move |(n, m)| (n, m / WALK_M_PER_MIN, i as u32))
    }))
}

/// Parse the extract into suburbs, streets, supermarkets and described buildings. Buildings cover
/// the suburbs centred within [`COVERAGE_KM`] of the CBD, with `detected` outlines where OSM has none.
pub fn region_from_extract(pbf: &[u8], detected: Vec<Vec<LatLon>>, estimates: &SuburbLayer) -> Result<Region> {
    let mut raw = read(pbf)?;
    let extra = fill_gaps(&raw.buildings, detected);
    raw.buildings.extend(extra);

    let mut roads = Grid::new(ROAD_REACH_M);
    for road in std::mem::take(&mut raw.roads) {
        // A segment can span squares; register it in each one its extent touches.
        let ((y0, x0), (y1, x1)) = (roads.key(road.line[0]), roads.key(road.line[1]));
        for y in y0.min(y1)..=y0.max(y1) {
            for x in x0.min(x1)..=x0.max(x1) {
                roads.insert((y, x), Road { ..road });
            }
        }
    }
    let to_stop = walks_to(
        &raw.streets,
        raw.stops.iter().map(|s| (s.at, if s.is_station { BIG_PLACE_RADIUS_M } else { 0.0 })),
    );
    let to_market = walks_to(&raw.streets, raw.supermarkets.iter().map(|s| (s.coord, BIG_PLACE_RADIUS_M)));
    let suburbs = suburbs_from(&raw, estimates, &roads, &to_market);
    // Outlines overlap nowhere, so the first one containing a building is its suburb.
    let areas: Vec<(&Suburb, Option<&SuburbRecord>, bool)> = raw
        .suburbs
        .iter()
        .map(|a| {
            let rec = suburbs.suburbs.iter().find(|s| s.name == a.name || (a.name == "Melbourne" && s.id == "melbourne_cbd"));
            let near = rec.is_some_and(|r| haversine_km(r.centroid, MELBOURNE_CENTER) <= COVERAGE_KM);
            (a, rec, near)
        })
        .collect();
    let mut addresses = Grid::new(60.0);
    for a in std::mem::take(&mut raw.addresses) {
        addresses.insert(addresses.key(a.0), a);
    }
    let flood_zones = melbourne_flood_zones();

    let mut out: Vec<BuildingFootprint> = std::mem::take(&mut raw.buildings)
        .into_par_iter()
        .filter_map(|r| {
            let btype = BuildingType::from_db_str(&r.tags["building"]);
            let tag = |k: &str| r.tags.get(k).map(String::as_str);
            let mut b = BuildingFootprint {
                id: 0,
                osm_id: r.id,
                address: String::new(),
                suburb: String::new(),
                suburb_id: String::new(),
                building_type: btype,
                levels: tag("building:levels")
                    .and_then(|s| s.parse::<u8>().ok())
                    .unwrap_or(match btype {
                        BuildingType::Apartment | BuildingType::Commercial => 5,
                        BuildingType::MixedUse => 3,
                        _ => 2,
                    })
                    .clamp(1, 80),
                area_sqm: 0.0,
                centroid: r.polygon[0],
                bbox: BoundingBox::from_points(&r.polygon),
                polygon: r.polygon,
                tri_indices: Vec::new(),
                parent_h3: default_melbourne_h3(),
                arterial_noise_db: BACKGROUND_DB,
                nearest_stop_walk_m: 0.0,
                nearest_stop_name: String::new(),
                supermarket_walk_m: None,
                supermarket_name: String::new(),
                flood_risk: 0.0,
                source: if r.id.is_some() { "OpenStreetMap" } else { "Detected from imagery (Microsoft)" }.into(),
            };
            b.rebuild_geometry();
            if b.tri_indices.is_empty()
                || b.area_sqm < if r.id.is_some() { 18.0 } else { DETECTED_MIN_SQM }
            {
                return None;
            }

            let home = areas.iter().find(|(a, ..)| a.contains(b.centroid));
            if !home.map_or_else(|| haversine_km(b.centroid, MELBOURNE_CENTER) <= COVERAGE_KM, |h| h.2) {
                return None;
            }
            let name = home.map_or("Greater Melbourne", |h| h.0.name.as_str());
            b.suburb_id = home.and_then(|h| h.1).map(|r| r.id.clone()).unwrap_or_default();
            b.suburb = name.to_owned();

            let own = tag("addr:street").map(|st| match tag("addr:housenumber") {
                Some(n) => format!("{n} {st}"),
                None => st.to_owned(),
            });
            let street = own.filter(|_| tag("addr:housenumber").is_some()).or_else(|| {
                let (lo, hi) = (
                    LatLon::new(b.bbox.min_lat, b.bbox.min_lon),
                    LatLon::new(b.bbox.max_lat, b.bbox.max_lon),
                );
                addresses
                    .around(lo, hi, 0)
                    .filter(|(at, _)| b.contains_point(*at))
                    .map(|(_, a)| a)
                    .min_by_key(|a| (a.len(), a.as_str()))
                    .cloned()
            });
            let street = street.or_else(|| tag("addr:street").map(str::to_owned));
            b.address = match (tag("name"), street) {
                (Some(n), Some(s)) => format!("{n} ({s}, {name})"),
                (Some(n), None) => format!("{n}, {name}"),
                (None, Some(s)) => format!("{s}, {name}"),
                (None, None) => match r.id {
                    Some(id) => format!("{}{id}, {name}", NO_ADDRESS[1]),
                    None => format!("{}, {name}", NO_ADDRESS[0]),
                },
            };

            b.arterial_noise_db = road_noise_db(b.centroid, &roads);
            // No stop within reach scores as far away, not as unknown.
            let (stop_m, stop) = walk_metres(&to_stop, &raw.streets, b.centroid);
            (b.nearest_stop_name, b.nearest_stop_walk_m) = match raw.stops.get(stop as usize) {
                Some(s) if stop_m <= 8_000.0 => (s.name.clone(), stop_m),
                _ => ("None within 8 km".into(), 8_000.0),
            };
            let (market_m, market) = walk_metres(&to_market, &raw.streets, b.centroid);
            if let Some(m) = raw.supermarkets.get(market as usize) {
                b.supermarket_walk_m = Some(market_m);
                b.supermarket_name = m.name.clone();
            }
            b.flood_risk = flood_risk_at(b.centroid, &flood_zones);
            Some(b)
        })
        .collect();

    // Stable, so detected buildings (no id) keep their file order at the front.
    out.sort_by_key(|b| b.osm_id);
    out.dedup_by(|a, b| a.osm_id.is_some() && a.osm_id == b.osm_id);
    for (i, b) in out.iter_mut().enumerate() {
        b.id = i as u64 + 1;
    }
    drop(areas);
    Ok(Region { suburbs, buildings: out, streets: raw.streets, supermarkets: raw.supermarkets })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boundary_ways_join_in_any_order_and_direction() {
        let rings = stitch(vec![vec![1, 2, 3], vec![5, 4, 3], vec![5, 6, 1], vec![8, 9]]);
        assert_eq!(rings.len(), 1);
        assert_eq!(rings[0].len(), 7);
    }

    #[test]
    fn detected_outlines_only_fill_gaps() {
        let square = |lat: f64, lon: f64, half: f64| {
            vec![
                LatLon::new(lat - half, lon - half),
                LatLon::new(lat - half, lon + half),
                LatLon::new(lat + half, lon + half),
                LatLon::new(lat + half, lon - half),
            ]
        };
        let osm = [RawBuilding { id: Some(1), polygon: square(-37.74, 145.0, 5e-5), tags: HashMap::new() }];
        let kept = fill_gaps(
            &osm,
            vec![
                square(-37.74, 145.0, 2e-4),      // surrounds the OSM building
                square(-37.74003, 145.0, 5e-5),   // overlaps it
                square(-37.7405, 145.0, 5e-5),    // next door
            ],
        );
        assert_eq!(kept.len(), 1);
        assert!(kept[0].id.is_none() && kept[0].polygon[0].lat < -37.7405);
    }

    #[test]
    fn noise_comes_from_the_road_nearby() {
        let home = LatLon::new(-37.74, 145.00);
        let east = |m: f64| LatLon::new(home.lat, home.lon + m / (M_PER_DEG * COS_MELBOURNE));
        let mut roads = Grid::new(ROAD_REACH_M);
        let line = [LatLon::new(home.lat - 0.001, east(36.0).lon), LatLon::new(home.lat + 0.001, east(36.0).lon)];
        roads.insert(roads.key(line[0]), Road { line, peak_db: 71.0 });
        assert!((road_noise_db(home, &roads) - 69.0).abs() < 0.05);
        assert_eq!(road_noise_db(east(-900.0), &roads), BACKGROUND_DB);
    }

    #[test]
    fn only_big_chains_count_and_only_once() {
        let shop = |name: &str| {
            let name = name.to_owned();
            supermarket_chain(move |k| match k {
                "shop" => Some("supermarket".into()),
                "name" => Some(name.clone()),
                _ => None,
            })
        };
        assert_eq!(shop("Woolworths Metro"), Some("Woolworths"));
        assert_eq!(shop("Supa IGA Kew"), Some("IGA"));
        assert_eq!(shop("ALDI"), Some("Aldi"));
        assert_eq!(shop("Migas Grocer"), None);
        let at = |name: &str, lat: f64| Supermarket { chain: "Coles".into(), name: name.into(), coord: LatLon::new(lat, 145.0) };
        let kept = drop_doubles(vec![at("Coles", -37.8), at("Coles Kew", -37.8005), at("Coles", -37.81)]);
        assert_eq!(kept.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["Coles Kew", "Coles"]);
    }
}
