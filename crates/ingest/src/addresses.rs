//! Addresses for buildings that OpenStreetMap has none for, from the state's address register.

use crate::cache::PoliteHttpClient;
use crate::osm_extract::{Grid, metres};
use anyhow::{Context, Result};
use livability_engine::buildings::BuildingFootprint;
use livability_engine::geo::{LatLon, point_to_polyline_dist_m};
use rayon::prelude::*;
use serde::Deserialize;
use std::collections::BTreeSet;

const LAYER: &str = "https://services-ap1.arcgis.com/P744lA0wf4LlBZ84/ArcGIS/rest/services/Vicmap_Address/FeatureServer/0/query";
/// Numbered addresses, with blocks of flats once rather than once per flat.
const WHERE: &str = "house_number_1+IS+NOT+NULL+AND+(label_address%3D%27Y%27+OR+blg_unit_id_1+IS+NULL)";
/// Squares asked for at a time, in thousandths of a degree.
const SQUARE_LAT: i32 = 30;
const SQUARE_LON: i32 = 40;
/// An address point this close to the walls is taken as the building's own. The register puts the
/// point on the property, not always on the house.
const OWN_M: f64 = 10.0;
/// Further away, up to this, the building is described as being near it.
const NEAR_M: f64 = 80.0;

pub(crate) const NO_ADDRESS: [&str; 2] = ["Unaddressed building", "Building #"];

fn lacks_address(b: &BuildingFootprint) -> bool {
    NO_ADDRESS.iter().any(|p| b.address.starts_with(p))
}

#[derive(Deserialize)]
struct Answer {
    features: Vec<Feature>,
    #[serde(default, rename = "exceededTransferLimit")]
    more: bool,
}

#[derive(Deserialize)]
struct Feature {
    attributes: Attributes,
    geometry: Option<Point>,
}

#[derive(Deserialize)]
struct Attributes {
    num_road_address: Option<String>,
}

#[derive(Deserialize)]
struct Point {
    x: f64,
    y: f64,
}

/// `203/12A O'BRIEN STREET` becomes `12A O'Brien Street`.
fn tidy(raw: &str) -> String {
    let street = raw.rsplit('/').next().unwrap_or(raw);
    let word = |w: &str| {
        if w.starts_with(|c: char| c.is_ascii_digit()) {
            return w.to_uppercase();
        }
        let mut up = true;
        let lower = w.to_lowercase();
        let mut out = String::with_capacity(w.len());
        for (i, c) in lower.char_indices() {
            // O'Brien and McNamara, but St George's.
            let after_o = i == 2 && lower.starts_with("o'");
            let after_mc = i == 2 && lower.starts_with("mc") && lower.len() > 3;
            out.extend(if up || after_o || after_mc { c.to_uppercase().collect::<Vec<_>>() } else { vec![c] });
            up = c == '-' || c == '(';
        }
        out
    };
    street.split_whitespace().map(word).collect::<Vec<_>>().join(" ")
}

fn square(p: LatLon) -> (i32, i32) {
    let step = |deg: f64, size: i32| ((deg * 1000.0).floor() as i32).div_euclid(size);
    (step(p.lat, SQUARE_LAT), step(p.lon, SQUARE_LON))
}

/// Registered addresses in one square and a margin around it.
fn read_square(client: &PoliteHttpClient, (y, x): (i32, i32)) -> Result<Vec<(LatLon, String)>> {
    let deg = |v: i32| f64::from(v) / 1000.0;
    let mut out = Vec::new();
    loop {
        let url = format!(
            "{LAYER}?where={WHERE}&geometryType=esriGeometryEnvelope&inSR=4326&outSR=4326&geometry={:.3},{:.3},{:.3},{:.3}\
             &outFields=num_road_address&orderByFields=OBJECTID&resultType=standard&geometryPrecision=6&resultOffset={}&f=json",
            deg(x * SQUARE_LON) - 0.001,
            deg(y * SQUARE_LAT) - 0.001,
            deg((x + 1) * SQUARE_LON) + 0.001,
            deg((y + 1) * SQUARE_LAT) + 0.001,
            out.len(),
        );
        // Error pages come with status 200, so only an answer that reads properly is kept.
        let check = |b: &[u8]| serde_json::from_slice::<Answer>(b).map(|_| ()).context("not an address list");
        let (resp, _) = client.fetch_checked(&url, None, 365 * 86_400, &check)?;
        let answer: Answer = serde_json::from_slice(&resp.bytes)?;
        let got = answer.features.len();
        out.extend(answer.features.into_iter().map(|f| {
            let at = f.geometry.map_or(LatLon::new(0.0, 0.0), |g| LatLon::new(g.y, g.x));
            (at, f.attributes.num_road_address.unwrap_or_default())
        }));
        if !answer.more || got == 0 {
            return Ok(out);
        }
    }
}

/// Give buildings without an address the registered one on or beside them. Returns what to report.
pub fn fill_addresses(client: &PoliteHttpClient, buildings: &mut [BuildingFootprint]) -> String {
    let squares: BTreeSet<_> = buildings.iter().filter(|b| lacks_address(b)).map(|b| square(b.centroid)).collect();
    let mut grid = Grid::new(NEAR_M);
    let mut failed: Vec<String> = Vec::new();
    for &s in &squares {
        match read_square(client, s) {
            Ok(list) => {
                for (at, text) in list.into_iter().filter(|(_, t)| !t.trim().is_empty()) {
                    grid.insert(grid.key(at), (at, text));
                }
            }
            Err(e) => {
                failed.push(format!("{e:#}"));
                // Offline or refused: no use asking a hundred times.
                if failed.len() > 3 {
                    break;
                }
            }
        }
    }
    let before = buildings.iter().filter(|b| lacks_address(b)).count();
    assign(buildings, &grid);
    let left = buildings.iter().filter(|b| lacks_address(b)).count();
    let problem = failed.first().map(|e| format!("; address download skipped for some areas: {e}")).unwrap_or_default();
    format!("Vicmap Address: {} of {before} buildings without an address now have one{problem}", before - left)
}

fn assign(buildings: &mut [BuildingFootprint], register: &Grid<(LatLon, String)>) {
    buildings.par_iter_mut().filter(|b| lacks_address(b)).for_each(|b| {
        let (lo, hi) = (LatLon::new(b.bbox.min_lat, b.bbox.min_lon), LatLon::new(b.bbox.max_lat, b.bbox.max_lon));
        let mut ring = b.polygon.clone();
        ring.extend(b.polygon.first().copied());
        let distance = |at: LatLon| if b.contains_point(at) { 0.0 } else { f64::from(point_to_polyline_dist_m(at, &ring)) };
        let best = register
            .around(lo, hi, 1)
            .map(|(at, text)| (distance(*at), metres(*at, b.centroid), text))
            .min_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
        match best {
            Some((m, _, text)) if m <= OWN_M => b.address = format!("{}, {}", tidy(text), b.suburb),
            Some((m, _, text)) if m <= NEAR_M => b.address = format!("Near {}, {}", tidy(text), b.suburb),
            _ => {}
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use livability_engine::buildings::generate_melbourne_baseline_buildings;
    use livability_engine::routing::TransitNetwork;
    use livability_engine::suburbs::build_melbourne_suburbs;

    #[test]
    fn register_text_reads_like_an_address() {
        assert_eq!(tidy("203/545 RATHDOWNE STREET"), "545 Rathdowne Street");
        assert_eq!(tidy("12A O'BRIEN STREET"), "12A O'Brien Street");
        assert_eq!(tidy("1-3 MCNAMARA AVENUE"), "1-3 McNamara Avenue");
        assert_eq!(tidy("5 ST GEORGE'S ROAD NORTH"), "5 St George's Road North");
    }

    #[test]
    fn squares_follow_the_grid_south_and_east() {
        assert_eq!(square(LatLon::new(-37.8001, 145.0)), (-1261, 3625));
        assert_eq!(square(LatLon::new(-37.7999, 145.0399)), (-1260, 3625));
    }

    #[test]
    fn close_points_name_a_building_and_distant_ones_only_locate_it() {
        let suburbs = build_melbourne_suburbs();
        let mut all = generate_melbourne_baseline_buildings(&suburbs, &TransitNetwork::build_melbourne_default()).buildings;
        all.truncate(1);
        let mut run = |old: &str, north_m: f64| {
            let b = &mut all[0];
            b.address = old.into();
            let mut grid = Grid::new(NEAR_M);
            if north_m >= 0.0 {
                let at = LatLon::new(b.bbox.max_lat + north_m / 111_195.0, b.centroid.lon);
                grid.insert(grid.key(at), (at, "7 HIGH STREET".to_owned()));
            }
            assign(&mut all, &grid);
            all[0].address.clone()
        };
        assert!(run("Unaddressed building, X", 3.0).starts_with("7 High Street, "));
        assert!(run("Building #12, X", 40.0).starts_with("Near 7 High Street, "));
        assert_eq!(run("Building #12, X", 300.0), "Building #12, X");
        assert_eq!(run("1 Low Street, X", 3.0), "1 Low Street, X", "a known address stays");
    }
}
