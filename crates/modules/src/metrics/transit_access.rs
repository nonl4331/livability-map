//! Public Transport Accessibility Level: how many services are close, and how often they run.

use crate::sources::reach::catchment_m;
use crate::{Module, Values, inputs::Inputs};
use anyhow::{Result, ensure};
use livability_engine::metrics::{LimitHint, MetricSpec, Pillar, Role};
use livability_engine::routing::TransitMode;
use livability_engine::scoring::ResponseCurve;

pub static MODULE: Module = Module {
    id: "transit_access",
    name: "Public transport access (PTAL)",
    about: "London's standard measure of transport supply, applied to Melbourne's morning timetable. It needs no destination.",
    metrics: &[MetricSpec {
        id: "ptal",
        name: "Transport Supply (PTAL)",
        unit: "AI",
        pillar: Pillar::Mobility,
        role: Role::Extra,
        curve: ResponseCurve::LinearClamped { min: 0.0, max: 20.0, invert: false },
        weight: 0.12,
        limit: Some(LimitHint { start: 10.0, is_max: false }),
        about: "Adds up every line within a walk (640 m to buses and trams, 960 m to trains), counting closer and more frequent ones for more. Assumes published frequencies are kept and says nothing about where the lines go.",
        source: "PTV timetable",
        plain: |v| format!("transport access level {} of 6", band(v)),
    }],
    compute,
};

/// The published bands, from 1a (poor) to 6b (excellent).
pub fn band(index: f32) -> &'static str {
    const BANDS: [(f32, &str); 9] = [
        (0.01, "0"), (2.5, "1a"), (5.0, "1b"), (10.0, "2"), (15.0, "3"), (20.0, "4"), (25.0, "5"), (40.0, "6a"),
        (f32::INFINITY, "6b"),
    ];
    BANDS.iter().find(|(top, _)| index <= *top).map_or("6b", |b| b.1)
}

/// Accessibility index from `(mode, metres to the stop, minutes between services)`.
fn index(lines: impl Iterator<Item = (TransitMode, f32, f32)>) -> f32 {
    let mut best = [0.0f32; 3];
    let mut sum = [0.0f32; 3];
    for (mode, metres, gap) in lines {
        let slack = if mode == TransitMode::Train { 0.75 } else { 2.0 };
        let doorstep = 30.0 / (metres / 80.0 + gap / 2.0 + slack);
        let k = mode as usize;
        best[k] = best[k].max(doorstep);
        sum[k] += doorstep;
    }
    // The best line of each mode counts in full, the others half.
    best.iter().zip(sum).map(|(b, s)| b + 0.5 * (s - b)).sum()
}

fn compute(inputs: &Inputs) -> Result<Vec<Values>> {
    ensure!(inputs.network.has_timetable(), "it needs the published timetable");
    let reach = inputs.reach()?;
    let lines = &inputs.network.lines;
    Ok(vec![inputs.measure("ptal", "current timetable", |s| {
        index(reach.at(s).into_iter().filter_map(|(l, m)| {
            let line = &lines[l as usize];
            (m <= catchment_m(line.mode)).then_some((line.mode, m, line.peak_gap_min?))
        }))
    })])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worked_example_of_the_published_method() {
        // Tram 400 m away every 10 min: 5 + 5 + 2 = 12 min, so 2.5; a second one counts half.
        let tram = (TransitMode::Tram, 400.0, 10.0);
        assert!((index([tram].into_iter()) - 2.5).abs() < 1e-4);
        assert!((index([tram, tram].into_iter()) - 3.75).abs() < 1e-4);
        // Another mode's best line counts in full again.
        assert!((index([tram, (TransitMode::Bus, 400.0, 10.0)].into_iter()) - 5.0).abs() < 1e-4);
        assert_eq!(index(std::iter::empty()), 0.0);
    }

    #[test]
    fn bands_follow_the_published_table() {
        assert_eq!([0.0, 1.0, 9.0, 14.9, 24.0, 39.0, 41.0].map(band), ["0", "1a", "2", "3", "5", "6a", "6b"]);
    }
}
