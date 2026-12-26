//! Getting home after nine in the evening.

use crate::{Module, Values, inputs::Inputs};
use anyhow::{Result, ensure};
use livability_engine::metrics::{LimitHint, MetricSpec, Pillar, Role};
use livability_engine::scoring::ResponseCurve;
use livability_engine::timetable::WALK_M_PER_MIN;

/// Shown for places with nothing in reach, or nothing sooner.
const NONE_MIN: f32 = 60.0;

pub static MODULE: Module = Module {
    id: "night_service",
    name: "Evening transport",
    about: "Whether trains, trams or buses still run between 9 pm and midnight on a weekday.",
    metrics: &[MetricSpec {
        id: "night_wait",
        name: "Evening Transport",
        unit: "min",
        pillar: Pillar::Mobility,
        role: Role::Extra,
        curve: ResponseCurve::Decay { free_zone: 10.0, scale: 18.0, power: 1.4 },
        weight: 0.08,
        limit: Some(LimitHint { start: 25.0, is_max: true }),
        about: "Walk plus average wait for the best service near the door between 9 pm and midnight on a weekday. 60 minutes stands for an hour or more, or no service at all.",
        source: "PTV timetable",
        plain: |v| if v >= NONE_MIN { "an hour or more after 9 pm, if anything runs at all".into() } else { format!("about {v:.0} min of walking and waiting after 9 pm") },
    }],
    compute,
};

fn compute(inputs: &Inputs) -> Result<Vec<Values>> {
    let lines = &inputs.network.lines;
    ensure!(lines.iter().any(|l| l.night_gap_min.is_some()), "the stored timetable has no evening services yet; sync again");
    let reach = inputs.reach()?;
    Ok(vec![inputs.measure("night_wait", "current timetable", |s| {
        let waits = reach.at(s).into_iter().filter_map(|(l, m)| Some(m / WALK_M_PER_MIN + lines[l as usize].night_gap_min? / 2.0));
        waits.fold(NONE_MIN, f32::min)
    })])
}
