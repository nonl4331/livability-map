use crate::cache::{PoliteClientConfig, PoliteHttpClient, sha256_hex};
use crate::staleness::{
    SanityGateConfig, SanityGateOutcome, evaluate_sanity_gate, mark_dataset_degraded,
    upsert_dataset_freshness,
};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use crate::addresses::fill_addresses;
use crate::gtfs::{GTFS_URL, read_timetable};
use crate::osm_extract::{
    COVERAGE_KM, DETECTED_INDEX_URL, EXTRACT_URL, Region, detected_urls, read_detected, region_from_extract,
};
use rayon::prelude::*;
use livability_engine::buildings::{
    BuildingLayer, MAX_BUILDINGS, generate_melbourne_baseline_buildings,
};
use crate::map_details::write_map_details;
use crate::offline_map::download_offline_map;
use livability_engine::offline_map::wanted_tiles;
use livability_engine::region::RegionManifest;
use livability_engine::routing::{TransitMode, TransitNetwork};
use livability_engine::search::rebuild_search_fts;
use livability_engine::storage::{AppPaths, init_region_db};
use livability_engine::streets::save_supermarkets;
use livability_engine::suburbs::{SuburbLayer, build_melbourne_suburbs};
use rusqlite::{Connection, params};
use std::path::Path;
use std::sync::Arc;

/// A stored map older than this is fetched again when syncing online.
const OFFLINE_MAP_DAYS: i64 = 180;

#[derive(Debug, Clone)]
pub struct SyncReport {
    pub region_id: String,
    pub suburbs_count: usize,
    pub buildings_count: usize,
    pub osm_live_buildings: usize,
    pub transit_stops_count: usize,
    pub notes: Vec<String>,
}

/// Sync and build the local `melbourne.db` Region Pack.
/// - Writes Greater Melbourne suburbs, transit network, R-Tree buildings, FTS5 search index,
///   and `dataset_freshness` metadata.
/// - `online == false` rebuilds from the local HTTP cache without opening a socket. If the cache
///   cannot reproduce the buildings already in `melbourne.db`, those are kept, never replaced by
///   the synthetic baseline.
/// - When `online == true`, downloads one OpenStreetMap city extract and four files of detected
///   building outlines (about 250 MB, reused until they expire). Suburbs, streets and supermarkets
///   cover the whole extract, buildings the suburbs within [`COVERAGE_KM`] of the CBD. The PTV timetable (about 290 MB) is downloaded the same way.
pub fn sync_melbourne_region(paths: &AppPaths, online: bool) -> Result<SyncReport> {
    let manifest = RegionManifest::melbourne_default()?;
    paths.ensure_dirs(&manifest.region.id)?;
    let db_path = paths.region_db(&manifest.region.id);
    let conn = init_region_db(&db_path)?;

    let mut notes = Vec::new();
    let now = Utc::now().timestamp();

    // 1. Suburbs: those already stored, until the extract below replaces them.
    let estimates = build_melbourne_suburbs();
    let mut suburbs = SuburbLayer::load_from_db(&conn)?;
    if suburbs.is_empty() {
        suburbs = estimates.clone();
    }

    // 3. Real OpenStreetMap buildings
    let mut buildings = BuildingLayer::new(Vec::new());
    let mut osm_live_buildings = 0usize;
    // Set only when buildings are (re)built from OSM responses: (payload hash, fetch time).
    let mut osm_provenance: Option<(String, i64)> = None;
    let existing_osm: i64 = conn.query_row(
        "SELECT count(*) FROM buildings WHERE osm_id IS NOT NULL OR source LIKE 'Detected%'",
        [],
        |r| r.get(0),
    )?;

    let client = PoliteHttpClient::open(
        &paths.cache_index_db,
        &paths.cache_raw_dir,
        PoliteClientConfig {
            offline_mode: !online,
            timeout_secs: 900, // One large file; the limit covers the whole download.
            max_retries: 1,
            ..Default::default()
        },
    )?;

    // 2. Trains, trams and buses
    let (mut transit, timetable_row) = sync_transit(&conn, &client, &mut notes)?;
    save_transit_stops(&conn, &transit)?;

    let extract = client.fetch_cached(EXTRACT_URL, None, 21 * 86_400).and_then(|resp| {
        // Falling back to OSM alone would delete most outer buildings, so any failure stops here.
        let index = client.fetch_cached(DETECTED_INDEX_URL, None, 90 * 86_400)?;
        let files = detected_urls(&index.bytes)?
            .iter()
            .map(|url| client.fetch_cached(url, None, 365 * 86_400))
            .collect::<Result<Vec<_>>>()?;
        let detected: Vec<Vec<_>> =
            files.par_iter().map(|f| read_detected(&f.bytes)).collect::<Result<_>>()?;
        let mut region = region_from_extract(&resp.bytes, detected.concat(), &estimates)
            .context("reading the OSM extract")?;
        let addresses = fill_addresses(&client, &mut region.buildings);
        Ok((region, resp, addresses))
    });
    match extract {
        Ok((region, resp, addresses)) => {
            notes.push(addresses);
            let Region { suburbs: real_suburbs, buildings: list, streets, supermarkets } = region;
            let usable = list.iter().filter(|b| b.polygon.len() >= 3 && b.area_sqm > 0.0).count();
            let gate = evaluate_sanity_gate(
                SanityGateConfig::default(),
                Some(existing_osm as u64),
                list.len() as u64,
                true,
                usable as f64 / list.len().max(1) as f64,
                0,
            );
            match gate {
                SanityGateOutcome::Passed => {
                    osm_live_buildings = list.iter().filter(|b| b.osm_id.is_some()).count();
                    osm_provenance = Some((resp.sha256, resp.fetched_at));
                    streets.save(&conn)?;
                    save_supermarkets(&conn, &supermarkets)?;
                    notes.push(format!(
                        "{} suburbs, {} street segments and {} big supermarkets from OpenStreetMap",
                        real_suburbs.len(),
                        streets.edge_count(),
                        supermarkets.len()
                    ));
                    suburbs = real_suburbs;
                    transit = transit.with_streets(Arc::new(streets));
                    buildings = BuildingLayer::new(list);
                    buildings.link_suburbs(&suburbs);
                    let with_figures = suburbs.suburbs.iter().filter(|s| s.has_figures()).count();
                    notes.push(format!(
                        "{} buildings in suburbs within {COVERAGE_KM:.0} km of the CBD: {osm_live_buildings} from OpenStreetMap ({}), the rest detected from aerial imagery",
                        buildings.len(),
                        if resp.from_cache { "from cache" } else { "downloaded" }
                    ));
                    notes.push(format!(
                        "{} of the suburbs have no rent, crime, greenery or school estimates",
                        suburbs.len() - with_figures
                    ));
                }
                SanityGateOutcome::Quarantined { reason } => {
                    notes.push(format!("OSM sync quarantined by Sanity Gate: {reason}"));
                    let _ = mark_dataset_degraded(&conn, "osm_melbourne", &reason);
                }
            }
        }
        Err(err) => notes.push(format!("Building download skipped: {err:#}")),
    }

    suburbs.save_to_db(&conn)?;

    let keep_existing = buildings.is_empty() && existing_osm > 0;
    if keep_existing {
        buildings = BuildingLayer::load_from_db(&conn, &suburbs, None, MAX_BUILDINGS)?;
        notes.push(format!(
            "Kept the {} buildings already in melbourne.db",
            buildings.len()
        ));
    } else if buildings.is_empty() {
        // First launch with nothing cached: synthetic baseline so the map is not empty.
        buildings = generate_melbourne_baseline_buildings(&suburbs, &transit);
        notes.push(
            "Offline mode: populated Melbourne Region Pack from built-in baseline footprints".into(),
        );
    }

    if !keep_existing {
        buildings.save_to_db(&conn)?;
    }

    // 4. Rebuild offline FTS5 search index
    rebuild_search_fts(&conn, &suburbs, &buildings, &transit, &manifest.landmarks)?;

    // 5. Write dataset_freshness rows
    if !keep_existing {
        let (sha, fetched_at) =
            osm_provenance.unwrap_or_else(|| (sha256_hex(b"melbourne_baseline_v1"), now));
        upsert_dataset_freshness(
            &conn,
            "osm_melbourne",
            "Buildings, Stops & Roads (OSM + Microsoft)",
            fetched_at,
            None,
            None,
            buildings.len() as u64,
            None,
            Some(&sha),
        )?;
    }
    // Constants built into the app. The loader reports these as estimates whatever their date.
    for (id, name, rows) in [
        ("abs_census", "Built-in School Figures", suburbs.len()),
        ("dffh_rents", "Built-in Rents", suburbs.len()),
        ("csa_crime", "Built-in Crime Rates", suburbs.len()),
        ("deeca_canopy", "Built-in Greenery & Flood", suburbs.len()),
    ] {
        upsert_dataset_freshness(&conn, id, name, now, None, None, rows as u64, None, None)?;
    }
    if let Some((fetched_at, valid_until, sha)) = timetable_row {
        upsert_dataset_freshness(
            &conn,
            "ptv_gtfs",
            "Train, Tram & Bus Timetable (PTV)",
            fetched_at,
            Some(valid_until),
            None,
            transit.stops.len() as u64,
            None,
            Some(&sha),
        )?;
    } else if !transit.has_timetable() {
        let name = "Train & Tram Network (simplified)";
        upsert_dataset_freshness(&conn, "ptv_gtfs", name, now, None, None, transit.stops.len() as u64, None, None)?;
    }
    let map = paths.region_offline_map(&manifest.region.id);
    let made = |p: &Path| Some(DateTime::<Utc>::from(std::fs::metadata(p).ok()?.modified().ok()?).timestamp());
    if online && made(&map).is_none_or(|t| now - t > OFFLINE_MAP_DAYS * 86_400) {
        notes.push(download_offline_map(&map, &|_, _| {}).unwrap_or_else(|e| format!("Stored map download skipped: {e:#}")));
    }
    let details = paths.region_map_details(&manifest.region.id);
    if let Ok(extract) = client.fetch_cached(EXTRACT_URL, None, 21 * 86_400)
        && made(&details).is_none_or(|t| t < extract.fetched_at)
    {
        notes.push(write_map_details(&extract.bytes, &details).unwrap_or_else(|e| format!("Map details skipped: {e:#}")));
    }
    // Earlier versions listed an air-quality dataset that never held any data.
    conn.execute("DELETE FROM dataset_freshness WHERE dataset_id = 'epa_air'", [])?;
    conn.execute("DELETE FROM dataset_freshness WHERE dataset_id = 'basemap_tiles'", [])?;
    if let Some(date) = made(&map) {
        let tiles = wanted_tiles().len() as u64;
        upsert_dataset_freshness(&conn, "basemap_tiles", "Stored Map (OpenStreetMap)", date, None, None, tiles, None, None)?;
    }

    conn.execute(
        "INSERT OR REPLACE INTO region_meta (key, value) VALUES ('region_id', ?1), ('last_sync', ?2)",
        params![manifest.region.id, now.to_string()],
    )?;

    Ok(SyncReport {
        region_id: manifest.region.id,
        suburbs_count: suburbs.len(),
        buildings_count: buildings.len(),
        osm_live_buildings,
        transit_stops_count: transit.stops.len(),
        notes,
    })
}

/// Read the timetable if it can be had, else keep the stored one. The second value describes a
/// newly read timetable: when it was fetched, when it runs out, and its hash.
fn sync_transit(
    conn: &Connection,
    client: &PoliteHttpClient,
    notes: &mut Vec<String>,
) -> Result<(TransitNetwork, Option<(i64, i64, String)>)> {
    let read = client.fetch_cached(GTFS_URL, None, 30 * 86_400).and_then(|resp| {
        let timetable = read_timetable(&resp.bytes)?;
        Ok((timetable, resp.fetched_at, resp.sha256))
    });
    match read {
        Ok((timetable, fetched_at, sha)) => {
            TransitNetwork::save_timetable(conn, &timetable)?;
            let buses = timetable.lines.iter().filter(|l| l.mode == TransitMode::Bus).count();
            notes.push(format!(
                "PTV timetable: {} lines ({buses} bus) and {} stops",
                timetable.lines.len(),
                timetable.stops.len()
            ));
            let row = (fetched_at, timetable.valid_until, sha);
            Ok((TransitNetwork::from_timetable(timetable), Some(row)))
        }
        Err(err) => {
            let kept = TransitNetwork::load_timetable(conn);
            let instead = if kept.has_timetable() { "kept the stored one" } else { "using simplified trains and trams" };
            notes.push(format!("Timetable download skipped, {instead}: {err:#}"));
            Ok((kept, None))
        }
    }
}

fn save_transit_stops(conn: &Connection, transit: &TransitNetwork) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute("DELETE FROM transit_stops", [])?;
    {
        let mut stmt = tx.prepare(
            "INSERT INTO transit_stops (stop_id, name, mode, routes_csv, lat, lon) VALUES (?1,?2,?3,?4,?5,?6)",
        )?;
        for s in &transit.stops {
            stmt.execute(params![
                s.id,
                s.name,
                s.mode.label(),
                transit.line_names(s),
                s.coord.lat,
                s.coord.lon,
            ])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// Import a user-supplied local GeoJSON file into `melbourne.db::custom_layers`.
pub fn import_custom_geojson(
    conn: &Connection,
    layer_id: &str,
    name: &str,
    path: &Path,
) -> Result<usize> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("reading GeoJSON from {}", path.display()))?;
    let val: serde_json::Value = serde_json::from_str(&raw).context("invalid GeoJSON")?;
    let feat_count = val
        .get("features")
        .and_then(|f| f.as_array())
        .map(|a| a.len())
        .unwrap_or(1);
    let now = Utc::now().timestamp();
    conn.execute(
        "INSERT OR REPLACE INTO custom_layers (layer_id, name, geojson, created_at) VALUES (?1,?2,?3,?4)",
        params![layer_id, name, raw, now],
    )?;
    Ok(feat_count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_rebuild_never_replaces_real_buildings_with_the_baseline() {
        let root = std::env::temp_dir().join(format!("livability_rebuild_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let paths = AppPaths {
            data_dir: root.clone(),
            regions_dir: root.join("regions"),
            user_db: root.join("user.db"),
            cache_dir: root.join("cache"),
            cache_index_db: root.join("cache/cache_index.sqlite"),
            cache_raw_dir: root.join("cache/raw"),
        };
        // First launch, empty cache: baseline.
        let first = sync_melbourne_region(&paths, false).unwrap();
        assert!(first.buildings_count > 0 && first.osm_live_buildings == 0);

        // Mark the rows as real OSM data, then rebuild offline with an empty HTTP cache.
        let conn = init_region_db(&paths.region_db("melbourne")).unwrap();
        conn.execute(
            "UPDATE buildings SET osm_id = building_id, address = 'REAL ' || building_id",
            [],
        )
        .unwrap();
        let again = sync_melbourne_region(&paths, false).unwrap();
        assert_eq!(again.buildings_count, first.buildings_count);
        let real: i64 = conn
            .query_row("SELECT count(*) FROM buildings WHERE address LIKE 'REAL %'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(real as usize, first.buildings_count);
        let _ = std::fs::remove_dir_all(&root);
    }
}
