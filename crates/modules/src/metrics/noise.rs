//! Everything that makes a place loud: roads, trains, trams, planes and late venues together.

use crate::sources::areas::Areas;
use crate::{Module, Values, inputs::Inputs};
use anyhow::Result;
use livability_engine::geo::LatLon;
use livability_engine::metrics::{LimitHint, MetricSpec, Pillar, Role};
use livability_engine::scoring::{FactorMetric, ResponseCurve};
use livability_ingest::places::{PlaceKind, RailKind};
use std::collections::HashMap;

pub static MODULE: Module = Module {
    id: "noise",
    name: "All-round noise",
    about: "Adds trains, trams, flight paths, late venues and the hum of dense areas to the road noise the app already estimates.",
    metrics: &[MetricSpec {
        id: "noise_all",
        name: "Noise (incl. Aircraft)",
        unit: "dB",
        pillar: Pillar::Senses,
        role: Role::Supplies(FactorMetric::QuietnessNoise),
        curve: ResponseCurve::LinearClamped { min: 50.0, max: 71.0, invert: true },
        weight: 0.12,
        limit: Some(LimitHint { start: 60.0, is_max: true }),
        about: "One figure for everything you would hear: busy roads, trains and trams, aircraft (the official airport noise zones), late venues, and the people living around. Modelled, not measured. Walls, building height and neighbours are ignored.",
        source: "OpenStreetMap, ABS, planning scheme",
        plain: |v| match v {
            v if v < 51.0 => "quiet: birds and distant traffic".into(),
            v if v < 56.0 => "some traffic hum".into(),
            v if v < 62.0 => "noticeable: you would hear it with windows open".into(),
            v if v < 68.0 => "loud: raises voices outdoors".into(),
            _ => "very loud, day and night".into(),
        },
    }],
    compute,
};

const PLANNING: &str = "https://plan-gis.mapshare.vic.gov.au/arcgis/rest/services/Planning/Vicplan_PlanningSchemeOverlays/MapServer";
/// Outdoor level under the flight paths: in the inner airport zones (MAEO1, AEO1), and in the outer.
const AIRCRAFT_DB: [f32; 2] = [66.0, 63.0];
/// Track and venues further away than this are ignored.
const REACH_M: f64 = 250.0;

struct Source {
    line: [LatLon; 2],
    /// Level beside it, and the distance at which it starts to fade.
    db: f32,
    from_m: f32,
}

/// Loudness of several sources at once.
pub fn add_db(levels: impl Iterator<Item = f32>) -> f32 {
    10.0 * levels.map(|l| 10f32.powf(l / 10.0)).sum::<f32>().log10()
}

fn metres_to(line: [LatLon; 2], p: LatLon) -> f32 {
    let xy = |q: LatLon| [(q.lon - p.lon) * 87_800.0, (q.lat - p.lat) * 111_195.0];
    let ([ax, ay], [bx, by]) = (xy(line[0]), xy(line[1]));
    let (dx, dy) = (bx - ax, by - ay);
    let t = (-(ax * dx + ay * dy) / (dx * dx + dy * dy).max(1e-6)).clamp(0.0, 1.0);
    (ax + t * dx).hypot(ay + t * dy) as f32
}

/// A line of moving vehicles loses about 4.5 dB with every doubling of distance over soft ground.
fn faded(s: &Source, metres: f32) -> f32 {
    s.db - 15.0 * (metres.max(s.from_m) / s.from_m).log10()
}

/// The hum of a settled area grows by 10 dB for ten times the people (US EPA, 1974). That formula
/// includes traffic, which is counted separately here, so it is lowered by `OWN_TRAFFIC_DB`.
fn neighbours_db(per_km2: f32) -> f32 {
    const OWN_TRAFFIC_DB: f32 = 8.0;
    const PER_SQUARE_MILE: f32 = 2.59;
    22.0 + 10.0 * (per_km2 * PER_SQUARE_MILE).max(1.0).log10() - OWN_TRAFFIC_DB
}

fn aircraft_db(zone: &str) -> f32 {
    AIRCRAFT_DB[usize::from(!zone.ends_with('1'))]
}

fn square(p: LatLon) -> (i32, i32) {
    ((p.lat * 111_195.0 / REACH_M).floor() as i32, (p.lon * 87_800.0 / REACH_M).floor() as i32)
}

fn compute(inputs: &Inputs) -> Result<Vec<Values>> {
    let places = inputs.places()?;
    let rails = places.rails.iter().map(|&(kind, line)| match kind {
        RailKind::Train => Source { line, db: 66.0, from_m: 15.0 },
        RailKind::Tram => Source { line, db: 60.0, from_m: 10.0 },
    });
    let late = places.places.iter().filter(|p| p.kind == PlaceKind::LateVenue);
    let venues = late.map(|p| Source { line: [p.at, p.at], db: 60.0, from_m: 15.0 });
    let mut near: HashMap<(i32, i32), Vec<Source>> = HashMap::new();
    for s in rails.chain(venues) {
        near.entry(square(s.line[0])).or_default().push(s);
    }
    let people = inputs.people()?;
    let zones = [(27, "MAEO"), (22, "AEO")]
        .iter()
        .map(|(layer, _)| Areas::from_service(inputs, &format!("{PLANNING}/{layer}"), "ZONE_CODE", 180))
        .collect::<Result<Vec<_>>>()?;
    Ok(vec![inputs.measure("noise_all", "this month", |spot| {
        let (y, x) = square(spot.at);
        // The two nearest tracks of a pair are one railway, so only the loudest of each square counts.
        let others = (y - 1..=y + 1).flat_map(|y| (x - 1..=x + 1).map(move |x| (y, x))).filter_map(|k| near.get(&k));
        let loudest = others
            .flatten()
            .map(|s| (s, metres_to(s.line, spot.at)))
            .filter(|(_, m)| f64::from(*m) < REACH_M)
            .map(|(s, m)| faded(s, m))
            .fold(0.0, f32::max);
        let planes = zones.iter().flat_map(|z| z.at(spot.at)).map(|(_, a)| aircraft_db(a.text("ZONE_CODE"))).fold(0.0, f32::max);
        add_db([spot.road_db, loudest, planes, neighbours_db(people.density(spot.at))].into_iter())
    })])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_equal_sources_add_three_decibels() {
        assert!((add_db([60.0, 60.0].into_iter()) - 63.0).abs() < 0.05);
        assert!((add_db([50.0, 0.0, 0.0].into_iter()) - 50.0).abs() < 0.01, "silence adds nothing");
    }

    #[test]
    fn inner_airport_zones_are_louder() {
        assert!(aircraft_db("MAEO1") > aircraft_db("MAEO2"));
        assert_eq!(aircraft_db("AEO"), aircraft_db("AEO2"));
    }

    #[test]
    fn sound_fades_with_distance_but_not_right_beside_the_track() {
        let track = Source { line: [LatLon::new(-37.8, 145.0), LatLon::new(-37.8, 145.01)], db: 66.0, from_m: 15.0 };
        assert_eq!(faded(&track, 3.0), 66.0);
        assert!((faded(&track, 30.0) - 61.5).abs() < 0.1);
        let m = metres_to(track.line, LatLon::new(-37.801, 145.005));
        assert!((m - 111.2).abs() < 0.5, "{m}");
    }
}
