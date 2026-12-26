//! Walkability after the Australian Urban Observatory: connected streets, neighbours, and errands.

use crate::sources::errands::{count, destinations};
use crate::inputs::{Inputs, median};
use crate::{Module, Values};
use anyhow::Result;
use livability_engine::geo::LatLon;
use livability_engine::metrics::{MetricSpec, Pillar, Role};
use livability_engine::scoring::{FactorMetric, ResponseCurve};
use livability_engine::streets::WALK;
use std::collections::HashMap;

pub static MODULE: Module = Module {
    id: "walkability",
    name: "Walkability rank",
    about: "Ranks places by how connected the streets are, how many people live around, and how many errands are close.",
    metrics: &[MetricSpec {
        id: "walkability_rank",
        name: "Overall Walkability",
        unit: "pctile",
        pillar: Pillar::Mobility,
        role: Role::Supplies(FactorMetric::Walkability),
        curve: ResponseCurve::LinearClamped { min: 0.0, max: 100.0, invert: false },
        weight: 0.12,
        limit: None,
        about: "How well the whole area suits getting around on foot, as a rank among all buildings on the map: equal parts connected streets, residents per square kilometre, and the count behind Local Shops & Services. That one only says what is close by. A rank only compares; it does not say that a street is pleasant.",
        source: "OpenStreetMap, ABS",
        plain: |v| format!("more walkable than {v:.0} of 100 buildings on the map"),
    }],
    compute,
};

const SQUARE_M: f64 = 200.0;

fn square(p: LatLon) -> (i32, i32) {
    let per_deg = 111_195.0 / SQUARE_M;
    ((p.lat * per_deg).floor() as i32, (p.lon * per_deg * 0.79).floor() as i32)
}

fn spread(values: &[f32]) -> (f32, f32) {
    let known: Vec<f32> = values.iter().copied().filter(|v| v.is_finite()).collect();
    let n = known.len().max(1) as f32;
    let mean = known.iter().sum::<f32>() / n;
    (mean, (known.iter().map(|v| (v - mean).powi(2)).sum::<f32>() / n).sqrt().max(1e-6))
}

fn compute(inputs: &Inputs) -> Result<Vec<Values>> {
    // Corners where three or more walkable streets meet, over a square kilometre.
    let mut ways = vec![0u8; inputs.streets.nodes()];
    for e in inputs.streets.edges().iter().filter(|e| e.flags & WALK != 0) {
        for n in [e.a, e.b] {
            ways[n as usize] = ways[n as usize].saturating_add(1);
        }
    }
    let mut corners: HashMap<(i32, i32), f32> = HashMap::new();
    for n in (0..ways.len()).filter(|&n| ways[n] >= 3) {
        *corners.entry(square(inputs.streets.coord(n as u32))).or_default() += 1.0;
    }
    let junctions = |p: LatLon| -> f32 {
        let (y, x) = square(p);
        (y - 2..=y + 2).flat_map(|y| (x - 2..=x + 2).map(move |x| (y, x))).filter_map(|k| corners.get(&k)).sum()
    };
    let people = inputs.people()?;
    let fields = destinations(inputs)?;
    let parts = [
        inputs.measure("", "", |s| junctions(s.at).ln_1p()),
        inputs.measure("", "", |s| people.density(s.at).ln_1p()),
        inputs.measure("", "", |s| count(&fields, s)),
    ];
    let scale: Vec<(f32, f32)> = parts.iter().map(|p| spread(&p.buildings)).collect();
    let total = |pick: fn(&Values) -> &Vec<f32>, i: usize| -> f32 {
        parts.iter().zip(&scale).map(|(p, (mean, sd))| (pick(p)[i] - mean) / sd).sum()
    };
    let buildings: Vec<f32> = (0..inputs.buildings.len()).map(|i| total(|p| &p.buildings, i)).collect();
    let mut order: Vec<f32> = buildings.iter().copied().filter(|v| v.is_finite()).collect();
    order.sort_by(f32::total_cmp);
    let rank = |v: f32| {
        if v.is_finite() { 100.0 * order.partition_point(|&o| o < v) as f32 / order.len().max(1) as f32 } else { f32::NAN }
    };
    let ranks: Vec<f32> = buildings.iter().map(|&v| rank(v)).collect();
    let (suburbs, remarks) = inputs.by_suburb(&ranks, median, |i| rank(total(|p| &p.suburbs, i)));
    Ok(vec![Values {
        id: "walkability_rank",
        vintage: "this month".into(),
        suburbs,
        buildings: ranks,
        remarks,
    }])
}
