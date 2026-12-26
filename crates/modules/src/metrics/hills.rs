//! How steep the streets around are, for walking, prams and bikes.

use crate::{Module, Values, inputs::Inputs};
use anyhow::Result;
use livability_engine::geo::LatLon;
use livability_engine::metrics::{LimitHint, MetricSpec, Pillar, Role};
use livability_engine::scoring::ResponseCurve;
use livability_engine::streets::WALK;
use std::collections::HashMap;

pub static MODULE: Module = Module {
    id: "hills",
    name: "Hilliness",
    about: "Average slope of the streets within a few hundred metres.",
    metrics: &[MetricSpec {
        id: "street_slope",
        name: "Street Slope",
        unit: "% grade",
        pillar: Pillar::Mobility,
        role: Role::Extra,
        curve: ResponseCurve::Decay { free_zone: 2.0, scale: 4.0, power: 1.5 },
        weight: 0.06,
        limit: Some(LimitHint { start: 5.0, is_max: true }),
        about: "Average slope of nearby streets. Above 5% is hard work with a pram or on a bike, and above 8% too steep for most wheelchairs. Smoothed over about 200 m, so short steep bits are missed.",
        source: "Copernicus elevation model",
        plain: |v| match v {
            v if v < 1.5 => "flat".into(),
            v if v < 3.5 => "gently sloping".into(),
            v if v < 6.0 => "hilly".into(),
            _ => "steep".into(),
        },
    }],
    compute,
};

const SQUARE_M: f64 = 200.0;

fn square(p: LatLon) -> (i32, i32) {
    ((p.lat * 111_195.0 / SQUARE_M).floor() as i32, (p.lon * 87_800.0 / SQUARE_M).floor() as i32)
}

fn compute(inputs: &Inputs) -> Result<Vec<Values>> {
    let terrain = inputs.terrain()?;
    let streets = inputs.streets;
    // Climb and length of the streets in each square.
    let mut squares: HashMap<(i32, i32), (f32, f32)> = HashMap::new();
    for e in streets.edges().iter().filter(|e| e.flags & WALK != 0) {
        let (a, b) = (streets.coord(e.a), streets.coord(e.b));
        let climb = (terrain.ground(a) - terrain.ground(b)).abs();
        if climb.is_finite() {
            let s = squares.entry(square(LatLon::new((a.lat + b.lat) / 2.0, (a.lon + b.lon) / 2.0))).or_default();
            *s = (s.0 + climb, s.1 + e.metres);
        }
    }
    Ok(vec![inputs.measure("street_slope", "2011-2015 survey", |s| {
        let (y, x) = square(s.at);
        let around = (y - 1..=y + 1).flat_map(|y| (x - 1..=x + 1).map(move |x| (y, x))).filter_map(|k| squares.get(&k));
        let (climb, length) = around.fold((0.0, 0.0), |a, s| (a.0 + s.0, a.1 + s.1));
        if length > 0.0 { 100.0 * climb / length } else { f32::NAN }
    })])
}
