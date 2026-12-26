//! The "20-minute neighbourhood": how many everyday errands can be done on foot.

use crate::inputs::Inputs;
use crate::sources::errands::{count, destinations};
use crate::{Module, Values};
use anyhow::Result;
use livability_engine::metrics::{LimitHint, MetricSpec, Pillar, Role};
use livability_engine::scoring::{FactorMetric, ResponseCurve};

pub static MODULE: Module = Module {
    id: "daily_needs",
    name: "Local shops and services",
    about: "Counts which of ten everyday destinations are within a 10-minute walk, the idea behind Plan Melbourne's 20-minute neighbourhoods.",
    metrics: &[MetricSpec {
        id: "daily_needs",
        name: "Local Shops & Services",
        unit: "of 10",
        pillar: Pillar::DailyLife,
        role: Role::Supplies(FactorMetric::Amenities),
        curve: ResponseCurve::LinearClamped { min: 1.0, max: 9.5, invert: false },
        weight: 0.12,
        limit: Some(LimitHint { start: 5.0, is_max: false }),
        about: "What you can walk to: how many of ten kinds of places are close. They are groceries, café, restaurant, pharmacy, doctor, school, childcare, park, bank or library, and other shops, each counted in full within 800 m of street walking and fading out by 1.6 km. Says nothing about quality or opening hours. Overall Walkability is broader: it adds the street layout and how many people live around.",
        source: "OpenStreetMap",
        plain: |v| format!("about {v:.0} of 10 kinds of everyday places are within a 10 to 20-minute walk"),
    }],
    compute,
};

fn compute(inputs: &Inputs) -> Result<Vec<Values>> {
    let fields = destinations(inputs)?;
    Ok(vec![inputs.measure("daily_needs", "this month", |s| count(&fields, s))])
}
