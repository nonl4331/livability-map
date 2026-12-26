//! Stops a wheelchair or pram can board from.

use crate::inputs::{FAR_M, Inputs, walk_m, walk_words};
use crate::{Module, Values};
use anyhow::{Result, ensure};
use livability_engine::metrics::{LimitHint, MetricSpec, Pillar, Role};
use livability_engine::routing::TransitMode;
use livability_engine::scoring::ResponseCurve;

pub static MODULE: Module = Module {
    id: "step_free",
    name: "Step-free transport",
    about: "Distance to the nearest station or tram stop with level access, for wheelchairs and prams.",
    metrics: &[MetricSpec {
        id: "step_free_walk",
        name: "Walk to a Step-Free Stop",
        unit: "m",
        pillar: Pillar::Mobility,
        role: Role::Extra,
        curve: ResponseCurve::Decay { free_zone: 250.0, scale: 700.0, power: 1.3 },
        weight: 0.12,
        limit: Some(LimitHint { start: 800.0, is_max: true }),
        about: "Street walk to the nearest train station or tram stop marked as accessible in the timetable. Most bus stops are not marked either way and are left out; the footpath there is not checked.",
        source: "PTV timetable",
        plain: |m| if m >= FAR_M { "no accessible station or tram stop in reach".into() } else { format!("an accessible station or tram stop is {}", walk_words(m)) },
    }],
    compute,
};

fn compute(inputs: &Inputs) -> Result<Vec<Values>> {
    let stops = inputs.network.stops.iter().filter(|s| s.step_free == Some(true));
    let stops: Vec<_> = stops.map(|s| (s.coord, if s.mode == TransitMode::Train { 80.0 } else { 0.0 })).collect();
    ensure!(!stops.is_empty(), "the stored timetable does not say which stops are accessible yet; sync again");
    let field = inputs.walks_to(stops);
    Ok(vec![inputs.measure("step_free_walk", "current timetable", |s| walk_m(&field, s))])
}
