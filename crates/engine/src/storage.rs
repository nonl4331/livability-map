use anyhow::{Context, Result};
use directories::ProjectDirs;
use rusqlite::Connection;
use std::path::{Path, PathBuf};

/// Platform-standard data directory layout.
#[derive(Debug, Clone)]
pub struct AppPaths {
    pub data_dir: PathBuf,
    pub regions_dir: PathBuf,
    pub user_db: PathBuf,
    pub cache_dir: PathBuf,
    pub cache_index_db: PathBuf,
    pub cache_raw_dir: PathBuf,
}

impl AppPaths {
    pub fn resolve() -> Result<Self> {
        let proj = ProjectDirs::from("io", "livability_map", "livability_map")
            .context("unable to determine platform data directory")?;
        Ok(Self::at(proj.data_local_dir()))
    }

    /// The same layout under any folder.
    pub fn at(data_dir: &Path) -> Self {
        let data_dir = data_dir.to_path_buf();
        let regions_dir = data_dir.join("regions");
        let user_db = data_dir.join("user.db");
        let cache_dir = data_dir.join("cache");
        let cache_index_db = cache_dir.join("cache_index.sqlite");
        let cache_raw_dir = cache_dir.join("raw");
        Self {
            data_dir,
            regions_dir,
            user_db,
            cache_dir,
            cache_index_db,
            cache_raw_dir,
        }
    }

    pub fn region_dir(&self, region_id: &str) -> PathBuf {
        self.regions_dir.join(region_id)
    }

    pub fn region_db(&self, region_id: &str) -> PathBuf {
        self.region_dir(region_id).join(format!("{region_id}.db"))
    }

    pub fn region_basemap_cache(&self, region_id: &str) -> PathBuf {
        self.region_dir(region_id).join("basemap_cache.sqlite")
    }

    /// The map kept on this computer, see [`crate::offline_map`].
    pub fn region_offline_map(&self, region_id: &str) -> PathBuf {
        self.region_dir(region_id).join("offline_map.sqlite")
    }

    /// Optional extras on that map, see [`crate::map_details`].
    pub fn region_map_details(&self, region_id: &str) -> PathBuf {
        self.region_dir(region_id).join("map_details.sqlite")
    }

    pub fn region_pmtiles(&self, region_id: &str) -> PathBuf {
        self.region_dir(region_id).join("basemap.pmtiles")
    }

    pub fn region_mbtiles(&self, region_id: &str) -> PathBuf {
        self.region_dir(region_id).join("basemap.mbtiles")
    }

    pub fn ensure_dirs(&self, region_id: &str) -> Result<()> {
        std::fs::create_dir_all(self.region_dir(region_id))?;
        std::fs::create_dir_all(&self.cache_raw_dir)?;
        Ok(())
    }
}

/// Initialize the portable Region Pack SQLite schema (`melbourne.db`).
pub fn init_region_db(path: &Path) -> Result<Connection> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let conn = Connection::open(path)?;
    conn.execute_batch(
        r#"
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;

        CREATE TABLE IF NOT EXISTS region_meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS dataset_freshness (
            dataset_id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            fetched_at INTEGER NOT NULL,
            embedded_expiry INTEGER,
            upstream_modified INTEGER,
            record_count INTEGER NOT NULL DEFAULT 0,
            degraded_reason TEXT,
            payload_sha256 TEXT
        );

        CREATE TABLE IF NOT EXISTS binary_blobs (
            blob_key TEXT PRIMARY KEY,
            encoding TEXT NOT NULL,
            schema_version INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            data BLOB NOT NULL
        );

        CREATE TABLE IF NOT EXISTS suburbs (
            suburb_id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            postcode TEXT NOT NULL,
            lga TEXT NOT NULL,
            centroid_lat REAL NOT NULL,
            centroid_lon REAL NOT NULL,
            median_rent_2br REAL NOT NULL,
            median_rent_3br REAL NOT NULL,
            crime_per_100k REAL NOT NULL,
            walkability_idx REAL NOT NULL,
            canopy_pct REAL NOT NULL,
            avg_noise_db REAL NOT NULL,
            amenity_density REAL NOT NULL,
            school_score REAL NOT NULL,
            flood_exposure REAL NOT NULL DEFAULT 0.0,
            geom_json TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS buildings (
            building_id INTEGER PRIMARY KEY,
            osm_id INTEGER,
            address TEXT NOT NULL,
            suburb TEXT NOT NULL,
            suburb_id TEXT NOT NULL,
            building_type TEXT NOT NULL,
            levels INTEGER NOT NULL DEFAULT 1,
            area_sqm REAL NOT NULL DEFAULT 0.0,
            centroid_lat REAL NOT NULL,
            centroid_lon REAL NOT NULL,
            parent_h3 INTEGER NOT NULL,
            arterial_noise_db REAL NOT NULL,
            nearest_stop_walk_m REAL NOT NULL,
            nearest_stop_name TEXT NOT NULL DEFAULT '',
            flood_risk REAL NOT NULL DEFAULT 0.0,
            solar_access REAL NOT NULL DEFAULT 0.7,
            source TEXT NOT NULL DEFAULT 'baseline',
            geom_json TEXT NOT NULL
        );

        CREATE VIRTUAL TABLE IF NOT EXISTS buildings_rtree USING rtree(
            building_id,
            min_lon, max_lon,
            min_lat, max_lat
        );

        CREATE TABLE IF NOT EXISTS transit_stops (
            stop_id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            mode TEXT NOT NULL,
            routes_csv TEXT NOT NULL,
            lat REAL NOT NULL,
            lon REAL NOT NULL
        );

        CREATE TABLE IF NOT EXISTS custom_layers (
            layer_id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            geojson TEXT NOT NULL,
            created_at INTEGER NOT NULL
        );

        CREATE VIRTUAL TABLE IF NOT EXISTS search_fts USING fts5(
            kind,
            ref_id,
            title,
            subtitle,
            lat UNINDEXED,
            lon UNINDEXED
        );
        "#,
    )?;
    // Columns added since the first release.
    for (table, column, kind) in [
        ("suburbs", "figures_from", "TEXT"),
        ("suburbs", "samples_json", "TEXT"),
        ("suburbs", "supermarket_walk_m", "REAL"),
        ("buildings", "supermarket_walk_m", "REAL"),
        ("buildings", "supermarket_name", "TEXT NOT NULL DEFAULT ''"),
    ] {
        let known: bool = conn.query_row(
            "SELECT count(*) > 0 FROM pragma_table_info(?1) WHERE name = ?2",
            [table, column],
            |r| r.get(0),
        )?;
        if !known {
            conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {column} {kind}"), [])?;
        }
    }
    Ok(conn)
}

/// Initialize the separate personal user SQLite schema (`user.db`).
pub fn init_user_db(path: &Path) -> Result<Connection> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let conn = Connection::open(path)?;
    conn.execute_batch(
        r#"
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;

        CREATE TABLE IF NOT EXISTS profiles (
            profile_id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            region_id TEXT NOT NULL,
            updated_at INTEGER NOT NULL,
            profile_json TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS anchors (
            anchor_id TEXT PRIMARY KEY,
            profile_id TEXT NOT NULL,
            name TEXT NOT NULL,
            lat REAL NOT NULL,
            lon REAL NOT NULL,
            mode TEXT NOT NULL,
            max_minutes REAL,
            weight REAL NOT NULL
        );

        CREATE TABLE IF NOT EXISTS user_pins (
            pin_id TEXT PRIMARY KEY,
            region_id TEXT NOT NULL,
            title TEXT NOT NULL,
            lat REAL NOT NULL,
            lon REAL NOT NULL,
            rating INTEGER,
            tags_json TEXT NOT NULL DEFAULT '[]',
            notes TEXT NOT NULL DEFAULT '',
            created_at INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS user_polygons (
            polygon_id TEXT PRIMARY KEY,
            region_id TEXT NOT NULL,
            name TEXT NOT NULL,
            role TEXT NOT NULL,
            score_delta REAL NOT NULL DEFAULT 0.0,
            geom_geojson TEXT NOT NULL,
            notes TEXT NOT NULL DEFAULT ''
        );

        CREATE TABLE IF NOT EXISTS pinned_compare (
            item_key TEXT PRIMARY KEY,
            region_id TEXT NOT NULL,
            kind TEXT NOT NULL,
            ref_id TEXT NOT NULL,
            label TEXT NOT NULL,
            lat REAL NOT NULL,
            lon REAL NOT NULL,
            pinned_at INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS app_settings (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        "#,
    )?;
    Ok(conn)
}

/// Compress and store a versioned binary blob in `melbourne.db::binary_blobs` using `zstd`.
pub fn save_compressed_blob(
    conn: &Connection,
    blob_key: &str,
    schema_version: u32,
    raw: &[u8],
) -> Result<()> {
    let compressed = zstd::bulk::compress(raw, 3)?;
    let now = chrono::Utc::now().timestamp();
    conn.execute(
        "INSERT OR REPLACE INTO binary_blobs (blob_key, encoding, schema_version, updated_at, data) VALUES (?1, 'zstd', ?2, ?3, ?4)",
        rusqlite::params![blob_key, schema_version as i64, now, compressed],
    )?;
    Ok(())
}

/// Load and decompress a `zstd` binary blob from `melbourne.db::binary_blobs`.
pub fn load_compressed_blob(conn: &Connection, blob_key: &str) -> Result<Option<Vec<u8>>> {
    let mut stmt = conn.prepare("SELECT data FROM binary_blobs WHERE blob_key = ?1")?;
    let mut rows = stmt.query(rusqlite::params![blob_key])?;
    if let Some(row) = rows.next()? {
        let compressed: Vec<u8> = row.get(0)?;
        let raw = zstd::stream::decode_all(&compressed[..])?;
        return Ok(Some(raw));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_schemas_initialize_cleanly() {
        let tmp = std::env::temp_dir().join("livability_map_v1_schema_test");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let rdb = init_region_db(&tmp.join("melbourne.db")).unwrap();
        let udb = init_user_db(&tmp.join("user.db")).unwrap();

        let tables: i64 = rdb
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name IN ('dataset_freshness', 'suburbs', 'buildings', 'buildings_rtree', 'search_fts')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 5);

        let user_tables: i64 = udb
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name IN ('profiles', 'user_pins', 'user_polygons', 'pinned_compare')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(user_tables, 4);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
