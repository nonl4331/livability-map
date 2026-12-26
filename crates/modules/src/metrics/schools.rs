//! The government schools a home is zoned to, and the walk there.

use crate::inputs::{FAR_M, Inputs, Spot, walk_m, walk_words};
use crate::sources::{areas::Areas, names};
use crate::{Module, Values};
use anyhow::{Context, Result, ensure};
use livability_engine::geo::{LatLon, point_to_polyline_dist_m};
use livability_engine::metrics::{LimitHint, MetricSpec, Pillar, Role};
use livability_engine::scoring::{FactorMetric, ResponseCurve};
use livability_engine::streets::Field;
use livability_engine::timetable::WALK_M_PER_MIN;
use rayon::prelude::*;
use std::collections::HashMap;
use std::io::{Cursor, Read};

const ZONES_URL: &str = "https://content.vic.gov.au/sites/default/files/2026-10/dv418_DataVic_School_Zones_2026_MAR26.zip";
const SCHOOLS_URL: &str = "https://content.vic.gov.au/sites/default/files/2026-11/dv402-SchoolLocations2025.csv";
const SOURCE: &str = "Victorian Department of Education";

pub static MODULE: Module = Module {
    id: "schools",
    name: "Zoned schools",
    about: "Walk to the government school each address is zoned to, replacing the built-in school guesses.",
    metrics: &[
        MetricSpec {
            id: "primary_walk",
            name: "Walk to Zoned Primary School",
            unit: "m",
            pillar: Pillar::DailyLife,
            role: Role::Supplies(FactorMetric::Schools),
            curve: ResponseCurve::Decay { free_zone: 500.0, scale: 1_100.0, power: 1.4 },
            weight: 0.08,
            limit: Some(LimitHint { start: 1_600.0, is_max: true }),
            about: "Street walk to the primary school whose 2026 zone the address is in. Distance only: no openly licensed school results exist, and zones change every year. Schools with several campuses may have no figure, because only the main address is published.",
            source: SOURCE,
            plain: |m| format!("the zoned primary school is {}", walk_words(m)),
        },
        MetricSpec {
            id: "secondary_walk",
            name: "Walk to Zoned Secondary School",
            unit: "m",
            pillar: Pillar::DailyLife,
            role: Role::Extra,
            curve: ResponseCurve::Decay { free_zone: 1_000.0, scale: 2_500.0, power: 1.4 },
            weight: 0.08,
            limit: Some(LimitHint { start: 3_000.0, is_max: true }),
            about: "Street walk to the secondary school zoned for Year 7 in 2026. Schools with several campuses may have no figure, because only the main address is published.",
            source: SOURCE,
            plain: |m| format!("the zoned secondary school is {}", walk_words(m)),
        },
    ],
    compute,
};

/// `Glenroy Secondary College` and `Glenroy College` are one school in two of the department's files.
fn short_key(name: &str) -> String {
    let words = name.split_whitespace().filter(|w| !["secondary", "college"].contains(&w.to_lowercase().as_str()));
    format!("short {}", names::key(&words.collect::<Vec<_>>().join(" ")))
}

/// Government schools by name.
fn read_schools(csv: &[u8]) -> Result<HashMap<String, LatLon>> {
    let text = String::from_utf8_lossy(csv);
    let mut reader = csv::Reader::from_reader(text.trim_start_matches('\u{feff}').as_bytes());
    let headers = reader.headers()?.clone();
    let col = |n: &str| headers.iter().position(|h| h == n).with_context(|| format!("no column {n}"));
    let (sector, name, x, y) = (col("Education_Sector")?, col("School_Name")?, col("X")?, col("Y")?);
    let (mut out, mut short) = (HashMap::new(), HashMap::new());
    for row in reader.records() {
        let row = row?;
        if let (Some("Government"), Some(n), Ok(lon), Ok(lat)) = (row.get(sector), row.get(name), row[x].parse(), row[y].parse()) {
            let at = LatLon::new(lat, lon);
            if n.contains("College") {
                short.entry(short_key(n)).or_insert_with(Vec::new).push(at);
            }
            out.insert(names::key(n), at);
        }
    }
    // Only where the shorter name still means one school.
    out.extend(short.into_iter().filter(|(_, list)| list.len() == 1).map(|(k, list)| (k, list[0])));
    Ok(out)
}

fn zones(zip: &[u8], stem: &str) -> Result<Areas> {
    let mut zip = zip::ZipArchive::new(Cursor::new(zip)).context("the school zones are not a zip")?;
    let name = zip.file_names().find(|n| n.contains(stem) && n.ends_with(".geojson")).map(str::to_owned);
    let mut raw = Vec::new();
    zip.by_name(&name.with_context(|| format!("no {stem} zones"))?)?.read_to_end(&mut raw)?;
    Areas::from_geojson(&raw)
}

fn compute(inputs: &Inputs) -> Result<Vec<Values>> {
    let schools = read_schools(&inputs.fetch(SCHOOLS_URL, 180, "Education_Sector")?.bytes)?;
    let zip = inputs.fetch(ZONES_URL, 180, "PK\u{3}\u{4}")?.bytes;
    [("primary_walk", "Primary_Integrated"), ("secondary_walk", "Year7")]
        .into_iter()
        .map(|(id, stem)| {
            let mut zones = zones(&zip, stem)?;
            let at = |a: &crate::sources::areas::Area| {
                let known = |field: &str| schools.get(&names::key(a.text(field))).copied();
                // The main address of a school with several campuses can be suburbs away.
                let close = |p: &LatLon| {
                    const NEAR_M: f32 = 1_000.0;
                    a.contains(*p) || a.rings.iter().any(|r| point_to_polyline_dist_m(*p, r) <= NEAR_M)
                };
                let short = || schools.get(&short_key(a.text("School_Name"))).copied().filter(|_| stem == "Year7");
                known("Campus_Name").or_else(|| known("School_Name").or_else(short).filter(close))
            };
            // Zones around Melbourne only, each with a school that could be found.
            let (south_west, north_east) = inputs.streets.bounds();
            let near = |p: &LatLon| {
                (south_west.lat..north_east.lat).contains(&p.lat) && (south_west.lon..north_east.lon).contains(&p.lon)
            };
            let lost: std::collections::BTreeSet<&str> = zones
                .list
                .iter()
                .filter(|a| at(a).is_none() && a.rings[0].iter().any(near))
                .map(|a| a.text("School_Name"))
                .collect();
            if !lost.is_empty() {
                let list: Vec<&str> = lost.into_iter().collect();
                inputs.note(format!("no address found near the zones of {}; homes zoned there have no figure", list.join(", ")));
            }
            zones.list.retain(|a| at(a).is_some_and(|p| near(&p)));
            let zones = Areas::new(zones.list);
            ensure!(!zones.list.is_empty(), "no school in the zones could be found on the map");
            let reach_min = FAR_M / WALK_M_PER_MIN;
            let walks: Vec<Field> = zones
                .list
                .par_iter()
                .map(|a| inputs.streets.walk_to(at(a).expect("kept above"), 0, reach_min))
                .collect();
            Ok(inputs.measure(id, "2026 zones", |s: &Spot| {
                zones.at(s.at).map(|(i, _)| walk_m(&walks[i], s)).fold(f32::NAN, f32::min)
            }))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_government_schools_with_a_position_are_used() {
        let csv = "\u{feff}Education_Sector,School_Name,X,Y\nGovernment,Alpha Primary School,145.0,-37.8\n\
                   Catholic,Beta School,145.1,-37.8\nGovernment,Gamma College,,\n";
        let s = read_schools(csv.as_bytes()).unwrap();
        assert_eq!(s.len(), 1);
        let csv = "Education_Sector,School_Name,X,Y\nGovernment,Glenroy College,145.0,-37.7\n\
                   Government,Twin College,145.0,-37.8\nGovernment,Twin Secondary College,145.1,-37.8\n";
        let t = read_schools(csv.as_bytes()).unwrap();
        assert!(t.contains_key(&short_key("Glenroy Secondary College")));
        assert!(!t.contains_key(&short_key("Twin Secondary College")), "could be either");
        assert_eq!(s[&names::key("Alpha Primary School")], LatLon::new(-37.8, 145.0));
    }
}
