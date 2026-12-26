//! Recorded crime by suburb, against people and against property.

use crate::sources::names;
use crate::inputs::{Inputs, median};
use crate::{Module, Values};
use anyhow::{Context, Result, ensure};
use calamine::{Data, DataRef, Xlsx, open_workbook_from_rs};
use livability_engine::metrics::{LimitHint, MetricSpec, Pillar, Role};
use livability_engine::scoring::{FactorMetric, ResponseCurve};
use std::collections::HashMap;
use std::io::Cursor;

const URL: &str = "https://files.crimestatistics.vic.gov.au/2026-12/Data_Tables_LGA_Criminal_Incidents_Year_Ending_September_2026.xlsx";
const SOURCE: &str = "Crime Statistics Agency Victoria";
/// Rates for places with fewer residents than this say more about visitors.
const MIN_RESIDENTS: f32 = 500.0;

pub static MODULE: Module = Module {
    id: "crime",
    name: "Real crime rates",
    about: "Incidents recorded by police in the past year per 100,000 residents, replacing the built-in guesses.",
    metrics: &[
        MetricSpec {
            id: "crime_all",
            name: "Recorded Crime",
            unit: "/100k",
            pillar: Pillar::Safety,
            role: Role::Supplies(FactorMetric::CrimeSafety),
            curve: ResponseCurve::Decay { free_zone: 2_500.0, scale: 9_000.0, power: 1.1 },
            weight: 0.12,
            limit: Some(LimitHint { start: 10_000.0, is_max: true }),
            about: "All recorded incidents per resident. Places with many visitors, such as the CBD and big shopping centres, look worse than they are for residents; unreported crime is missing.",
            source: SOURCE,
            plain: |v| format!("one recorded incident a year for every {:.0} residents", 100_000.0 / v.max(1.0)),
        },
        MetricSpec {
            id: "crime_person",
            name: "Crime Against People",
            unit: "/100k",
            pillar: Pillar::Safety,
            role: Role::Extra,
            curve: ResponseCurve::Decay { free_zone: 400.0, scale: 1_400.0, power: 1.1 },
            weight: 0.12,
            limit: Some(LimitHint { start: 1_500.0, is_max: true }),
            about: "Assault, robbery, stalking and similar per resident. Much of it happens at home between people who know each other.",
            source: SOURCE,
            plain: |v| format!("one assault, robbery or threat a year for every {:.0} residents", 100_000.0 / v.max(1.0)),
        },
        MetricSpec {
            id: "crime_property",
            name: "Property Crime",
            unit: "/100k",
            pillar: Pillar::Safety,
            role: Role::Extra,
            curve: ResponseCurve::Decay { free_zone: 1_500.0, scale: 6_000.0, power: 1.1 },
            weight: 0.10,
            limit: Some(LimitHint { start: 7_000.0, is_max: true }),
            about: "Burglary, theft and damage per resident. Shop theft counts here, so suburbs with big centres stand out.",
            source: SOURCE,
            plain: |v| format!("one theft, burglary or damage report a year for every {:.0} residents", 100_000.0 / v.max(1.0)),
        },
    ],
    compute,
};

type Book<'a> = Xlsx<Cursor<&'a [u8]>>;

/// The year of the suburb figures that [`Inputs::people`] gives.
const PEOPLE_YEAR: &str = "2019";

/// Rows of a sheet as text: all, or only the latest year's, which come first. Returns that year.
fn read_rows(book: &mut Book, sheet: &str, all_years: bool, mut each: impl FnMut(&HashMap<String, usize>, &[String])) -> Result<String> {
    let mut cells = book.worksheet_cells_reader(sheet).with_context(|| format!("no sheet '{sheet}'"))?;
    let (mut columns, mut row, mut at): (HashMap<String, usize>, Vec<String>, u32) = Default::default();
    let mut year = String::new();
    let mut finish = |row: &mut Vec<String>| -> bool {
        if columns.is_empty() {
            columns = row.iter().enumerate().map(|(i, c)| (c.trim().to_owned(), i)).collect();
        } else if row.first().is_some_and(|y| !y.is_empty()) {
            if year.is_empty() {
                year.clone_from(&row[0]);
            }
            if row[0] != year && !all_years {
                return false;
            }
            each(&columns, row);
        }
        row.clear();
        true
    };
    while let Some(cell) = cells.next_cell()? {
        let (r, c) = cell.get_position();
        if r != at {
            if !finish(&mut row) {
                return Ok(year);
            }
            at = r;
        }
        row.resize(c as usize + 1, String::new());
        row[c as usize] = match cell.get_value() {
            DataRef::SharedString(s) => (*s).to_owned(),
            v => Data::from(v.clone()).to_string(),
        };
    }
    finish(&mut row);
    Ok(year)
}

/// How much each council has grown since [`PEOPLE_YEAR`].
fn growth_by_council(councils: &HashMap<String, [(f64, f64); 2]>) -> HashMap<&str, f32> {
    councils
        .iter()
        .filter(|(_, [then, now])| then.0 > 0.0 && then.1 > 0.0 && now.0 > 0.0 && now.1 > 0.0)
        .map(|(k, [then, now])| (k.as_str(), ((now.0 / now.1) / (then.0 / then.1)) as f32))
        .collect()
}

fn compute(inputs: &Inputs) -> Result<Vec<Values>> {
    let people = &inputs.people()?.by_suburb;
    let raw = inputs.fetch(URL, 90, "PK\u{3}\u{4}")?.bytes;
    let mut book: Book = open_workbook_from_rs(Cursor::new(raw.as_slice())).context("the crime table is not a workbook")?;

    // Councils' populations, implied by their counts and rates, bring the older suburb figures up to
    // date: `(then, now)`, each as the sum of counts and the sum of rates.
    let mut councils: HashMap<String, [(f64, f64); 2]> = HashMap::new();
    let mut latest = String::new();
    read_rows(&mut book, "Table 02", true, |col, row| {
        if latest.is_empty() {
            latest.clone_from(&row[0]);
        }
        let when = if row[0] == latest { 1 } else { 0 };
        if when == 0 && row[0] != PEOPLE_YEAR {
            return;
        }
        let get = |name: &str| col.get(name).and_then(|&i| row.get(i)).map_or("", String::as_str);
        if let (Ok(n), Ok(rate)) =
            (get("Incidents Recorded").parse::<f64>(), get("LGA Rate per 100,000 population").parse::<f64>())
        {
            let c = &mut councils.entry(names::key(get("Local Government Area"))).or_default()[when];
            *c = (c.0 + n, c.1 + rate);
        }
    })?;
    let index = names::index(inputs.suburbs);
    let mut counts = vec![[0.0f32; 3]; inputs.suburbs.len()];
    // Suburbs can lie in several councils; incidents tell in which most of it goes on.
    let mut shares: Vec<HashMap<String, f32>> = vec![HashMap::new(); inputs.suburbs.len()];
    let year = read_rows(&mut book, "Table 03", false, |col, row| {
        let get = |name: &str| col.get(name).and_then(|&i| row.get(i)).map_or("", String::as_str);
        let Some(&s) = index.get(&names::key(get("Suburb/Town Name"))) else { return };
        let Ok(n) = get("Incidents Recorded").parse::<f32>() else { return };
        *shares[s].entry(names::key(get("Local Government Area"))).or_default() += n;
        counts[s][0] += n;
        match get("Offence Division").chars().next() {
            Some('A') => counts[s][1] += n,
            Some('B') => counts[s][2] += n,
            _ => {}
        }
    })?;
    ensure!(counts.iter().any(|c| c[0] > 0.0), "no suburb in the crime table was recognised");
    let ratios = growth_by_council(&councils);
    ensure!(!ratios.is_empty(), "the crime table has no figures for {PEOPLE_YEAR}");
    let typical = median(ratios.values().copied().collect());
    let growth = |s: usize| {
        let main = shares[s].iter().max_by(|a, b| a.1.total_cmp(b.1).then_with(|| b.0.cmp(a.0)));
        main.and_then(|m| ratios.get(m.0.as_str())).copied().unwrap_or(typical)
    };
    let rates = |k: usize| -> Vec<f32> {
        counts
            .iter()
            .zip(people)
            .enumerate()
            .map(|(s, (c, p))| {
                let residents = p * growth(s);
                if residents < MIN_RESIDENTS || c[0] == 0.0 { f32::NAN } else { c[k] * 100_000.0 / residents }
            })
            .collect()
    };
    let column = |id, k| Values { id, vintage: format!("year to Sep {year}"), suburbs: rates(k), buildings: Vec::new(), remarks: Vec::new() };
    Ok(vec![column("crime_all", 0), column("crime_person", 1), column("crime_property", 2)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn growth_comes_from_the_councils_own_populations() {
        // 1,000 incidents at 1,000 per 100,000 are 100,000 people; later 150,000, whatever the crime.
        let table = HashMap::from([
            ("melton".to_owned(), [(1_000.0, 1_000.0), (3_000.0, 2_000.0)]),
            ("new".to_owned(), [(0.0, 0.0), (10.0, 10.0)]),
        ]);
        let growth = growth_by_council(&table);
        assert_eq!(growth.len(), 1, "a council without older figures has no ratio");
        assert!((growth["melton"] - 1.5).abs() < 1e-6);
    }
}
