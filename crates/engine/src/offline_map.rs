//! The map kept on this computer: the whole world roughly, and Melbourne down to the house.
//!
//! One SQLite file holds OpenStreetMap shapes cut into tiles (Protomaps' basemap, ODbL). They are
//! drawn here at any zoom, so nothing is fetched while looking around. `livability_ingest`
//! downloads the file.

use crate::geo::{LatLon, MELBOURNE_BBOX, TileCoord, lat_lon_to_world};
use crate::map_details::MapDetails;
use crate::tiles::DecodedTile;
use crate::vector_tile::{VectorTile, parse};
use anyhow::{Context, Result};
use flate2::read::GzDecoder;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use std::collections::VecDeque;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};

/// Zoom levels kept for the whole world, for south-east Australia, and for the region.
pub const WORLD_ZOOM: u8 = 5;
pub const CONTEXT_ZOOM: u8 = 8;
pub const DETAIL_ZOOM: u8 = 15;
/// `west, south, east, north` of the middle level.
const CONTEXT: [f64; 4] = [140.0, -40.0, 151.0, -33.5];

/// Tiles are drawn in blocks of this many a side, so that names can run across tile edges.
const BLOCK: u32 = 4;
/// Blocks kept ready, at 4 MB each.
const BLOCKS_KEPT: usize = 20;

/// Range of tile columns and rows that `[west, south, east, north]` touches.
fn tiles_over(z: u8, [w, s, e, n]: [f64; 4]) -> (std::ops::RangeInclusive<u32>, std::ops::RangeInclusive<u32>) {
    let (a, b) = (lat_lon_to_world(LatLon::new(n, w)), lat_lon_to_world(LatLon::new(s, e)));
    let count = f64::from(1u32 << z);
    let at = |v: f64| (v * count).floor().clamp(0.0, count - 1.0) as u32;
    (at(a.x)..=at(b.x), at(a.y)..=at(b.y))
}

fn region_box() -> [f64; 4] {
    [MELBOURNE_BBOX.min_lon, MELBOURNE_BBOX.min_lat, MELBOURNE_BBOX.max_lon, MELBOURNE_BBOX.max_lat]
}

/// Whether a tile shows part of the region, the only place with detail.
pub fn in_region(c: TileCoord) -> bool {
    let (xs, ys) = tiles_over(c.z, region_box());
    xs.contains(&c.x) && ys.contains(&c.y)
}

/// Every tile that belongs in the file.
pub fn wanted_tiles() -> Vec<TileCoord> {
    let mut out = Vec::new();
    for z in 0..=DETAIL_ZOOM {
        let area = match z {
            0..=WORLD_ZOOM => [-180.0, -85.05, 180.0, 85.05],
            z if z <= CONTEXT_ZOOM => CONTEXT,
            _ => region_box(),
        };
        let (xs, ys) = tiles_over(z, area);
        out.extend(ys.flat_map(|y| xs.clone().map(move |x| TileCoord::new(z, x, y))));
    }
    out
}

/// Create an empty file. Fill it with [`store_tile`] in one transaction.
pub fn create(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)?;
    conn.execute_batch(
        "CREATE TABLE tiles (z INTEGER, x INTEGER, y INTEGER, data BLOB NOT NULL, PRIMARY KEY (z, x, y)) WITHOUT ROWID;
         CREATE TABLE about (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
    )?;
    Ok(conn)
}

/// `data` is a gzipped Mapbox vector tile.
pub fn store_tile(conn: &Connection, c: TileCoord, data: &[u8]) -> Result<()> {
    conn.prepare_cached("INSERT OR REPLACE INTO tiles VALUES (?1, ?2, ?3, ?4)")?.execute(params![c.z, c.x, c.y, data])?;
    Ok(())
}

type Block = (u8, u32, u32);

/// Takes a block off the list of those being drawn, however the drawing ended.
struct Busy<'a>(&'a OfflineMap, Block);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        if let Ok(mut busy) = self.0.drawing.lock() {
            busy.retain(|b| *b != self.1);
        }
        self.0.drawn.notify_all();
    }
}

pub struct OfflineMap {
    path: PathBuf,
    details: MapDetails,
    /// Opened once the file is there, so a download is picked up without a restart.
    conn: Mutex<Option<Connection>>,
    ready: Mutex<VecDeque<(Block, Arc<DecodedTile>)>>,
    /// Blocks being drawn right now: neighbouring tiles share one, and wait for it.
    drawing: Mutex<Vec<Block>>,
    drawn: Condvar,
}

impl OfflineMap {
    pub fn at(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let details = MapDetails::at(path.with_file_name("map_details.sqlite"));
        Self { path, details, conn: Mutex::new(None), ready: Mutex::default(), drawing: Mutex::default(), drawn: Condvar::new() }
    }

    fn with<T>(&self, f: impl FnOnce(&Connection) -> Option<T>) -> Option<T> {
        let mut slot = self.conn.lock().ok()?;
        if slot.is_none() && self.path.exists() {
            *slot = Connection::open_with_flags(&self.path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok();
        }
        f(slot.as_ref()?)
    }

    pub fn is_ready(&self) -> bool {
        self.with(|_| Some(())).is_some()
    }

    fn read(&self, c: TileCoord) -> Option<Vec<u8>> {
        self.with(|conn| {
            conn.prepare_cached("SELECT data FROM tiles WHERE z = ?1 AND x = ?2 AND y = ?3")
                .ok()?
                .query_row(params![c.z, c.x, c.y], |r| r.get(0))
                .optional()
                .ok()?
        })
    }

    /// The most detailed stored tile that contains `c`.
    fn best(&self, c: TileCoord) -> Option<(TileCoord, Vec<u8>)> {
        (c.z.saturating_sub(DETAIL_ZOOM)..=c.z).find_map(|up| {
            let t = TileCoord::new(c.z - up, c.x >> up, c.y >> up);
            Some((t, self.read(t)?))
        })
    }

    pub fn tile(&self, c: TileCoord) -> Option<DecodedTile> {
        let side = BLOCK.min(1 << c.z);
        let block = (c.z, c.x / side, c.y / side);
        let find = || {
            let mut ready = self.ready.lock().ok()?;
            let i = ready.iter().position(|b| b.0 == block)?;
            let hit = ready.remove(i)?;
            ready.push_back(hit.clone());
            Some(hit.1)
        };
        let picture = loop {
            if let Some(p) = find() {
                break p;
            }
            let mut busy = self.drawing.lock().ok()?;
            if busy.contains(&block) {
                drop(self.drawn.wait(busy).ok()?);
                continue;
            }
            busy.push(block);
            drop(busy);
            let _busy = Busy(self, block);
            // Another thread may have finished it just before.
            if let Some(p) = find() {
                break p;
            }
            let new = Arc::new(self.draw(block, side)?);
            let mut ready = self.ready.lock().ok()?;
            ready.push_back((block, Arc::clone(&new)));
            if ready.len() > BLOCKS_KEPT {
                ready.pop_front();
            }
            break new;
        };
        let (left, top, wide) = ((c.x % side * 256 * 4) as usize, (c.y % side * 256) as usize, (picture.width * 4) as usize);
        let rows = (top..top + 256).flat_map(|y| &picture.rgba[y * wide + left..][..1024]);
        Some(DecodedTile { coord: c, width: 256, height: 256, rgba: rows.copied().collect(), provisional: false })
    }

    fn draw(&self, (z, bx, by): Block, side: u32) -> Option<DecodedTile> {
        let mut found: Vec<(TileCoord, Vec<u8>)> = Vec::new();
        for y in by * side..(by + 1) * side {
            for x in bx * side..(bx + 1) * side {
                found.extend(self.best(TileCoord::new(z, x, y)).filter(|t| !found.iter().any(|f| f.0 == t.0)));
            }
        }
        let unpack = |(c, gz): (TileCoord, Vec<u8>)| {
            let mut raw = Vec::new();
            GzDecoder::new(gz.as_slice()).read_to_end(&mut raw).ok()?;
            Some((c, parse(&raw)?))
        };
        let mut sources: Vec<(TileCoord, VectorTile)> = found.into_iter().filter_map(unpack).collect();
        if sources.is_empty() {
            return None;
        }
        // Rough tiles first, so that detail lies on top where both exist.
        sources.sort_by_key(|s| s.0.z);
        let size = f64::from(side) / f64::from(1u32 << z);
        let details = self.details.read(z.min(19), [f64::from(bx) * size, f64::from(by) * size], size);
        let rgba = crate::map_drawing::draw(z, (bx * side, by * side), side * 256, &sources, details.as_deref())?;
        Some(DecodedTile { coord: TileCoord::new(z, bx, by), width: side * 256, height: side * 256, rgba, provisional: false })
    }
}

/// Note where the file came from, and when.
pub fn describe(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute("INSERT OR REPLACE INTO about VALUES (?1, ?2)", params![key, value]).context("describing the map")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detail_is_kept_for_melbourne_only() {
        let all = wanted_tiles();
        let at = |z: u8| all.iter().filter(|t| t.z == z).count();
        assert_eq!((at(0), at(3), at(5)), (1, 64, 1024), "the whole world while zoomed out");
        assert!(at(8) < 100 && at(9) < 10, "less and less around Melbourne: {} {}", at(8), at(9));
        assert!((10_000..25_000).contains(&at(DETAIL_ZOOM)), "{}", at(DETAIL_ZOOM));
        assert!(in_region(TileCoord::new(15, 29573, 20107)));
        assert!(!in_region(TileCoord::new(15, 0, 0)));
        assert!(in_region(TileCoord::new(0, 0, 0)));
    }

    #[test]
    fn a_missing_file_is_no_map_and_a_new_one_is_picked_up() {
        let path = std::env::temp_dir().join(format!("livability_offline_{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let map = OfflineMap::at(&path);
        assert!(!map.is_ready() && map.tile(TileCoord::new(3, 7, 4)).is_none());
        // An empty but valid tile: gzip of nothing.
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut gz, &[]).unwrap();
        store_tile(&create(&path).unwrap(), TileCoord::new(0, 0, 0), &gz.finish().unwrap()).unwrap();
        let far_in = map.tile(TileCoord::new(12, 3697, 2512)).expect("drawn from the only tile there is");
        assert_eq!(far_in.rgba.len(), 256 * 256 * 4);
        let _ = std::fs::remove_file(&path);
    }
}
