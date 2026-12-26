//! Optional measurements of suburbs and buildings, one file each under `metrics/`.
//!
//! To remove one for good, delete its file and its line in `metrics/mod.rs`.
//! Nothing else mentions it.

pub mod inputs;
pub mod metrics;
pub mod sources;

use anyhow::{Context, Result, ensure};
use inputs::Inputs;
use livability_engine::buildings::{BuildingLayer, MAX_BUILDINGS};
use crate::inputs::lock;
use livability_engine::metrics::{dataset_id, MetricColumn, MetricSpec, MetricStore, layout_stamp, save_shapes};
use livability_engine::region::RegionManifest;
use livability_engine::routing::TransitNetwork;
use livability_engine::storage::{AppPaths, init_region_db};
use livability_engine::suburbs::SuburbLayer;
use livability_ingest::melbourne::{SyncReport, sync_melbourne_region};
use livability_ingest::{PoliteClientConfig, PoliteHttpClient};
pub use metrics::MODULES;
use rusqlite::Connection;
use std::collections::BTreeSet;
use std::panic::{AssertUnwindSafe, catch_unwind};

/// One optional feature: some metrics, and how to work them out.
pub struct Module {
    pub id: &'static str,
    pub name: &'static str,
    /// What it adds, for the Features window.
    pub about: &'static str,
    pub metrics: &'static [MetricSpec],
    pub compute: fn(&Inputs) -> Result<Vec<Values>>,
}

/// By suburb.
pub type Remarks = Vec<(u32, String)>;

/// Numbers for one metric, in the order of the suburbs and buildings.
pub struct Values {
    pub id: &'static str,
    pub vintage: String,
    pub suburbs: Vec<f32>,
    /// Empty when the data says nothing finer than the suburb.
    pub buildings: Vec<f32>,
    /// What to know about the values of single suburbs.
    pub remarks: Remarks,
}

pub fn specs() -> impl Iterator<Item = &'static MetricSpec> {
    MODULES.iter().flat_map(|m| m.metrics)
}

/// Ids of the metrics belonging to switched-off modules.
pub fn metrics_of<'a>(modules: impl IntoIterator<Item = &'a str>) -> BTreeSet<&'static str> {
    let ids: Vec<&str> = modules.into_iter().collect();
    MODULES.iter().filter(|m| ids.contains(&m.id)).flat_map(|m| m.metrics).map(|s| s.id).collect()
}

pub fn load_metrics(conn: &Connection, buildings: &BuildingLayer, suburbs: usize) -> MetricStore {
    MetricStore::load(conn, specs(), buildings, suburbs)
}

/// Sync the base region, then everything the modules need.
pub fn sync_region(paths: &AppPaths, online: bool) -> Result<SyncReport> {
    let mut report = sync_melbourne_region(paths, online)?;
    match refresh(paths, online, None) {
        Ok(notes) => report.notes.extend(notes),
        Err(e) => report.notes.push(format!("Extra measurements skipped: {e:#}")),
    }
    Ok(report)
}

/// Work out the metrics of every module, or of `only` one. A module that fails, for want of a
/// download say, is reported and leaves the others alone.
pub fn refresh(paths: &AppPaths, online: bool, only: Option<&str>) -> Result<Vec<String>> {
    if let Some(id) = only {
        ensure!(MODULES.iter().any(|m| m.id == id), "there is no module called '{id}'");
    }
    let region = RegionManifest::melbourne_default()?.region.id;
    let conn = init_region_db(&paths.region_db(&region))?;
    let network = TransitNetwork::load_or_default(&conn);
    let suburbs = SuburbLayer::load_from_db(&conn)?;
    let mut buildings = BuildingLayer::load_from_db(&conn, &suburbs, None, MAX_BUILDINGS)?;
    buildings.link_streets(network.streets());
    let streets = network.streets().context("there is no street network yet, so nothing can be measured")?;
    let client = PoliteHttpClient::open(
        &paths.cache_index_db,
        &paths.cache_raw_dir,
        PoliteClientConfig { offline_mode: !online, timeout_secs: 600, max_retries: 1, ..Default::default() },
    )?;
    let stamp = layout_stamp(&buildings, suburbs.len());
    MetricStore::prune(&conn, &specs().map(|s| s.id).collect::<Vec<_>>())?;

    let mut notes = Vec::new();
    let mut inputs = Inputs::new(&client, &suburbs, &buildings, &network, streets);
    let date = |id: &str| -> Option<i64> {
        conn.query_row("SELECT fetched_at FROM dataset_freshness WHERE dataset_id = ?1", [id], |r| r.get(0)).ok()
    };
    inputs.region_date = ["osm_melbourne", "ptv_gtfs"].into_iter().filter_map(date).min();
    if only.is_some() {
        inputs.dates = specs().filter_map(|s| Some((s.id, date(&dataset_id(s.id))?))).collect();
        inputs.done = load_metrics(&conn, &buildings, suburbs.len());
    }
    for module in MODULES.iter().filter(|m| only.is_none_or(|id| id == m.id)) {
        let started = std::time::Instant::now();
        *lock(&inputs.oldest) = None;
        // One faulty module must not cost the user the rest of the sync.
        let result = catch_unwind(AssertUnwindSafe(|| (module.compute)(&inputs)))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("it stopped unexpectedly")));
        let saved = result.and_then(|list| {
            // Dated by its oldest source, or by today if none of them ever changes.
            let from = lock(&inputs.oldest).unwrap_or(chrono::Utc::now().timestamp());
            let ids: Vec<_> = list.iter().map(|v| v.id).collect();
            let list = list.into_iter().map(|v| store(&conn, module, v, stamp, from, &suburbs, &buildings)).collect::<Result<Vec<_>>>()?;
            Ok((list, ids, from))
        });
        match saved {
            Ok((columns, ids, from)) => {
                inputs.dates.extend(ids.into_iter().map(|id| (id, from)));
                for (id, outlines) in std::mem::take(&mut *lock(&inputs.shapes)) {
                    save_shapes(&conn, id, &outlines)?;
                }
                notes.push(format!("{}: ready ({:.1} s)", module.name, started.elapsed().as_secs_f32()));
                inputs.done = inputs.done.with(columns);
            }
            Err(e) => notes.push(format!("{} skipped: {e:#}", module.name)),
        }
        let extra = std::mem::take(&mut *lock(&inputs.notes));
        notes.extend(extra.into_iter().map(|n| format!("{}: {n}", module.name)));
    }
    Ok(notes)
}

fn store(
    conn: &Connection,
    module: &Module,
    v: Values,
    stamp: u64,
    from: i64,
    suburbs: &SuburbLayer,
    buildings: &BuildingLayer,
) -> Result<MetricColumn> {
    let spec = module.metrics.iter().find(|s| s.id == v.id).with_context(|| format!("unknown metric {}", v.id))?;
    ensure!(
        v.suburbs.len() == suburbs.len() && (v.buildings.is_empty() || v.buildings.len() == buildings.len()),
        "wrong number of values for {}",
        v.id
    );
    ensure!(v.suburbs.iter().chain(&v.buildings).any(|x| x.is_finite()), "no values for {}", v.id);
    let column = MetricColumn { spec, vintage: v.vintage, remarks: v.remarks, suburbs: v.suburbs, buildings: v.buildings };
    MetricStore::save_column(conn, &column, stamp)?;
    MetricStore::record_freshness(conn, &column, from)?;
    Ok(column)
}

#[cfg(test)]
mod tests {
    use super::*;
    use livability_engine::scoring::ResponseCurve;

    #[test]
    fn registry_is_consistent() {
        let ids: Vec<&str> = specs().map(|s| s.id).collect();
        assert_eq!(ids.iter().collect::<BTreeSet<_>>().len(), ids.len(), "metric ids are unique");
        assert_eq!(MODULES.iter().map(|m| m.id).collect::<BTreeSet<_>>().len(), MODULES.len());
        let supplied: Vec<_> = specs().map(|s| s.metric()).collect();
        assert_eq!(supplied.iter().collect::<std::collections::HashSet<_>>().len(), supplied.len(), "one source per factor");
        for s in specs() {
            assert!(!s.id.is_empty() && s.id.len() <= 24, "{} does not fit a MetricId", s.id);
            assert!(!s.about.is_empty() && !s.source.is_empty(), "{} needs a description and a source", s.id);
            assert!(s.weight > 0.0);
        }
    }

    #[test]
    fn every_metric_reads_well_and_has_a_working_curve() {
        for s in specs() {
            for v in [0.0, 0.4, 1.0, 7.0, 55.0, 640.0, 9_999.0] {
                assert!((0.0..=1.0).contains(&s.utility(v)), "{} at {v}", s.id);
                assert!(!s.show(v).is_empty());
                let words = (s.plain)(v);
                assert!(!words.is_empty() && !words.contains("NaN") && !words.contains("inf"), "{}: {words}", s.id);
            }
            if let ResponseCurve::LinearClamped { min, max, .. } = s.curve {
                assert!(min < max, "{}", s.id);
            }
        }
    }
}
