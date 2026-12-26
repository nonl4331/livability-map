//! Ready-made profiles for six kinds of household.

use super::Feature;
use livability_engine::metrics::MetricSpec;
use livability_engine::scoring::{AggregationMode, ScoringProfile};
use livability_modules::specs;

pub static FEATURE: Feature = Feature {
    id: "personas",
    name: "Household profiles",
    about: "Six starting points in the profile list: students, families, retirees, tight budgets, wheelchair users, and working from home.",
    presets: Some(presets),
    ..Feature::NONE
};

/// `(factor or metric id, weight, limit)`. Anything not listed is switched off, and anything whose
/// module has been removed is skipped. Limits are in the units of the module's figures.
type Choice = (&'static str, f32, Option<f32>);

fn persona(id: &str, name: &str, commute: f32, choices: &[Choice]) -> ScoringProfile {
    let mut p = ScoringProfile::melbourne_balanced();
    p.id = format!("persona_{id}");
    p.name = name.into();
    p.aggregation = AggregationMode::MazziottaPareto;
    p.landmark_relations.clear();
    for a in &mut p.anchors {
        a.weight = commute;
        a.enabled = commute > 0.0;
        a.max_minutes = None;
    }
    for f in &mut p.factors {
        f.enabled = false;
        (f.hard_min, f.hard_max) = (None, None);
    }
    for &(choice, weight, limit) in choices {
        let at = p.factors.iter().position(|f| f.id == choice).or_else(|| {
            let spec = specs().find(|s| s.id == choice)?;
            p.factors.push(spec.factor());
            Some(p.factors.len() - 1)
        });
        let Some(f) = at.map(|i| &mut p.factors[i]) else { continue };
        (f.enabled, f.weight) = (true, weight);
        let source = specs().find(|s| s.metric() == f.metric);
        if limit.is_some() && f.metric.is_estimate() && source.is_none() {
            continue; // the built-in guesses are on another scale
        }
        f.limit_scale = source.filter(|s| limit.is_some() && s.unit != f.unit).map(MetricSpec::scale);
        let is_max = source.and_then(|s| s.limit).is_none_or(|l| l.is_max);
        *(if is_max { &mut f.hard_max } else { &mut f.hard_min }) = limit;
    }
    p
}

/// `(id, name, weight of the commute, choices)`.
const PERSONAS: [(&str, &str, f32, &[Choice]); 6] = [
    ("students", "Students & Young Workers", 0.24, &[
        ("rent_2br", 0.24, None), ("ptal", 0.14, None), ("night_wait", 0.12, None), ("eating_out", 0.14, None),
        ("calm_cycling", 0.10, None), ("supermarket", 0.06, None), ("crime_person", 0.06, None),
    ]),
    ("families", "Young Families", 0.12, &[
        ("rent_3br_house", 0.16, None), ("schools", 0.14, Some(2_000.0)), ("park_walk", 0.14, None),
        ("crime_safety", 0.12, None), ("quiet_noise", 0.12, None), ("tree_canopy", 0.10, None),
        ("street_crashes", 0.06, None), ("amenities", 0.08, None), ("secondary_walk", 0.06, None),
    ]),
    ("retirees", "Retirees", 0.0, &[
        ("quiet_noise", 0.18, None), ("amenities", 0.18, None), ("street_slope", 0.12, None),
        ("stop_walk", 0.12, None), ("crime_safety", 0.12, None), ("tree_canopy", 0.10, None),
        ("park_walk", 0.10, None), ("outlook", 0.08, None),
    ]),
    ("budget", "Tight Budget", 0.16, &[
        ("living_cost", 0.34, None), ("rent_2br", 0.16, None), ("ptal", 0.12, None), ("amenities", 0.12, None),
        ("crime_person", 0.10, None),
    ]),
    ("wheelchair", "Wheelchair & Pram", 0.12, &[
        ("step_free_walk", 0.26, Some(1_000.0)), ("street_slope", 0.20, None), ("supermarket", 0.14, None),
        ("amenities", 0.14, None), ("street_crashes", 0.08, None), ("park_walk", 0.06, None),
    ]),
    ("home_office", "Working from Home", 0.05, &[
        ("quiet_noise", 0.22, None), ("tree_canopy", 0.14, None), ("park_walk", 0.12, None),
        ("rent_3br_house", 0.14, None), ("outlook", 0.12, None), ("amenities", 0.14, None), ("station_walk", 0.08, None),
    ]),
];

fn presets() -> Vec<ScoringProfile> {
    PERSONAS.iter().map(|&(id, name, commute, choices)| persona(id, name, commute, choices)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_persona_has_its_own_id_and_priorities() {
        let list = presets();
        assert_eq!(list.len(), 6);
        for (i, p) in list.iter().enumerate() {
            assert!(!list[..i].iter().any(|q| q.id == p.id));
            let on: Vec<_> = p.factors.iter().filter(|f| f.enabled).collect();
            assert!(on.len() >= 3 && on.iter().all(|f| f.weight > 0.0), "{}", p.name);
            assert!(p.factors.iter().all(|f| f.enabled || (f.hard_max.is_none() && f.hard_min.is_none())));
        }
    }

    #[test]
    fn nothing_in_a_persona_is_misspelt() {
        let known: Vec<String> = ScoringProfile::melbourne_balanced().factors.into_iter().map(|f| f.id).collect();
        // With modules deleted, their figures are rightly unknown.
        if livability_modules::MODULES.len() < 19 {
            return;
        }
        for (id, _, _) in PERSONAS.iter().flat_map(|p| p.3) {
            assert!(known.iter().any(|k| k == id) || specs().any(|s| s.id == *id), "no factor is called {id}");
        }
    }

    #[test]
    fn unknown_choices_are_skipped() {
        let p = persona("x", "X", 0.1, &[("no_such_metric", 0.5, Some(1.0)), ("rent_2br", 0.2, None)]);
        assert_eq!(p.factors.iter().filter(|f| f.enabled).count(), 1);
    }
}
