//! Checks the figures of a real, synced region against what is known about Melbourne.
//!
//! Needs data, so it only runs when pointed at some:
//!   LIVABILITY_DATA=~/.local/share/livability_map cargo test --release -p livability-modules --test real_region -- --ignored
//! Without `--ignored` they are listed as ignored. A figure whose module was removed or not synced is
//! skipped with a message.

use livability_engine::buildings::{BuildingLayer, MAX_BUILDINGS};
use livability_engine::metrics::{MetricColumn, MetricStore};
use livability_engine::scoring::ScoringProfile;
use livability_engine::storage::{AppPaths, init_region_db};
use livability_engine::suburbs::SuburbLayer;
use livability_modules::{load_metrics, specs};
use std::path::Path;
use std::sync::OnceLock;

struct Region {
    suburbs: SuburbLayer,
    buildings: BuildingLayer,
    metrics: MetricStore,
}

fn region() -> &'static Region {
    static REGION: OnceLock<Region> = OnceLock::new();
    REGION
        .get_or_init(|| {
            let dir = std::env::var_os("LIVABILITY_DATA").expect("LIVABILITY_DATA names the data folder");
            let db = AppPaths::at(Path::new(&dir)).region_db("melbourne");
            assert!(db.exists(), "{} does not exist", db.display());
            let conn = init_region_db(&db).unwrap();
            let suburbs = SuburbLayer::load_from_db(&conn).unwrap();
            let buildings = BuildingLayer::load_from_db(&conn, &suburbs, None, MAX_BUILDINGS).unwrap();
            let metrics = load_metrics(&conn, &buildings, suburbs.len());
            Region { suburbs, buildings, metrics }
        })
}

impl Region {
    fn at(&self, column: &MetricColumn, name: &str) -> f32 {
        let i = self.suburbs.suburbs.iter().position(|s| s.name == name).unwrap_or_else(|| panic!("no suburb {name}"));
        column.at_suburb(i).unwrap_or(f32::NAN)
    }
}

/// Run a check on one figure, if it is there.
fn with(id: &str, check: impl Fn(&Region, &MetricColumn)) {
    let r = region();
    match r.metrics.get(id) {
        Some(c) => check(r, c),
        None => eprintln!("skipped: no figures for {id}"),
    }
}

#[test]
#[ignore = "needs a synced region"]
fn figures_cover_the_map_and_vary() {
    let r = region();
    for c in r.metrics.columns() {
        let known: Vec<f32> = c.suburbs.iter().copied().filter(|v| v.is_finite()).collect();
        let share = known.len() as f32 / c.suburbs.len() as f32;
        assert!(share > 0.6, "{} covers only {:.0}% of suburbs", c.spec.id, share * 100.0);
        let spread = known.iter().fold(f32::MIN, |a, &b| a.max(b)) - known.iter().fold(f32::MAX, |a, &b| a.min(b));
        assert!(spread > 0.0, "{} is the same everywhere", c.spec.id);
        if !c.buildings.is_empty() {
            let have = c.buildings.iter().filter(|v| v.is_finite()).count() as f32 / c.buildings.len() as f32;
            assert!(have > 0.9, "{} covers only {:.0}% of buildings", c.spec.id, have * 100.0);
        }
    }
    let missing: Vec<&str> = specs().map(|s| s.id).filter(|id| r.metrics.get(id).is_none()).collect();
    eprintln!("not in this region: {missing:?}");
}

#[test]
#[ignore = "needs a synced region"]
fn curves_tell_suburbs_apart() {
    let r = region();
    for c in r.metrics.columns().iter().filter(|c| c.spec.unit != "zone") {
        let mut marks: Vec<f32> = c.suburbs.iter().filter(|v| v.is_finite()).map(|&v| c.spec.utility(v)).collect();
        marks.sort_by(f32::total_cmp);
        let at = |q: f32| marks[(q * (marks.len() - 1) as f32) as usize];
        assert!(at(0.9) - at(0.1) > 0.15, "{}: eight in ten marks lie between {} and {}", c.spec.id, at(0.1), at(0.9));
    }
}

#[test]
#[ignore = "needs a synced region"]
fn plain_words_exist_for_every_value() {
    let r = region();
    for c in r.metrics.columns() {
        for &v in c.suburbs.iter().filter(|v| v.is_finite()) {
            let words = (c.spec.plain)(v);
            assert!(!words.is_empty() && !words.contains("NaN") && !words.contains("inf"), "{} at {v}: '{words}'", c.spec.id);
        }
    }
}

#[test]
#[ignore = "needs a synced region"]
fn rents_and_costs_are_in_order() {
    with("rent_2br_flat", |r, c| {
        assert!(r.at(c, "Dandenong") < r.at(c, "Fitzroy"));
        assert!(c.suburbs.iter().filter(|v| v.is_finite()).all(|v| (250.0..1_500.0).contains(v)));
    });
}

#[test]
#[ignore = "needs a synced region"]
fn transport_is_best_in_the_middle() {
    with("ptal", |r, c| assert!(r.at(c, "Melbourne CBD") > 3.0 * r.at(c, "Rowville")));
    with("station_walk", |r, c| assert!(r.at(c, "Rowville") > r.at(c, "Footscray")));
    with("night_wait", |r, c| assert!(r.at(c, "Melbourne CBD") <= r.at(c, "Rowville")));
}

#[test]
#[ignore = "needs a synced region"]
fn quiet_hilly_and_green_where_they_should_be() {
    with("noise_all", |r, c| assert!(r.at(c, "Melbourne CBD") > r.at(c, "Eltham") + 3.0));
    with("street_slope", |r, c| assert!(r.at(c, "Eltham") > 2.0 * r.at(c, "Altona")));
    with("tree_canopy", |r, c| assert!(r.at(c, "Eltham") > r.at(c, "Altona") + 5.0));
    with("eating_out", |r, c| assert!(r.at(c, "Fitzroy") > 5.0 * r.at(c, "Rowville").max(1.0)));
    with("daily_needs", |r, c| assert!(r.at(c, "Fitzroy") > r.at(c, "Rowville")));
}

#[test]
#[ignore = "needs a synced region"]
fn stored_figures_match_the_stored_buildings() {
    let r = region();
    for c in r.metrics.columns() {
        assert_eq!(c.suburbs.len(), r.suburbs.len(), "{}", c.spec.id);
        assert!(c.buildings.is_empty() || c.buildings.len() == r.buildings.len(), "{}", c.spec.id);
    }
}

/// Places that lookout guides recommend for their view of the skyline, by street and suburb.
#[test]
#[ignore = "needs a synced region"]
fn streets_known_for_their_view_have_one() {
    with("outlook", |r, c| {
        let mut all: Vec<f32> = c.buildings.iter().copied().filter(|v| v.is_finite()).collect();
        all.sort_by(f32::total_cmp);
        for (street, suburb) in [("Wills Street", "Kew"), ("Ruckers Hill", "Northcote"), ("High Street", "Northcote")] {
            let mut here: Vec<f32> = r
                .buildings
                .buildings
                .iter()
                .zip(&c.buildings)
                .filter(|(b, v)| b.suburb == suburb && b.address.contains(street) && v.is_finite())
                .map(|(_, v)| *v)
                .collect();
            if here.len() < 5 {
                eprintln!("skipped: {} addresses on {street}, {suburb}", here.len());
                continue;
            }
            here.sort_by(f32::total_cmp);
            let median = here[here.len() / 2];
            let rank = all.partition_point(|&v| v < median) as f32 / all.len() as f32;
            eprintln!("{street}, {suburb}: {median:.1}% over {} buildings, more than {:.0}% of the map", here.len(), rank * 100.0);
            assert!(rank > 0.5, "{street}, {suburb} should see further than most");
        }
    });
}

/// What a suburb shows should be what its buildings show.
#[test]
#[ignore = "needs a synced region"]
fn suburbs_agree_with_their_buildings() {
    let r = region();
    let mut homes = vec![Vec::new(); r.suburbs.len()];
    for (b, s) in r.buildings.parent_suburb_indices.iter().enumerate() {
        s.iter().for_each(|&s| homes[s].push(b));
    }
    for c in r.metrics.columns().iter().filter(|c| !c.buildings.is_empty()) {
        for (i, list) in homes.iter().enumerate() {
            let mut own: Vec<f32> = list.iter().filter_map(|&b| c.at_building(b)).collect();
            let Some(shown) = c.at_suburb(i).filter(|_| own.len() >= 100) else { continue };
            own.sort_by(f32::total_cmp);
            if c.spec.unit == "zone" {
                let mean = own.iter().sum::<f32>() / own.len() as f32;
                assert!((shown - mean).abs() < 0.02, "{} {}: {shown} vs {mean}", c.spec.id, r.suburbs.suburbs[i].name);
            } else {
                let at = |q: f32| own[(q * (own.len() - 1) as f32) as usize];
                assert!((at(0.3)..=at(0.7)).contains(&shown), "{} {}: {shown}", c.spec.id, r.suburbs.suburbs[i].name);
            }
        }
    }
}

/// Every ready-made profile must leave a choice, whichever modules are on.
#[test]
#[ignore = "needs a synced region"]
fn limits_of_ready_made_profiles_leave_a_choice() {
    let r = region();
    let none = MetricStore::default();
    for p in ScoringProfile::builtin_presets() {
        for f in p.factors.iter().filter(|f| f.enabled) {
            for metrics in [&r.metrics, &none] {
                let Some(c) = metrics.for_factor(f.metric) else { continue };
                let (min, max) = f.limits(Some(c));
                // Homes where they are known: the list of suburbs is long on far-out ones.
                let all = if c.buildings.is_empty() { &c.suburbs } else { &c.buildings };
                let known: Vec<f32> = all.iter().copied().filter(|v| v.is_finite()).collect();
                let out = known.iter().filter(|&&v| min.is_some_and(|m| v < m) || max.is_some_and(|m| v > m)).count();
                let share = out as f32 / known.len() as f32;
                eprintln!("{} / {}: {:.0}% ruled out by {min:?} {max:?}", p.name, f.name, share * 100.0);
                assert!(share < 0.8, "{} / {} rules out {:.0}% of places", p.name, f.name, share * 100.0);
            }
        }
    }
}
