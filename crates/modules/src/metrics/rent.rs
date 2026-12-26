//! What new tenants really pay, from bonds lodged with the state.

use crate::sources::names;
use crate::{Module, Values, inputs::Inputs};
use anyhow::{Context, Result, ensure};
use calamine::{Data, Reader, Xlsx, open_workbook_from_rs};
use livability_engine::geo::haversine_km;
use livability_engine::metrics::{LimitHint, MetricSpec, Pillar, Role};
use livability_engine::scoring::{FactorMetric, ResponseCurve};
use std::io::Cursor;

const URL: &str = "https://www.dffh.vic.gov.au/moving-annual-median-rent-suburb-and-town-june-quarter-2026";
const SOURCE: &str = "Homes Victoria rental report";

pub static MODULE: Module = Module {
    id: "rent",
    name: "Real rents",
    about: "Median weekly rent of new leases over the past year, replacing the built-in guesses.",
    metrics: &[
        MetricSpec {
            id: "rent_2br_flat",
            name: "Rent, 2-Bedroom Flat",
            unit: "$/wk",
            pillar: Pillar::Housing,
            role: Role::Supplies(FactorMetric::MedianRent2Br),
            curve: ResponseCurve::LinearClamped { min: 420.0, max: 850.0, invert: true },
            weight: 0.14,
            limit: Some(LimitHint { start: 650.0, is_max: true }),
            about: "Median rent of 2-bedroom flats let in the past year. Neighbouring suburbs are often reported together, and a suburb the report does not name shows the figure of the nearest one within 4 km that it does, marked as such. Nothing says how good the flats are.",
            source: SOURCE,
            plain: |v| format!("half of new 2-bedroom flats cost less than ${v:.0} a week"),
        },
        MetricSpec {
            id: "rent_3br_house",
            name: "Rent, 3-Bedroom House",
            unit: "$/wk",
            pillar: Pillar::Housing,
            role: Role::Extra,
            curve: ResponseCurve::LinearClamped { min: 480.0, max: 1_200.0, invert: true },
            weight: 0.14,
            limit: Some(LimitHint { start: 800.0, is_max: true }),
            about: "Median rent of 3-bedroom houses let in the past year. A suburb the report does not name shows the figure of the nearest one within 4 km that it does, marked as such.",
            source: SOURCE,
            plain: |v| format!("half of new 3-bedroom houses cost less than ${v:.0} a week"),
        },
    ],
    compute,
};

/// Latest quarter's label and `(area, median)` rows of one sheet.
fn read_sheet(book: &mut Xlsx<Cursor<&[u8]>>, name: &str) -> Result<(String, Vec<(String, f32)>)> {
    let sheet = book.worksheet_range(name).with_context(|| format!("no sheet '{name}'"))?;
    let rows: Vec<&[Data]> = sheet.rows().collect();
    let header = rows.iter().position(|r| r.iter().any(|c| c.to_string() == "Median")).context("no 'Median' heading")?;
    ensure!(header > 0, "no quarters above the headings");
    let last = rows[header].iter().rposition(|c| c.to_string() == "Median").context("no 'Median' heading")?;
    let quarter = rows[header - 1][..=last].iter().rev().map(ToString::to_string).find(|s| !s.is_empty()).unwrap_or_default();
    let list = rows[header + 1..]
        .iter()
        .filter_map(|r| {
            // The region's name sits in the first column, once; the area's in the second.
            let area = r.get(1)?.to_string();
            let rent: f32 = r.get(last)?.to_string().replace(['$', ','], "").trim().parse().ok()?;
            (!area.contains("Total") && rent > 0.0).then_some((area, rent))
        })
        .collect();
    Ok((quarter, list))
}

/// Some rows cover several suburbs: `Albert Park-Middle Park-West St Kilda`.
fn suburbs_in(area: &str) -> impl Iterator<Item = String> {
    area.split('-').map(names::key).filter(|k| !k.is_empty())
}

/// The report covers all of Melbourne in areas named after their main suburbs. The others belong
/// to an area next door, most likely in the same council.
fn fill_from_neighbours(rents: &mut [f32], inputs: &Inputs) -> Vec<(u32, String)> {
    const REACH_KM: f64 = 4.0;
    /// Being in another council counts as this much further away.
    const OTHER_COUNCIL_KM: f64 = 1.5;
    let list = &inputs.suburbs.suburbs;
    let known: Vec<usize> = (0..rents.len()).filter(|&i| rents[i].is_finite()).collect();
    let nearest = |i: usize| {
        let gap = |j: usize| {
            // Some suburbs have no council on record, which says nothing either way.
            let (a, b) = (&list[i].lga, &list[j].lga);
            let extra = if a.is_empty() || b.is_empty() || a == b { 0.0 } else { OTHER_COUNCIL_KM };
            haversine_km(list[i].centroid, list[j].centroid) + extra
        };
        let best = known.iter().map(|&j| (gap(j), j)).min_by(|a, b| a.0.total_cmp(&b.0));
        best.filter(|b| b.0 <= REACH_KM).map(|b| b.1)
    };
    let borrowed: Vec<(usize, usize)> =
        (0..rents.len()).filter(|&i| !rents[i].is_finite()).filter_map(|i| Some((i, nearest(i)?))).collect();
    borrowed
        .into_iter()
        .map(|(i, from)| {
            rents[i] = rents[from];
            (i as u32, format!("figure for {}", list[from].name))
        })
        .collect()
}

fn compute(inputs: &Inputs) -> Result<Vec<Values>> {
    let raw = inputs.fetch(URL, 90, "PK\u{3}\u{4}")?.bytes;
    let mut book: Xlsx<_> = open_workbook_from_rs(Cursor::new(raw.as_slice())).context("the rent table is not a workbook")?;
    let index = names::index(inputs.suburbs);
    [("rent_2br_flat", "2 bedroom flat"), ("rent_3br_house", "3 bedroom house")]
        .into_iter()
        .map(|(id, sheet)| {
            let (vintage, rows) = read_sheet(&mut book, sheet)?;
            let mut suburbs = vec![f32::NAN; inputs.suburbs.len()];
            for (area, rent) in rows {
                for i in suburbs_in(&area).filter_map(|k| index.get(&k).copied()) {
                    suburbs[i] = rent;
                }
            }
            let remarks = fill_from_neighbours(&mut suburbs, inputs);
            Ok(Values { id, vintage, suburbs, buildings: Vec::new(), remarks })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combined_rows_name_each_suburb() {
        let keys: Vec<String> = suburbs_in("Albert Park-Middle Park-West St Kilda").collect();
        assert_eq!(keys, ["Albert Park", "Middle Park", "St Kilda West"].map(names::key));
    }
}
