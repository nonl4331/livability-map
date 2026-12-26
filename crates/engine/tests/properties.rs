//! Things that must hold for any profile and any figures, tried on thousands of random ones.

use livability_engine::anchors::PersonalAnchor;
use livability_engine::buildings::{BuildingLayer, generate_melbourne_baseline_buildings};
use livability_engine::freshness::FreshnessStatus;
use livability_engine::geo::LatLon;
use livability_engine::metrics::{LimitHint, MetricColumn, MetricSpec, MetricStore, Pillar, Role};
use livability_engine::routing::TransitNetwork;
use livability_engine::scoring::{
    AggregationMode, AnchorRoutingCache, FactorMetric, Place, ResponseCurve, ScoreInputs, ScoringProfile,
    evaluate_buildings, evaluate_suburbs, explain,
};
use livability_engine::suburbs::{SuburbLayer, build_melbourne_suburbs};
use livability_engine::user_store::{UserPolygon, UserPolygonRole, export_profile_json, import_profile_json};

struct Dice(u64);

impl Dice {
    fn next(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % 100_000) as f32 / 100_000.0
    }

    fn below(&mut self, n: usize) -> usize {
        ((self.next() * n as f32) as usize).min(n - 1)
    }
}

macro_rules! spec {
    ($id:literal, $role:expr, $curve:expr) => {
        MetricSpec {
            id: $id,
            name: $id,
            unit: "",
            pillar: Pillar::Senses,
            role: $role,
            curve: $curve,
            weight: 0.1,
            limit: Some(LimitHint { start: 50.0, is_max: true }),
            about: "",
            source: "",
            plain: |v| format!("{v}"),
        }
    };
}

static SPECS: [MetricSpec; 5] = [
    spec!("rising", Role::Extra, ResponseCurve::LinearClamped { min: 0.0, max: 100.0, invert: false }),
    spec!("falling", Role::Extra, ResponseCurve::LinearClamped { min: 0.0, max: 100.0, invert: true }),
    spec!("decay", Role::Extra, ResponseCurve::Decay { free_zone: 20.0, scale: 30.0, power: 1.5 }),
    spec!("crime", Role::Supplies(FactorMetric::CrimeSafety), ResponseCurve::LinearClamped { min: 0.0, max: 100.0, invert: true }),
    spec!("flood", Role::Flood, ResponseCurve::LinearClamped { min: 0.0, max: 1.0, invert: true }),
];

struct World {
    suburbs: SuburbLayer,
    buildings: BuildingLayer,
    transit: TransitNetwork,
}

impl World {
    fn new() -> Self {
        let suburbs = build_melbourne_suburbs();
        let transit = TransitNetwork::build_melbourne_default();
        let buildings = generate_melbourne_baseline_buildings(&suburbs, &transit);
        Self { suburbs, buildings, transit }
    }

    fn metrics(&self, dice: &mut Dice) -> MetricStore {
        let mut column = |spec: &'static MetricSpec, n: usize| -> Vec<f32> {
            let scale = if spec.id == "flood" { 1.0 } else { 120.0 };
            (0..n).map(|_| if dice.next() < 0.15 { f32::NAN } else { dice.next() * scale }).collect()
        };
        let mut columns = Vec::new();
        for spec in &SPECS {
            let (suburbs, buildings) = (column(spec, self.suburbs.len()), column(spec, self.buildings.len()));
            columns.push(MetricColumn { spec, vintage: String::new(), remarks: Vec::new(), suburbs, buildings });
        }
        MetricStore::new(columns)
    }

    fn inputs<'a>(&'a self, metrics: &'a MetricStore) -> ScoreInputs<'a> {
        ScoreInputs { suburbs: &self.suburbs, buildings: &self.buildings, transit: &self.transit, metrics, zones: &[] }
    }

    /// A bonus area and an area to avoid, each around a random suburb.
    fn zones(&self, dice: &mut Dice) -> Vec<UserPolygon> {
        [(UserPolygonRole::PreferredBonus, 12.0), (UserPolygonRole::AvoidExclude, 0.0)]
            .into_iter()
            .map(|(role, score_delta)| {
                let c = self.suburbs.suburbs[dice.below(self.suburbs.len())].centroid;
                let corner = |y: f64, x: f64| LatLon::new(c.lat + y * 0.02, c.lon + x * 0.02);
                UserPolygon {
                    id: String::new(),
                    region_id: String::new(),
                    name: "zone".into(),
                    role,
                    score_delta,
                    polygon: vec![corner(-1.0, -1.0), corner(-1.0, 1.0), corner(1.0, 1.0), corner(1.0, -1.0)],
                    notes: String::new(),
                }
            })
            .collect()
    }

    fn profile(&self, dice: &mut Dice) -> ScoringProfile {
        let mut p = ScoringProfile::melbourne_balanced();
        p.offer(&SPECS);
        p.aggregation = [
            AggregationMode::PowerMean { p: 0.0 },
            AggregationMode::PowerMean { p: -2.0 },
            AggregationMode::ArithmeticMean,
            AggregationMode::MazziottaPareto,
        ][dice.below(4)];
        for f in &mut p.factors {
            f.enabled = dice.next() < 0.6;
            f.weight = if dice.next() < 0.1 { 0.0 } else { dice.next() * 0.5 };
            f.hard_max = (dice.next() < 0.2).then(|| dice.next() * 100.0);
        }
        p.anchors.iter_mut().for_each(|a: &mut PersonalAnchor| a.enabled = dice.next() < 0.5);
        p
    }
}

#[test]
fn scores_stay_in_range_and_the_inspector_adds_up() {
    let (world, mut dice) = (World::new(), Dice(0x1234_5678_9ABC_DEF1));
    for round in 0..150 {
        let metrics = world.metrics(&mut dice);
        let inputs = world.inputs(&metrics);
        let profile = world.profile(&mut dice);
        let cache = AnchorRoutingCache::compute(&profile, &world.transit);
        let suburbs = evaluate_suburbs(&inputs, &profile, &cache);
        let buildings = evaluate_buildings(&inputs, &profile, &cache);
        assert!(suburbs.iter().chain(&buildings).all(|v| (0.0..=1.0).contains(&v.score)), "round {round}");
        for _ in 0..20 {
            let (place, visual) = if dice.next() < 0.5 {
                let i = dice.below(suburbs.len());
                (Place::Suburb(i), suburbs[i])
            } else {
                let i = dice.below(buildings.len());
                (Place::Building(i), buildings[i])
            };
            if visual.is_no_data() {
                continue;
            }
            let e = explain(&inputs, place, &profile, &cache);
            assert!((e.total_score_100 - visual.score * 100.0).abs() < 0.6, "round {round}: map and Inspector differ");
            let rows: Vec<_> = e.building_rows.iter().chain(&e.context_rows).collect();
            let share: f32 = rows.iter().map(|r| r.share).sum();
            let lost: f32 = rows.iter().map(|r| r.points_lost).sum();
            assert!(share.abs() < 1e-3 || (share - 1.0).abs() < 1e-3, "round {round}: shares add up to {share}");
            assert!(rows.iter().all(|r| r.points_lost >= -0.01), "round {round}: a row gives points back");
            if share > 0.5 {
                assert!((100.0 - lost - e.total_score_100).abs() < 0.6, "round {round}: {lost} lost of {}", e.total_score_100);
            }
            assert_eq!(visual.is_failed(), !e.failed_reasons.is_empty(), "round {round}: {:?}", e.failed_reasons);
        }
    }
}

/// With zones and Solo in play the Inspector still explains the profile's own score.
#[test]
fn zones_and_solo_do_not_break_the_explanation() {
    let (world, mut dice) = (World::new(), Dice(0x0BAD_CAFE_1234_5679));
    let mut touched = 0;
    for round in 0..100 {
        let metrics = world.metrics(&mut dice);
        let zones = world.zones(&mut dice);
        let inputs = ScoreInputs { zones: &zones, ..world.inputs(&metrics) };
        let mut profile = world.profile(&mut dice);
        let cache = AnchorRoutingCache::compute(&profile, &world.transit);
        let own = evaluate_suburbs(&inputs, &profile, &cache);
        profile.solo_factor = Some(dice.below(profile.factors.len()));
        for (i, visual) in own.iter().enumerate().filter(|v| !v.1.is_no_data()) {
            let e = explain(&inputs, Place::Suburb(i), &profile, &cache);
            assert!((e.total_score_100 - visual.score * 100.0).abs() < 0.6, "round {round}, suburb {i}");
            assert_eq!(visual.is_failed(), !e.failed_reasons.is_empty(), "round {round}: {:?}", e.failed_reasons);
            touched += usize::from(e.user_zone_note.is_some());
        }
    }
    assert!(touched > 100, "zones must matter");
}

#[test]
fn a_better_figure_never_lowers_a_score() {
    let (world, mut dice) = (World::new(), Dice(0xFEED_BEEF_CAFE_0001));
    let mut lifted = 0;
    for round in 0..120 {
        let mut metrics = world.metrics(&mut dice).columns().iter().map(|c| (**c).clone()).collect::<Vec<_>>();
        let mut profile = world.profile(&mut dice);
        // The Mazziotta-Pareto penalty for unevenness may outweigh a lone improvement, by design.
        if profile.aggregation == AggregationMode::MazziottaPareto {
            profile.aggregation = AggregationMode::ArithmeticMean;
        }
        let cache = AnchorRoutingCache::compute(&profile, &world.transit);
        let before = evaluate_suburbs(&world.inputs(&MetricStore::new(metrics.clone())), &profile, &cache);
        metrics[0].suburbs.iter_mut().for_each(|v| *v += 15.0);
        metrics[1].suburbs.iter_mut().for_each(|v| *v = (*v - 15.0).max(0.0));
        let after = evaluate_suburbs(&world.inputs(&MetricStore::new(metrics)), &profile, &cache);
        for (a, b) in before.iter().zip(&after) {
            assert!(b.score >= a.score - 1e-4, "round {round}: {} fell to {}", a.score, b.score);
            lifted += usize::from(b.score > a.score + 1e-3);
        }
    }
    assert!(lifted > 100, "the change must matter");
}

#[test]
fn every_curve_inverts() {
    let mut dice = Dice(77);
    for _ in 0..2_000 {
        let curve = match dice.below(3) {
            0 => ResponseCurve::Decay { free_zone: dice.next() * 500.0, scale: 1.0 + dice.next() * 900.0, power: 0.5 + dice.next() * 2.5 },
            k => {
                let min = dice.next() * 100.0;
                ResponseCurve::LinearClamped { min, max: min + 1.0 + dice.next() * 100.0, invert: k == 1 }
            }
        };
        let mark = 0.02 + 0.96 * dice.next();
        let back = curve.evaluate(curve.value_at(mark).unwrap());
        assert!((back - mark).abs() < 2e-3, "{curve:?}: {mark} came back as {back}");
    }
}

#[test]
fn profiles_survive_export_even_with_factors_nobody_knows() {
    let (world, mut dice) = (World::new(), Dice(9));
    for _ in 0..50 {
        let mut p = world.profile(&mut dice);
        p.factors.iter_mut().for_each(|f| f.freshness = FreshnessStatus::Fresh);
        let json = export_profile_json(&p, false).unwrap();
        let back = import_profile_json(&json).unwrap();
        let first = export_profile_json(&back, false).unwrap();
        // Importing may add factors introduced later, but only once.
        assert_eq!(export_profile_json(&import_profile_json(&first).unwrap(), false).unwrap(), first);
        assert!(p.factors.iter().all(|f| back.factors.iter().any(|g| g.id == f.id && g.weight == f.weight)));
        // On a computer without those modules, the rest still scores.
        let none = MetricStore::default();
        let cache = AnchorRoutingCache::compute(&back, &world.transit);
        assert_eq!(evaluate_suburbs(&world.inputs(&none), &back, &cache).len(), world.suburbs.len());
    }
}
