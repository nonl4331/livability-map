//! Crashes that hurt people walking or riding.

use crate::{Module, Values, inputs::Inputs};
use anyhow::{Context, Result, ensure};
use livability_engine::geo::LatLon;
use livability_engine::metrics::{MetricSpec, Pillar, Role};
use livability_engine::scoring::ResponseCurve;
use std::collections::HashMap;

const URL: &str = "https://opendata.transport.vic.gov.au/dataset/bb77800e-1857-4edc-bf9e-e188437a1c8e/resource/5df1f373-0c90-48f5-80e1-7b2a35507134/download/victorian_road_crash_data.csv";
const YEARS: i32 = 5;
const REACH_M: f64 = 400.0;

pub static MODULE: Module = Module {
    id: "crashes",
    name: "Street safety",
    about: "Police-reported crashes near home that injured someone walking or cycling.",
    metrics: &[MetricSpec {
        id: "street_crashes",
        name: "Walking & Cycling Crashes",
        unit: "/yr",
        pillar: Pillar::Safety,
        role: Role::Extra,
        curve: ResponseCurve::Decay { free_zone: 0.2, scale: 2.5, power: 1.0 },
        weight: 0.08,
        limit: None,
        about: "Injury crashes involving a pedestrian or cyclist within 400 m, per year over five years. Busy shopping streets have more because more people walk there, not only because they are more dangerous.",
        source: "Victorian road crash data",
        plain: |v| if v < 0.1 { "no one hurt nearby in five years".into() } else { format!("someone walking or riding hurt nearby {v:.1} times a year") },
    }],
    compute,
};

fn square(p: LatLon) -> (i32, i32) {
    ((p.lat * 111_195.0 / REACH_M).floor() as i32, (p.lon * 87_800.0 / REACH_M).floor() as i32)
}

/// Positions of the wanted crashes in the last [`YEARS`] complete years, and the last of those.
fn read(csv: &[u8]) -> Result<(Vec<LatLon>, i32)> {
    let mut reader = csv::Reader::from_reader(csv);
    let headers = reader.headers()?.clone();
    let col = |n: &str| headers.iter().position(|h| h == n).with_context(|| format!("no column {n}"));
    let [date, lat, lon, walk, ride] =
        [col("ACCIDENT_DATE")?, col("LATITUDE")?, col("LONGITUDE")?, col("PEDESTRIAN")?, col("BICYCLIST")?];
    let (mut found, mut latest) = (Vec::new(), String::new());
    let mut row = csv::ByteRecord::new();
    while reader.read_byte_record(&mut row)? {
        let text = |i: usize| row.get(i).and_then(|b| std::str::from_utf8(b).ok()).unwrap_or("").trim();
        if text(date) > latest.as_str() {
            latest = text(date).to_owned();
        }
        let hurt = |i: usize| text(i).parse::<u32>().is_ok_and(|n| n > 0);
        if let (true, Ok(lat), Ok(lon), Some(Ok(year))) =
            (hurt(walk) || hurt(ride), text(lat).parse(), text(lon).parse(), text(date).get(..4).map(str::parse::<i32>))
        {
            found.push((LatLon::new(lat, lon), year));
        }
    }
    let year: i32 = latest.get(..4).and_then(|y| y.parse().ok()).context("no dates in the crash data")?;
    // The newest year counts once its reports reach December.
    let last = if latest.get(5..7) == Some("12") { year } else { year - 1 };
    Ok((found.into_iter().filter(|(_, y)| (last - YEARS + 1..=last).contains(y)).map(|f| f.0).collect(), last))
}

fn compute(inputs: &Inputs) -> Result<Vec<Values>> {
    let (crashes, last) = read(&inputs.fetch(URL, 120, "ACCIDENT_DATE")?.bytes)?;
    ensure!(!crashes.is_empty(), "no crashes in the file");
    let mut squares: HashMap<(i32, i32), Vec<LatLon>> = HashMap::new();
    crashes.into_iter().for_each(|p| squares.entry(square(p)).or_default().push(p));
    Ok(vec![inputs.measure("street_crashes", format!("{} to {last}", last - YEARS + 1), |s| {
        let (y, x) = square(s.at);
        let near = (y - 1..=y + 1).flat_map(|y| (x - 1..=x + 1).map(move |x| (y, x))).filter_map(|k| squares.get(&k));
        let close = |p: &&LatLon| ((p.lat - s.at.lat) * 111_195.0).hypot((p.lon - s.at.lon) * 87_800.0) <= REACH_M;
        near.flatten().filter(close).count() as f32 / YEARS as f32
    })])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_only_people_on_foot_or_bike_in_complete_years() {
        let head = "ACCIDENT_DATE,LATITUDE,LONGITUDE,PEDESTRIAN,BICYCLIST\n";
        let rows = "2025-05-01,-37.8,145.0,1,0\n2025-06-01,-37.8,145.0,0,0\n2021-02-01,-37.8,145.0,0,2\n\
                    2020-12-30,-37.8,145.0,1,0\n2026-01-20,-37.8,145.0,1,0\n2025-07-01,,,1,0\n";
        let (list, last) = read(format!("{head}{rows}").as_bytes()).unwrap();
        assert_eq!((list.len(), last), (2, 2025));
    }
}
