//! How far you can see: rays over the terrain from the top floor.

use crate::{Module, Values, inputs::Inputs};
use anyhow::Result;
use livability_engine::metrics::{MetricSpec, Pillar, Role};
use livability_engine::scoring::ResponseCurve;

/// Compass directions tried, and what counts as a long view.
const DIRECTIONS: usize = 48;
const LONG_M: f32 = 1_000.0;

pub static MODULE: Module = Module {
    id: "outlook",
    name: "Views",
    about: "Looks out in 48 directions from the top floor over hills, roofs and treetops.",
    metrics: &[MetricSpec {
        id: "outlook",
        name: "Open Outlook",
        unit: "%",
        pillar: Pillar::Senses,
        role: Role::Extra,
        curve: ResponseCurve::LinearClamped { min: 0.0, max: 40.0, invert: false },
        weight: 0.08,
        limit: None,
        about: "Share of the compass in which land more than 1 km away can be seen from the top floor. Heights come in 30 m squares, so a single tree or the house across the road is missed, and many buildings' floors are guessed.",
        source: "Copernicus elevation model",
        plain: |v| match v {
            v if v < 5.0 => "looks onto its surroundings".into(),
            v if v < 25.0 => "glimpses of a longer view".into(),
            v if v < 50.0 => "a long view on one or two sides".into(),
            _ => "wide views most ways".into(),
        },
    }],
    compute,
};

fn compute(inputs: &Inputs) -> Result<Vec<Values>> {
    let terrain = inputs.terrain()?;
    Ok(vec![inputs.measure("outlook", "2011-2015 survey", |s| {
        // Somebody standing on the top floor.
        let eye = f32::from(s.storeys.max(1) - 1) * 3.0 + 1.6;
        if terrain.ground(s.at).is_nan() {
            return f32::NAN;
        }
        let far = terrain.sight_lines(s.at, eye, DIRECTIONS).into_iter().filter(|&m| m >= LONG_M).count();
        100.0 * far as f32 / DIRECTIONS as f32
    })])
}
