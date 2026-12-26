//! Cycling for the many who will not share a lane with trucks.

use crate::{Module, Values, inputs::{Inputs, Spot}};
use anyhow::{Result, ensure};
use livability_engine::geo::LatLon;
use livability_engine::metrics::{MetricSpec, Pillar, Role};
use livability_engine::routing::TransitMode;
use livability_engine::scoring::ResponseCurve;
use livability_engine::streets::{Field, Link, Seed};
use livability_engine::timetable::WALK_M_PER_MIN;
use livability_ingest::places::PlaceKind;

/// Most adults will ride on streets up to this level of traffic stress.
const CALM: u8 = 2;
const LIMIT_MIN: f32 = 15.0;

pub static MODULE: Module = Module {
    id: "cycling",
    name: "Low-stress cycling",
    about: "How well quiet streets and bike paths connect to everyday places, after the Level of Traffic Stress method.",
    metrics: &[MetricSpec {
        id: "calm_cycling",
        name: "Low-Stress Cycling",
        unit: "%",
        pillar: Pillar::Mobility,
        role: Role::Extra,
        curve: ResponseCurve::LinearClamped { min: 25.0, max: 95.0, invert: false },
        weight: 0.10,
        limit: None,
        about: "Rides to the nearest shops, school, station, large park and library or bank, on paths, protected lanes and quiet streets only, compared with the most direct way. 100% means no detour and nothing beyond 15 minutes. Crossings of busy roads are not judged.",
        source: "OpenStreetMap",
        plain: |v| match v {
            v if v < 40.0 => "cut off by busy roads".into(),
            v if v < 70.0 => "some calm routes, with detours or pushing".into(),
            v if v < 90.0 => "most errands have a calm route".into(),
            _ => "calm routes nearly everywhere".into(),
        },
    }],
    compute,
};

/// 1 for a calm route as short as any, less for detours, 0 beyond the limit.
fn mark(calm_min: f32, any_min: f32) -> f32 {
    if calm_min > LIMIT_MIN { 0.0 } else { ((any_min + 1.0) / (calm_min + 1.0)).min(1.0) }
}

fn compute(inputs: &Inputs) -> Result<Vec<Values>> {
    ensure!(inputs.streets.edges().iter().any(|e| e.stress > 0), "the stored streets have no cycling details yet; sync again");
    let places = inputs.places()?;
    let of_kind = |kind: PlaceKind| -> Vec<LatLon> { places.places.iter().filter(|p| p.kind == kind).map(|p| p.at).collect() };
    let stations = inputs.network.stops.iter().filter(|s| s.mode == TransitMode::Train).map(|s| s.coord).collect();
    let doors = |list: Vec<LatLon>| -> Vec<Seed> {
        let near = |p| inputs.streets.entrances(p, 60.0).into_iter().map(|(n, m)| (n, m / WALK_M_PER_MIN, 0));
        list.into_iter().flat_map(near).collect()
    };
    let goals: Vec<Vec<Seed>> = vec![
        doors(of_kind(PlaceKind::Groceries)),
        doors(of_kind(PlaceKind::School)),
        doors(of_kind(PlaceKind::Services)),
        doors(stations),
        crate::sources::greens::gates(inputs, places, 5.0),
    ];
    let fields: Vec<[Field; 2]> = goals
        .iter()
        .map(|g| [CALM, u8::MAX].map(|most| inputs.streets.calm_ride_field(g.iter().copied(), most, 4.0 * LIMIT_MIN)))
        .collect();
    Ok(vec![inputs.measure("calm_cycling", "this month", |s: &Spot| {
        if s.link == Link::NONE {
            return f32::NAN;
        }
        let minutes = |f: &Field| f.at(s.link, 1.0 / WALK_M_PER_MIN).0;
        100.0 * fields.iter().map(|[calm, any]| mark(minutes(calm), minutes(any))).sum::<f32>() / fields.len() as f32
    })])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detours_cost_and_far_places_count_for_nothing() {
        assert_eq!(mark(5.0, 5.0), 1.0);
        assert!((mark(9.0, 4.0) - 0.5).abs() < 1e-5);
        assert_eq!(mark(15.1, 3.0), 0.0);
        assert_eq!(mark(f32::INFINITY, f32::INFINITY), 0.0);
    }
}
