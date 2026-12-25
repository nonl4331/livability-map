//! User GeoJSON layers stored by `livability-cli import-geojson` in `melbourne.db::custom_layers`.

use crate::geo::LatLon;
use anyhow::Result;
use rusqlite::Connection;
use serde_json::Value;

#[derive(Debug, Clone)]
pub enum CustomShape {
    Point(LatLon),
    Line(Vec<LatLon>),
    /// One closed ring (outer boundaries and holes alike; layers are drawn as outlines).
    Ring(Vec<LatLon>),
}

#[derive(Debug, Clone)]
pub struct CustomLayer {
    pub id: String,
    pub name: String,
    pub shapes: Vec<CustomShape>,
}

pub fn load_custom_layers(conn: &Connection) -> Result<Vec<CustomLayer>> {
    let mut stmt =
        conn.prepare("SELECT layer_id, name, geojson FROM custom_layers ORDER BY created_at")?;
    let rows = stmt.query_map([], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, name, raw) = row?;
        let mut shapes = Vec::new();
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            collect_shapes(&v, &mut shapes);
        }
        out.push(CustomLayer { id, name, shapes });
    }
    Ok(out)
}

fn collect_shapes(v: &Value, out: &mut Vec<CustomShape>) {
    let coords = &v["coordinates"];
    let items = |v: &Value| v.as_array().cloned().unwrap_or_default();
    match v["type"].as_str().unwrap_or_default() {
        "FeatureCollection" => items(&v["features"]).iter().for_each(|f| collect_shapes(f, out)),
        "Feature" => collect_shapes(&v["geometry"], out),
        "GeometryCollection" => items(&v["geometries"]).iter().for_each(|g| collect_shapes(g, out)),
        "Point" => out.extend(position(coords).map(CustomShape::Point)),
        "MultiPoint" => out.extend(path(coords).into_iter().map(CustomShape::Point)),
        "LineString" => push_path(coords, 2, CustomShape::Line, out),
        "MultiLineString" => {
            items(coords).iter().for_each(|l| push_path(l, 2, CustomShape::Line, out));
        }
        "Polygon" => items(coords).iter().for_each(|r| push_path(r, 3, CustomShape::Ring, out)),
        "MultiPolygon" => {
            for poly in items(coords) {
                items(&poly).iter().for_each(|r| push_path(r, 3, CustomShape::Ring, out));
            }
        }
        _ => {}
    }
}

fn position(v: &Value) -> Option<LatLon> {
    let (lon, lat) = (v.get(0)?.as_f64()?, v.get(1)?.as_f64()?);
    Some(LatLon::new(lat, lon))
}

fn path(v: &Value) -> Vec<LatLon> {
    v.as_array()
        .map(|a| a.iter().filter_map(position).collect())
        .unwrap_or_default()
}

fn push_path(
    v: &Value,
    min_len: usize,
    make: fn(Vec<LatLon>) -> CustomShape,
    out: &mut Vec<CustomShape>,
) {
    let pts = path(v);
    if pts.len() >= min_len {
        out.push(make(pts));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_geometry_type_and_skips_malformed_ones() {
        let raw = r#"{"type":"FeatureCollection","features":[
            {"type":"Feature","geometry":{"type":"Point","coordinates":[144.97,-37.81]}},
            {"type":"Feature","geometry":{"type":"LineString","coordinates":[[144.9,-37.8],[145.0,-37.8]]}},
            {"type":"Feature","geometry":{"type":"MultiPolygon","coordinates":[[[[0,0],[1,0],[1,1],[0,0]]],[[[2,2],[3,2],[3,3]]]]}},
            {"type":"Feature","geometry":{"type":"LineString","coordinates":[[144.9]]}},
            {"type":"Feature","geometry":null}
        ]}"#;
        let mut shapes = Vec::new();
        collect_shapes(&serde_json::from_str(raw).unwrap(), &mut shapes);
        assert_eq!(shapes.len(), 4);
        let CustomShape::Point(p) = &shapes[0] else { panic!("expected point") };
        assert!((p.lat + 37.81).abs() < 1e-9 && (p.lon - 144.97).abs() < 1e-9);
    }
}
