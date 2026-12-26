//! Rent and getting around together: a cheap flat far out may need a second car.

use crate::inputs::{Inputs, median};
use crate::{Module, Values};
use anyhow::Result;
use livability_engine::metrics::{LimitHint, MetricSpec, Pillar, Role};
use livability_engine::scoring::ResponseCurve;

/// Assumed weekly costs in dollars: one weekly ticket, and one small car with everything included.
const TICKET: f32 = 55.0;
const CAR: f32 = 220.0;

pub static MODULE: Module = Module {
    id: "living_cost",
    name: "Rent plus transport",
    about: "Adds the likely cost of cars and tickets to the rent, which can undo the saving of a cheaper suburb.",
    metrics: &[MetricSpec {
        id: "living_cost",
        name: "Rent + Transport",
        unit: "$/wk",
        pillar: Pillar::Housing,
        role: Role::Extra,
        curve: ResponseCurve::LinearClamped { min: 600.0, max: 1_100.0, invert: true },
        weight: 0.12,
        limit: Some(LimitHint { start: 850.0, is_max: true }),
        about: "Median 2-bedroom flat rent plus transport for two adults. Assumes $55 a week per ticket and $220 per car, and from no car where transport and shops are excellent to two where both are poor. The car numbers are an assumption, not a survey.",
        source: "Rent and access figures above",
        plain: |v| format!("about ${v:.0} a week for a 2-bedroom flat and getting around"),
    }],
    compute,
};

/// Cars two adults are likely to need, from transport supply (AI) and local shops and services (of 10).
fn cars(ptal: f32, needs: f32) -> f32 {
    let ease = 0.6 * (ptal / 25.0).min(1.0) + 0.4 * (needs / 10.0).min(1.0);
    2.0 * (1.0 - ease)
}

fn weekly(rent: f32, ptal: f32, needs: f32) -> f32 {
    let cars = cars(ptal, needs);
    rent + cars * CAR + (2.0 - cars) * TICKET
}

fn compute(inputs: &Inputs) -> Result<Vec<Values>> {
    let (rent, ptal, needs) = (inputs.figures("rent_2br_flat")?, inputs.figures("ptal")?, inputs.figures("daily_needs")?);
    let suburb = |i: usize| weekly(rent.suburbs[i], ptal.suburbs[i], needs.suburbs[i]);
    let building = |i: usize| match inputs.buildings.parent_suburb_indices[i] {
        Some(s) => weekly(rent.suburbs[s], ptal.buildings[i], needs.buildings[i]),
        None => f32::NAN,
    };
    let buildings: Vec<f32> = (0..inputs.buildings.len()).map(building).collect();
    let (suburbs, mut remarks) = inputs.by_suburb(&buildings, median, suburb);
    remarks.extend(rent.remarks.iter().map(|(i, r)| (*i, format!("rent: {r}"))));
    Ok(vec![Values {
        id: "living_cost",
        vintage: rent.vintage.clone(),
        suburbs,
        buildings,
        remarks,
    }])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cheap_and_remote_can_cost_as_much_as_dear_and_central() {
        assert_eq!(weekly(600.0, 40.0, 10.0), 600.0 + 2.0 * TICKET);
        assert_eq!(weekly(450.0, 0.0, 0.0), 450.0 + 2.0 * CAR);
        assert!(weekly(450.0, 0.0, 0.0) > weekly(600.0, 40.0, 10.0));
    }
}
