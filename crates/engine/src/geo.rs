use serde::{Deserialize, Serialize};
use std::f64::consts::PI;

pub const MAX_MERCATOR_LAT: f64 = 85.051_128_78;
const EARTH_RADIUS_KM: f64 = 6_371.0088;

/// WGS84 geographic coordinate.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LatLon {
    pub lat: f64,
    pub lon: f64,
}

impl LatLon {
    pub const fn new(lat: f64, lon: f64) -> Self {
        Self { lat, lon }
    }
}

/// Normalized Web Mercator coordinate in `[0.0, 1.0]` on both axes.
/// `x = 0` is `-180°`, `x = 1` is `+180°`; `y = 0` is `+85.05°`, `y = 1` is `-85.05°`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WorldPoint {
    pub x: f64,
    pub y: f64,
}

impl WorldPoint {
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BoundingBox {
    pub min_lat: f64,
    pub max_lat: f64,
    pub min_lon: f64,
    pub max_lon: f64,
}

impl BoundingBox {
    pub fn contains(&self, pt: LatLon) -> bool {
        pt.lat >= self.min_lat
            && pt.lat <= self.max_lat
            && pt.lon >= self.min_lon
            && pt.lon <= self.max_lon
    }

    pub fn intersects(&self, other: &BoundingBox) -> bool {
        self.min_lat <= other.max_lat
            && self.max_lat >= other.min_lat
            && self.min_lon <= other.max_lon
            && self.max_lon >= other.min_lon
    }

    pub fn center(&self) -> LatLon {
        LatLon::new((self.min_lat + self.max_lat) * 0.5, (self.min_lon + self.max_lon) * 0.5)
    }

    pub fn from_points(pts: &[LatLon]) -> Self {
        let mut min_lat = f64::INFINITY;
        let mut max_lat = f64::NEG_INFINITY;
        let mut min_lon = f64::INFINITY;
        let mut max_lon = f64::NEG_INFINITY;
        for p in pts {
            min_lat = min_lat.min(p.lat);
            max_lat = max_lat.max(p.lat);
            min_lon = min_lon.min(p.lon);
            max_lon = max_lon.max(p.lon);
        }
        if !min_lat.is_finite() {
            return Self {
                min_lat: 0.0,
                max_lat: 0.0,
                min_lon: 0.0,
                max_lon: 0.0,
            };
        }
        Self {
            min_lat,
            max_lat,
            min_lon,
            max_lon,
        }
    }
}

/// Slippy map XYZ tile coordinate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TileCoord {
    pub z: u8,
    pub x: u32,
    pub y: u32,
}

impl TileCoord {
    pub const fn new(z: u8, x: u32, y: u32) -> Self {
        Self { z, x, y }
    }

    /// Flip Y to TMS convention (used by MBTiles).
    pub fn tms_y(&self) -> u32 {
        let max_y = (1u32 << self.z).saturating_sub(1);
        max_y.saturating_sub(self.y)
    }

    /// Normalized Web Mercator bounds `(min_x, min_y, max_x, max_y)` for this tile.
    pub fn world_bounds(&self) -> (f64, f64, f64, f64) {
        let n = (1u64 << self.z) as f64;
        let min_x = self.x as f64 / n;
        let min_y = self.y as f64 / n;
        let max_x = (self.x + 1) as f64 / n;
        let max_y = (self.y + 1) as f64 / n;
        (min_x, min_y, max_x, max_y)
    }
}

pub const MELBOURNE_CENTER: LatLon = LatLon::new(-37.8136, 144.9631);
pub const MELBOURNE_BBOX: BoundingBox = BoundingBox {
    min_lat: -38.50,
    max_lat: -37.40,
    min_lon: 144.33,
    max_lon: 145.88,
};

pub fn lat_lon_to_world(ll: LatLon) -> WorldPoint {
    let lat = ll.lat.clamp(-MAX_MERCATOR_LAT, MAX_MERCATOR_LAT);
    let x = (ll.lon + 180.0) / 360.0;
    let lat_rad = lat.to_radians();
    let y = (1.0 - (lat_rad.tan() + 1.0 / lat_rad.cos()).ln() / PI) * 0.5;
    WorldPoint::new(x, y)
}

pub fn world_to_lat_lon(wp: WorldPoint) -> LatLon {
    let lon = wp.x * 360.0 - 180.0;
    let n = PI * (1.0 - 2.0 * wp.y.clamp(0.0, 1.0));
    let lat = n.sinh().atan().to_degrees();
    LatLon::new(lat, lon)
}

/// Great-circle Haversine distance in kilometers.
pub fn haversine_km(a: LatLon, b: LatLon) -> f64 {
    let dlat = (b.lat - a.lat).to_radians();
    let dlon = (b.lon - a.lon).to_radians();
    let lat1 = a.lat.to_radians();
    let lat2 = b.lat.to_radians();
    let h = (dlat * 0.5).sin().powi(2) + lat1.cos() * lat2.cos() * (dlon * 0.5).sin().powi(2);
    2.0 * EARTH_RADIUS_KM * h.sqrt().min(1.0).asin()
}

/// Compass bearing in degrees `[0, 360)` from `from` toward `to` (0 = North, 90 = East).
pub fn initial_bearing_deg(from: LatLon, to: LatLon) -> f64 {
    let lat1 = from.lat.to_radians();
    let lat2 = to.lat.to_radians();
    let dlon = (to.lon - from.lon).to_radians();
    let y = dlon.sin() * lat2.cos();
    let x = lat1.cos() * lat2.sin() - lat1.sin() * lat2.cos() * dlon.cos();
    (y.atan2(x).to_degrees() + 360.0) % 360.0
}

/// Ray-casting point-in-polygon check in WGS84 `(lon, lat)` space.
pub fn point_in_polygon(pt: LatLon, poly: &[LatLon]) -> bool {
    let n = poly.len();
    if n < 3 {
        return false;
    }
    let mut inside = false;
    let mut j = n - 1;
    for i in 0..n {
        let pi = poly[i];
        let pj = poly[j];
        let intersects = ((pi.lat > pt.lat) != (pj.lat > pt.lat))
            && (pt.lon
                < (pj.lon - pi.lon) * (pt.lat - pi.lat) / (pj.lat - pi.lat + 1e-12) + pi.lon);
        if intersects {
            inside = !inside;
        }
        j = i;
    }
    inside
}

/// Compute average centroid of a simple polygon ring.
pub fn polygon_centroid(poly: &[LatLon]) -> LatLon {
    if poly.is_empty() {
        return LatLon::new(0.0, 0.0);
    }
    let mut sum_lat = 0.0;
    let mut sum_lon = 0.0;
    for p in poly {
        sum_lat += p.lat;
        sum_lon += p.lon;
    }
    let n = poly.len() as f64;
    LatLon::new(sum_lat / n, sum_lon / n)
}

/// Approximate polygon area in square meters using local equirectangular projection.
pub fn polygon_area_sqm(poly: &[LatLon]) -> f32 {
    if poly.len() < 3 {
        return 0.0;
    }
    let c = polygon_centroid(poly);
    let m_per_lat = 111_132.0;
    let m_per_lon = 111_320.0 * c.lat.to_radians().cos();
    let mut area2 = 0.0;
    let n = poly.len();
    for i in 0..n {
        let j = (i + 1) % n;
        let x1 = (poly[i].lon - c.lon) * m_per_lon;
        let y1 = (poly[i].lat - c.lat) * m_per_lat;
        let x2 = (poly[j].lon - c.lon) * m_per_lon;
        let y2 = (poly[j].lat - c.lat) * m_per_lat;
        area2 += x1 * y2 - x2 * y1;
    }
    (area2.abs() * 0.5) as f32
}

/// Triangulate an arbitrary (possibly concave) WGS84 polygon ring via `earcutr`
/// and return triangle vertex indices into `poly`.
pub fn triangulate_polygon_indices(poly: &[LatLon]) -> Vec<usize> {
    if poly.len() < 3 {
        return Vec::new();
    }
    let mut coords = Vec::with_capacity(poly.len() * 2);
    for p in poly {
        let wp = lat_lon_to_world(*p);
        coords.push(wp.x);
        coords.push(wp.y);
    }
    earcutr::earcut(&coords, &[], 2).unwrap_or_default()
}

/// Approximate distance from a point to a polyline segment in meters.
pub fn point_to_polyline_dist_m(pt: LatLon, line: &[LatLon]) -> f32 {
    if line.is_empty() {
        return f32::INFINITY;
    }
    if line.len() == 1 {
        return (haversine_km(pt, line[0]) * 1000.0) as f32;
    }
    let m_per_lat = 111_132.0;
    let m_per_lon = 111_320.0 * pt.lat.to_radians().cos();
    let mut best = f64::INFINITY;
    for w in line.windows(2) {
        let ax = (w[0].lon - pt.lon) * m_per_lon;
        let ay = (w[0].lat - pt.lat) * m_per_lat;
        let bx = (w[1].lon - pt.lon) * m_per_lon;
        let by = (w[1].lat - pt.lat) * m_per_lat;
        let dx = bx - ax;
        let dy = by - ay;
        let len_sq = dx * dx + dy * dy;
        let t = if len_sq > 1e-9 {
            ((-ax * dx - ay * dy) / len_sq).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let px = ax + t * dx;
        let py = ay + t * dy;
        let d = (px * px + py * py).sqrt();
        if d < best {
            best = d;
        }
    }
    best as f32
}

/// Generate a geographic circle ring around `center` at `radius_km` with `segments` points.
pub fn circle_ring(center: LatLon, radius_km: f64, segments: usize) -> Vec<LatLon> {
    let lat_deg = radius_km / 111.132;
    let lon_deg = radius_km / (111.320 * center.lat.to_radians().cos().max(0.1));
    (0..segments)
        .map(|i| {
            let theta = 2.0 * PI * (i as f64) / (segments as f64);
            LatLon::new(
                center.lat + lat_deg * theta.sin(),
                center.lon + lon_deg * theta.cos(),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mercator_roundtrip_melbourne() {
        let wp = lat_lon_to_world(MELBOURNE_CENTER);
        let back = world_to_lat_lon(wp);
        assert!((back.lat - MELBOURNE_CENTER.lat).abs() < 1e-6);
        assert!((back.lon - MELBOURNE_CENTER.lon).abs() < 1e-6);
    }

    #[test]
    fn haversine_cbd_to_st_kilda() {
        let cbd = LatLon::new(-37.8183, 144.9671);
        let st_kilda = LatLon::new(-37.8640, 144.9729);
        let dist = haversine_km(cbd, st_kilda);
        assert!(dist > 4.5 && dist < 5.6, "dist={dist}");
        let bearing = initial_bearing_deg(cbd, st_kilda);
        assert!(bearing > 165.0 && bearing < 185.0, "bearing={bearing}");
    }

    #[test]
    fn earcut_handles_concave_l_shape() {
        let l_shape = vec![
            LatLon::new(-37.8000, 144.9700),
            LatLon::new(-37.8000, 144.9710),
            LatLon::new(-37.8004, 144.9710),
            LatLon::new(-37.8004, 144.9704),
            LatLon::new(-37.8010, 144.9704),
            LatLon::new(-37.8010, 144.9700),
        ];
        let tris = triangulate_polygon_indices(&l_shape);
        assert_eq!(tris.len(), (l_shape.len() - 2) * 3);
        assert!(point_in_polygon(LatLon::new(-37.8002, 144.9702), &l_shape));
        assert!(!point_in_polygon(LatLon::new(-37.8008, 144.9708), &l_shape));
    }
}
