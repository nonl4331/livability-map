//! The walk to a train.

use crate::inputs::{FAR_M, Inputs, walk_m, walk_words};
use crate::{Module, Values};
use anyhow::{Result, ensure};
use livability_engine::metrics::{LimitHint, MetricSpec, Pillar, Role};
use livability_engine::routing::TransitMode;
use livability_engine::scoring::ResponseCurve;

pub static MODULE: Module = Module {
    id: "stations",
    name: "Train station on foot",
    about: "Street walk to the nearest station. Of all the transport figures, this one agrees best with what residents say.",
    metrics: &[MetricSpec {
        id: "station_walk",
        name: "Walk to a Train",
        unit: "m",
        pillar: Pillar::Mobility,
        role: Role::Extra,
        curve: ResponseCurve::Decay { free_zone: 500.0, scale: 1_400.0, power: 1.3 },
        weight: 0.10,
        limit: Some(LimitHint { start: 1_200.0, is_max: true }),
        about: "Street walk to the nearest metropolitan train station. Says nothing about how often trains stop there.",
        source: "PTV timetable",
        plain: |m| if m >= FAR_M { "no train station within 8 km".into() } else { format!("the nearest train station is {}", walk_words(m)) },
    }],
    compute,
};

fn compute(inputs: &Inputs) -> Result<Vec<Values>> {
    let stations: Vec<_> = inputs.network.stops.iter().filter(|s| s.mode == TransitMode::Train).map(|s| (s.coord, 80.0)).collect();
    ensure!(!stations.is_empty(), "no stations in the timetable");
    let field = inputs.walks_to(stations);
    Ok(vec![inputs.measure("station_walk", "current timetable", |s| walk_m(&field, s))])
}
