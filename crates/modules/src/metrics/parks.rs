//! A real park within a short walk.

use crate::inputs::{Inputs, walk_m, walk_words};
use crate::sources::greens::gates;
use crate::{Module, Values};
use anyhow::Result;
use livability_engine::metrics::{LimitHint, MetricSpec, Pillar, Role};
use livability_engine::scoring::ResponseCurve;

pub static MODULE: Module = Module {
    id: "parks",
    name: "Parks on foot",
    about: "Street walk to the edge of the nearest park big enough to spend time in.",
    metrics: &[MetricSpec {
        id: "park_walk",
        name: "Walk to a Park",
        unit: "m",
        pillar: Pillar::Environment,
        role: Role::Extra,
        curve: ResponseCurve::Decay { free_zone: 300.0, scale: 700.0, power: 1.4 },
        weight: 0.10,
        limit: Some(LimitHint { start: 800.0, is_max: true }),
        about: "Nearest public park or reserve of at least 1.5 hectares; 400 m is the usual target. Golf courses and school ovals are left out. Says nothing about how well kept it is.",
        source: "OpenStreetMap",
        plain: |m| format!("the nearest good-sized park is {}", walk_words(m)),
    }],
    compute,
};

fn compute(inputs: &Inputs) -> Result<Vec<Values>> {
    let field = inputs.streets.walk_field(gates(inputs, inputs.places()?, 1.5));
    Ok(vec![inputs.measure("park_walk", "this month", |s| walk_m(&field, s))])
}
