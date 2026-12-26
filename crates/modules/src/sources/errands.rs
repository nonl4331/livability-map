//! Ten everyday destinations and how close they are on foot.

use crate::inputs::{Inputs, Spot, walk_m};
use anyhow::Result;
use livability_engine::streets::Field;
use livability_ingest::places::PlaceKind::{self, *};

/// Ten minutes there, ten minutes back.
const NEAR_M: f32 = 800.0;

/// Walking times to the nearest of each everyday destination.
pub(crate) fn destinations(inputs: &Inputs) -> Result<Vec<Field>> {
    let all = inputs.places()?;
    const KINDS: [&[PlaceKind]; 9] = [
        &[Groceries], &[Cafe], &[Restaurant], &[Pharmacy], &[Doctor, Hospital], &[School], &[Childcare], &[Services], &[Shop],
    ];
    let mut out: Vec<Field> = KINDS
        .iter()
        .map(|kinds| inputs.walks_to(all.places.iter().filter(|p| kinds.contains(&p.kind)).map(|p| (p.at, 40.0))))
        .collect();
    out.push(inputs.streets.walk_field(super::greens::gates(inputs, all, 0.3)));
    Ok(out)
}

/// 0 to 10.
pub(crate) fn count(fields: &[Field], spot: &Spot) -> f32 {
    fields.iter().map(|f| (2.0 - walk_m(f, spot) / NEAR_M).clamp(0.0, 1.0)).sum()
}
