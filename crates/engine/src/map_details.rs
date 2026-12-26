//! What Protomaps' basemap leaves out but the online OpenStreetMap tiles show: car parks, wetland
//! that is not open water, grass and clay pitches, building sites, power lines, exit numbers and the
//! names of councils and suburbs along their borders.
//!
//! Optional. The file lies beside the stored map and `livability_ingest::map_details` fills it.
//! Without it the map is drawn from the basemap alone.

use crate::vector_tile::Feature;
pub use crate::vector_tile::Shape;
use anyhow::Result;
use rusqlite::{Connection, OpenFlags, params};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Whole-world coordinates run from 0 to this, a few centimetres each.
const UNITS: f64 = (1u64 << 31) as f64;

/// Something to draw, and the part of the drawing (`landuse`, `roads` and so on) it belongs to.
pub struct Detail {
    pub layer: String,
    pub feature: Feature,
}

pub struct MapDetails {
    path: PathBuf,
    /// Opened once the file is there.
    conn: Mutex<Option<Connection>>,
}

/// Create an empty file. Fill it with [`store`] in one transaction.
pub fn create(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)?;
    conn.execute_batch(
        "CREATE TABLE shapes (id INTEGER PRIMARY KEY, layer TEXT NOT NULL, shape INTEGER NOT NULL, tags TEXT NOT NULL, points BLOB NOT NULL);
         CREATE VIRTUAL TABLE places USING rtree(id, west, east, north, south, zoom, zoom_too);
         CREATE TABLE about (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
    )?;
    Ok(conn)
}

/// `paths` are in world coordinates, 0 to 1 from the north-west. Shown from `zoom` on.
pub fn store(conn: &Connection, layer: &str, shape: Shape, zoom: u8, tags: &[(&str, &str)], paths: &[Vec<[f64; 2]>]) -> Result<()> {
    let all = || paths.iter().flatten();
    let edge = |axis: usize, start: f64, pick: fn(f64, f64) -> f64| all().map(|p| p[axis]).fold(start, pick);
    if all().next().is_none() {
        return Ok(());
    }
    let mut points = Vec::new();
    for path in paths {
        points.extend((path.len() as u32).to_le_bytes());
        for v in path.iter().flatten() {
            points.extend(((v * UNITS) as u32).to_le_bytes());
        }
    }
    let tags: Vec<String> = tags.iter().filter(|t| !t.1.is_empty()).map(|(k, v)| format!("{k}={}", v.replace('\n', " "))).collect();
    conn.prepare_cached("INSERT INTO shapes (layer, shape, tags, points) VALUES (?1, ?2, ?3, ?4)")?
        .execute(params![layer, shape as u8, tags.join("\n"), points])?;
    conn.prepare_cached("INSERT INTO places VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)")?.execute(params![
        conn.last_insert_rowid(),
        edge(0, f64::MAX, f64::min),
        edge(0, f64::MIN, f64::max),
        edge(1, f64::MAX, f64::min),
        edge(1, f64::MIN, f64::max),
        zoom
    ])?;
    Ok(())
}

impl MapDetails {
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into(), conn: Mutex::new(None) }
    }

    /// Everything in and just around a square, `corner` and `size` in world coordinates. Paths come
    /// in fractions of the square. `None` without a file.
    pub fn read(&self, zoom: u8, corner: [f64; 2], size: f64) -> Option<Vec<Detail>> {
        let mut slot = self.conn.lock().ok()?;
        if slot.is_none() && self.path.exists() {
            *slot = Connection::open_with_flags(&self.path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok();
        }
        let conn = slot.as_ref()?;
        let margin = size * 0.05;
        let (from, to) = (corner.map(|v| v - margin), corner.map(|v| v + size + margin));
        let mut ask = conn
            .prepare_cached(
                "SELECT s.layer, s.shape, s.tags, s.points FROM places p JOIN shapes s ON s.id = p.id
                 WHERE p.zoom <= ?1 AND p.east >= ?2 AND p.west <= ?3 AND p.south >= ?4 AND p.north <= ?5 ORDER BY s.id",
            )
            .ok()?;
        let rows = ask.query_map(params![zoom, from[0], to[0], from[1], to[1]], |r| {
            let tags: String = r.get(2)?;
            let points: Vec<u8> = r.get(3)?;
            let shape = match r.get(1)? {
                0 => Shape::Point,
                1 => Shape::Line,
                _ => Shape::Area,
            };
            let tags: HashMap<String, String> =
                tags.lines().filter_map(|t| t.split_once('=')).map(|(k, v)| (k.to_owned(), v.to_owned())).collect();
            Ok(Detail { layer: r.get(0)?, feature: Feature { shape, tags, paths: unpack(&points, corner, size) } })
        });
        Some(rows.ok()?.flatten().collect())
    }
}

fn unpack(points: &[u8], corner: [f64; 2], size: f64) -> Vec<Vec<[f32; 2]>> {
    let mut numbers = points.chunks_exact(4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let mut out = Vec::new();
    while let Some(count) = numbers.next() {
        let mut path = Vec::new();
        for _ in 0..count {
            let (Some(x), Some(y)) = (numbers.next(), numbers.next()) else { return out };
            path.push([((f64::from(x) / UNITS - corner[0]) / size) as f32, ((f64::from(y) / UNITS - corner[1]) / size) as f32]);
        }
        out.push(path);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn details_are_found_by_place_and_zoom() {
        let path = std::env::temp_dir().join(format!("livability_details_{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let details = MapDetails::at(&path);
        assert!(details.read(17, [0.5, 0.5], 0.25).is_none(), "optional");
        let conn = create(&path).unwrap();
        let ring = vec![vec![[0.5, 0.5], [0.625, 0.5], [0.625, 0.75]]];
        store(&conn, "landuse", Shape::Area, 14, &[("kind", "parking"), ("name", "")], &ring).unwrap();
        store(&conn, "pois", Shape::Point, 3, &[("kind", "exit"), ("name", "A=B")], &[vec![[0.1, 0.1]]]).unwrap();
        let found = details.read(17, [0.5, 0.5], 0.25).unwrap();
        assert_eq!((found.len(), found[0].layer.as_str(), found[0].feature.tag("kind")), (1, "landuse", "parking"));
        assert_eq!(found[0].feature.paths, [[[0.0, 0.0], [0.5, 0.0], [0.5, 1.0]]]);
        assert!(details.read(13, [0.5, 0.5], 0.25).unwrap().is_empty(), "not yet at this zoom");
        assert_eq!(details.read(13, [0.0, 0.0], 0.25).unwrap()[0].feature.tag("name"), "A=B");
        let _ = std::fs::remove_file(&path);
    }
}
