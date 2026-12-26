//! Street life: cafés, restaurants, pubs and bars close by.

use crate::{Module, Values, inputs::Inputs};
use anyhow::Result;
use livability_engine::geo::LatLon;
use livability_engine::metrics::{LimitHint, MetricSpec, Pillar, Role};
use livability_engine::scoring::ResponseCurve;
use livability_ingest::places::PlaceKind;
use std::collections::HashMap;

pub static MODULE: Module = Module {
    id: "eating_out",
    name: "Eating and drinking out",
    about: "Counts places to eat or drink nearby, for people who want life on the street.",
    metrics: &[MetricSpec {
        id: "eating_out",
        name: "Places to Eat & Drink",
        unit: "nearby",
        pillar: Pillar::DailyLife,
        role: Role::Extra,
        curve: ResponseCurve::LinearClamped { min: 0.0, max: 60.0, invert: false },
        weight: 0.08,
        limit: Some(LimitHint { start: 10.0, is_max: false }),
        about: "Cafés, restaurants, takeaways, pubs and bars within 500 m in a straight line. More is better here; noise from late venues is counted under noise.",
        source: "OpenStreetMap",
        plain: |v| format!("{v:.0} places to eat or drink within 500 m"),
    }],
    compute,
};

const REACH_M: f64 = 500.0;

fn square(p: LatLon) -> (i32, i32) {
    ((p.lat * 111_195.0 / REACH_M).floor() as i32, (p.lon * 87_800.0 / REACH_M).floor() as i32)
}

fn compute(inputs: &Inputs) -> Result<Vec<Values>> {
    let mut squares: HashMap<(i32, i32), Vec<LatLon>> = HashMap::new();
    for p in &inputs.places()?.places {
        if matches!(p.kind, PlaceKind::Cafe | PlaceKind::Restaurant | PlaceKind::LateVenue) {
            squares.entry(square(p.at)).or_default().push(p.at);
        }
    }
    Ok(vec![inputs.measure("eating_out", "this month", |s| {
        let (y, x) = square(s.at);
        let near = (y - 1..=y + 1).flat_map(|y| (x - 1..=x + 1).map(move |x| (y, x))).filter_map(|k| squares.get(&k));
        let close = |p: &&LatLon| ((p.lat - s.at.lat) * 111_195.0).hypot((p.lon - s.at.lon) * 87_800.0) <= REACH_M;
        near.flatten().filter(close).count() as f32
    })])
}
