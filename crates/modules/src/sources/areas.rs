//! Labelled areas from map services, with fast "which areas is this point in" lookups.

use crate::inputs::Inputs;
use anyhow::{Context, Result, ensure};
use livability_engine::geo::{BoundingBox, LatLon, point_in_polygon};
use serde_json::Value;
use std::collections::HashMap;

/// The part of Melbourne the OpenStreetMap extract covers, as `west,south,east,north`.
pub const EXTENT: &str = "144.60,-38.10,145.40,-37.45";
const SQUARES_PER_DEG: f64 = 200.0;

pub struct Area {
    pub properties: Value,
    /// Edges of the area and of any holes in it.
    pub rings: Vec<Vec<LatLon>>,
    bbox: BoundingBox,
}

impl Area {
    pub fn contains(&self, p: LatLon) -> bool {
        self.bbox.contains(p) && self.rings.iter().filter(|r| point_in_polygon(p, r)).count() % 2 == 1
    }

    pub fn text(&self, field: &str) -> &str {
        self.properties[field].as_str().unwrap_or("")
    }
}

pub struct Areas {
    pub list: Vec<Area>,
    squares: HashMap<(i32, i32), Vec<u32>>,
}

fn square(p: LatLon) -> (i32, i32) {
    ((p.lat * SQUARES_PER_DEG).floor() as i32, (p.lon * SQUARES_PER_DEG).floor() as i32)
}

impl Areas {
    pub fn new(list: Vec<Area>) -> Self {
        let mut squares: HashMap<(i32, i32), Vec<u32>> = HashMap::new();
        for (i, a) in list.iter().enumerate() {
            let (lo, hi) =
                (square(LatLon::new(a.bbox.min_lat, a.bbox.min_lon)), square(LatLon::new(a.bbox.max_lat, a.bbox.max_lon)));
            for y in lo.0..=hi.0 {
                for x in lo.1..=hi.1 {
                    squares.entry((y, x)).or_default().push(i as u32);
                }
            }
        }
        Self { list, squares }
    }

    /// Areas containing `p`.
    pub fn at(&self, p: LatLon) -> impl Iterator<Item = (usize, &Area)> {
        let near = self.squares.get(&square(p)).into_iter().flatten();
        near.map(|&i| (i as usize, &self.list[i as usize])).filter(move |(_, a)| a.contains(p))
    }

    /// Polygons and multipolygons of a GeoJSON collection in longitude and latitude.
    pub fn from_geojson(raw: &[u8]) -> Result<Self> {
        Ok(Self::new(read_geojson(raw)?.0))
    }

    /// Every feature of an ArcGIS layer inside [`EXTENT`], page by page.
    pub fn from_service(inputs: &Inputs, layer: &str, fields: &str, days: i64) -> Result<Self> {
        const PAGE: usize = 1000;
        let (mut list, mut seen) = (Vec::new(), 0);
        loop {
            let url = format!(
                "{layer}/query?where=1%3D1&outFields={fields}&geometry={EXTENT}&geometryType=esriGeometryEnvelope\
                 &inSR=4326&outSR=4326&geometryPrecision=5&maxAllowableOffset=0.00005&f=geojson\
                 &resultRecordCount={PAGE}&resultOffset={}",
                seen
            );
            let (page, answered) = read_geojson(&inputs.fetch(&url, days, "\"features\"")?.bytes)?;
            seen += answered;
            list.extend(page);
            if answered < PAGE {
                return Ok(Self::new(list));
            }
            ensure!(seen < 50 * PAGE, "{layer} never ends");
        }
    }
}

/// Usable areas, and how many features there were with or without a shape.
fn read_geojson(raw: &[u8]) -> Result<(Vec<Area>, usize)> {
    let mut json: Value = serde_json::from_slice(raw).context("not GeoJSON")?;
    if let Some(e) = json.get("error") {
        anyhow::bail!("the map service answered with an error: {}", e["message"].as_str().unwrap_or("unknown"));
    }
    let features = json["features"].as_array_mut().context("no features")?;
    let ring = |v: &Value| -> Vec<LatLon> {
        let point = |p: &Value| Some(LatLon::new(p.get(1)?.as_f64()?, p.get(0)?.as_f64()?));
        let mut r: Vec<LatLon> = v.as_array().into_iter().flatten().filter_map(point).collect();
        if r.len() > 1 && r.first() == r.last() {
            r.pop();
        }
        r
    };
    let count = features.len();
    let mut out = Vec::with_capacity(count);
    for f in features {
        let g = &f["geometry"];
        let parts = g["coordinates"].as_array().into_iter().flatten();
        let mut rings: Vec<Vec<LatLon>> = match g["type"].as_str() {
            Some("Polygon") => parts.map(ring).collect(),
            Some("MultiPolygon") => parts.flat_map(|p| p.as_array().into_iter().flatten()).map(ring).collect(),
            _ => continue,
        };
        rings.retain(|r| r.len() >= 3);
        if !rings.is_empty() {
            let all: Vec<LatLon> = rings.iter().flatten().copied().collect();
            out.push(Area { bbox: BoundingBox::from_points(&all), rings, properties: f["properties"].take() });
        }
    }
    Ok((out, count))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holes_and_separate_parts_are_respected() {
        let json = r#"{"features":[
          {"properties":{"N":"ring"},"geometry":{"type":"Polygon","coordinates":[
            [[145.0,-37.9],[145.1,-37.9],[145.1,-37.8],[145.0,-37.8],[145.0,-37.9]],
            [[145.04,-37.86],[145.06,-37.86],[145.06,-37.84],[145.04,-37.84],[145.04,-37.86]]]}},
          {"properties":{"N":"two"},"geometry":{"type":"MultiPolygon","coordinates":[
            [[[145.2,-37.9],[145.21,-37.9],[145.21,-37.89],[145.2,-37.89]]],
            [[[145.3,-37.9],[145.31,-37.9],[145.31,-37.89],[145.3,-37.89]]]]}},
          {"properties":{},"geometry":null}]}"#;
        let areas = Areas::from_geojson(json.as_bytes()).unwrap();
        assert_eq!((areas.list.len(), read_geojson(json.as_bytes()).unwrap().1), (2, 3), "paging counts empty shapes too");
        let names = |lat, lon| areas.at(LatLon::new(lat, lon)).map(|(_, a)| a.text("N").to_owned()).collect::<Vec<_>>();
        assert_eq!(names(-37.81, 145.01), ["ring"]);
        assert!(names(-37.85, 145.05).is_empty(), "inside the hole");
        assert_eq!(names(-37.895, 145.305), ["two"]);
        assert!(names(-37.895, 145.25).is_empty());
        assert!(Areas::from_geojson(br#"{"error":{"message":"busy"}}"#).is_err());
    }
}
