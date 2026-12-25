//! Travel time to one place as a continuous surface over the whole region: a grid of minutes for
//! shading, and contour lines at round numbers.

use crate::anchors::TravelMode;
use crate::geo::{LatLon, WorldPoint, lat_lon_to_world, world_to_lat_lon};
use crate::routing::{RaptorResult, TransitNetwork};
use crate::streets::{Link, StreetGraph};
use rayon::prelude::*;
use std::collections::HashMap;

/// About 100 m on the ground at Melbourne.
const CELL_WORLD: f64 = 3.16e-6;
/// Ground further than this from a street (bay, reservoirs, big parks) is left blank.
const MAX_OFF_STREET_M: f32 = 300.0;
/// Contour pieces with fewer points than this are specks.
const MIN_CONTOUR_POINTS: usize = 14;

/// Colours from "here" to the time limit: dark and cool up close, fading out into the paper.
const RAMP: [[f32; 3]; 6] = [
    [0.17, 0.11, 0.33],
    [0.17, 0.29, 0.56],
    [0.12, 0.49, 0.58],
    [0.33, 0.68, 0.51],
    [0.75, 0.81, 0.42],
    [0.98, 0.92, 0.66],
];

/// Colour for a trip of `minutes` when the map is shaded up to `limit`. On a dark map the ramp runs
/// the other way, so that long trips fade into the background there too.
pub fn travel_time_rgb(minutes: f32, limit: f32, dark: bool) -> [u8; 3] {
    let t = (minutes / limit.max(1.0)).clamp(0.0, 1.0);
    let x = if dark { 1.0 - t } else { t } * (RAMP.len() - 1) as f32;
    let i = (x as usize).min(RAMP.len() - 2);
    std::array::from_fn(|c| ((RAMP[i][c] + (RAMP[i + 1][c] - RAMP[i][c]) * (x - i as f32)) * 255.0).round() as u8)
}

/// Where the cells of a surface are, and the street in front of each. Shared by all surfaces.
#[derive(Debug, Clone)]
pub struct SurfaceGrid {
    /// North-west corner.
    pub origin: WorldPoint,
    pub cols: usize,
    pub rows: usize,
    links: Option<Vec<Link>>,
}

impl SurfaceGrid {
    pub fn new(streets: Option<&StreetGraph>) -> Self {
        let (sw, ne) = streets.map_or(
            (LatLon::new(-37.99, 144.76), LatLon::new(-37.65, 145.18)),
            StreetGraph::bounds,
        );
        // The network can trail off along one long road; the city is within this box.
        let sw = LatLon::new(sw.lat.max(-38.10), sw.lon.max(144.55));
        let ne = LatLon::new(ne.lat.min(-37.45), ne.lon.min(145.45));
        let (a, b) = (lat_lon_to_world(LatLon::new(ne.lat, sw.lon)), lat_lon_to_world(LatLon::new(sw.lat, ne.lon)));
        let mut grid = Self {
            origin: a,
            cols: ((b.x - a.x) / CELL_WORLD).ceil().max(2.0) as usize,
            rows: ((b.y - a.y) / CELL_WORLD).ceil().max(2.0) as usize,
            links: None,
        };
        grid.links = streets.map(|s| {
            (0..grid.cols * grid.rows)
                .into_par_iter()
                .map(|i| s.link_within(grid.centre(i % grid.cols, i / grid.cols), MAX_OFF_STREET_M))
                .collect()
        });
        grid
    }

    fn centre(&self, col: usize, row: usize) -> LatLon {
        self.at(col as f64 + 0.5, row as f64 + 0.5)
    }

    fn at(&self, col: f64, row: f64) -> LatLon {
        world_to_lat_lon(WorldPoint::new(self.origin.x + col * CELL_WORLD, self.origin.y + row * CELL_WORLD))
    }

    /// North-west and south-east corners.
    pub fn corners(&self) -> (LatLon, LatLon) {
        (self.at(0.0, 0.0), self.at(self.cols as f64, self.rows as f64))
    }
}

/// Minutes to one anchor over a [`SurfaceGrid`], row by row from the north-west; NaN = no way there.
#[derive(Debug, Clone)]
pub struct TimeSurface {
    pub cols: usize,
    pub rows: usize,
    pub minutes: Vec<f32>,
}

impl TimeSurface {
    pub fn new(grid: &SurfaceGrid, network: &TransitNetwork, raptor: &RaptorResult, mode: TravelMode) -> Self {
        let (cols, rows) = (grid.cols, grid.rows);
        let raw: Vec<f32> = (0..cols * rows)
            .into_par_iter()
            .map(|i| {
                let pt = grid.centre(i % cols, i / cols);
                let min = network.minutes_at(raptor, mode, pt, grid.links.as_ref().map(|l| l[i]));
                if min.is_finite() { min } else { f32::NAN }
            })
            .collect();
        Self { cols, rows, minutes: smooth(&raw, cols, rows) }
    }

    /// Lines of equal travel time.
    pub fn contour(&self, grid: &SurfaceGrid, minutes: f32) -> Vec<Vec<LatLon>> {
        trace(&self.minutes, self.cols, self.rows, minutes)
            .into_iter()
            .filter(|line| line.len() >= MIN_CONTOUR_POINTS)
            .map(|line| line.into_iter().map(|[x, y]| grid.at(x + 0.5, y + 0.5)).collect())
            .collect()
    }
}

/// Average with the neighbours, leaving blanks blank: neighbouring cells can face streets that are
/// a long way apart on foot, which would otherwise show as speckle.
fn smooth(raw: &[f32], cols: usize, rows: usize) -> Vec<f32> {
    (0..raw.len())
        .into_par_iter()
        .map(|i| {
            if raw[i].is_nan() {
                return f32::NAN;
            }
            let (x, y) = (i % cols, i / cols);
            let (mut sum, mut weight) = (0.0, 0.0);
            for ny in y.saturating_sub(1)..(y + 2).min(rows) {
                for nx in x.saturating_sub(1)..(x + 2).min(cols) {
                    let v = raw[ny * cols + nx];
                    if !v.is_nan() {
                        let w = if nx == x && ny == y { 4.0 } else if nx == x || ny == y { 2.0 } else { 1.0 };
                        sum += w * v;
                        weight += w;
                    }
                }
            }
            sum / weight
        })
        .collect()
}

/// Marching squares over cell centres, with the pieces joined into lines of grid coordinates.
fn trace(v: &[f32], cols: usize, rows: usize, level: f32) -> Vec<Vec<[f64; 2]>> {
    // A crossing is named by the grid edge it sits on: cell * 2, plus 1 for downward edges.
    let point = |edge: usize| -> [f64; 2] {
        let (i, down) = (edge / 2, edge % 2 == 1);
        let j = if down { i + cols } else { i + 1 };
        let t = f64::from((level - v[i]) / (v[j] - v[i]));
        let (x, y) = ((i % cols) as f64, (i / cols) as f64);
        if down { [x, y + t] } else { [x + t, y] }
    };
    let mut joins: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut join = |a: usize, b: usize| {
        joins.entry(a).or_default().push(b);
        joins.entry(b).or_default().push(a);
    };
    for y in 0..rows.saturating_sub(1) {
        for x in 0..cols - 1 {
            let i = y * cols + x;
            let c = [v[i], v[i + 1], v[i + cols + 1], v[i + cols]];
            if c.iter().any(|m| m.is_nan()) {
                continue;
            }
            let inside = c.map(|m| m < level);
            // Top, right, bottom, left.
            let edges = [i * 2, (i + 1) * 2 + 1, (i + cols) * 2, i * 2 + 1];
            let cut: Vec<usize> = (0..4).filter(|&k| inside[k] != inside[(k + 1) % 4]).map(|k| edges[k]).collect();
            match cut[..] {
                [a, b] => join(a, b),
                [top, right, bottom, left] => {
                    let middle_inside = c.iter().sum::<f32>() / 4.0 < level;
                    if middle_inside == inside[0] {
                        join(top, right);
                        join(bottom, left);
                    } else {
                        join(top, left);
                        join(right, bottom);
                    }
                }
                _ => {}
            }
        }
    }
    // Follow open lines from their ends first, then whatever is left is closed.
    let mut starts: Vec<usize> = joins.keys().copied().collect();
    starts.sort_unstable_by_key(|e| (joins[e].len(), *e));
    let mut lines = Vec::new();
    for start in starts {
        let mut line = vec![start];
        let mut at = start;
        while let Some(next) = joins.get_mut(&at).and_then(Vec::pop) {
            let back = joins.get_mut(&next).expect("joins go both ways");
            let k = back.iter().position(|&b| b == at).expect("joins go both ways");
            back.swap_remove(k);
            line.push(next);
            at = next;
        }
        if line.len() > 1 {
            lines.push(line.into_iter().map(point).collect());
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contour_of_a_cone_is_one_closed_circle() {
        let (cols, rows) = (60, 50);
        let v: Vec<f32> =
            (0..cols * rows).map(|i| ((i % cols) as f32 - 30.0).hypot((i / cols) as f32 - 25.0)).collect();
        let lines = trace(&v, cols, rows, 12.3);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].first(), lines[0].last());
        assert!(lines[0].iter().all(|p| ((p[0] - 30.0).hypot(p[1] - 25.0) - 12.3).abs() < 0.05));
    }

    #[test]
    fn blanks_stay_blank_and_do_not_spread() {
        let mut v = vec![10.0; 25];
        v[12] = f32::NAN;
        let s = smooth(&v, 5, 5);
        assert!(s[12].is_nan() && s.iter().filter(|m| m.is_nan()).count() == 1 && s[11] == 10.0);
    }

    #[test]
    fn surface_grows_away_from_the_anchor() {
        let net = TransitNetwork::build_melbourne_default();
        let cbd = LatLon::new(-37.8136, 144.9631);
        let grid = SurfaceGrid::new(None);
        let raptor = net.compute_for_mode(cbd, TravelMode::Walk, crate::routing::ModeSet::ALL);
        let s = TimeSurface::new(&grid, &net, &raptor, TravelMode::Walk);
        assert_eq!(s.minutes.len(), grid.cols * grid.rows);
        let lines = s.contour(&grid, 15.0);
        assert_eq!(lines.len(), 1);
        for p in &lines[0] {
            let m = net.minutes_for_mode(&raptor, TravelMode::Walk, *p);
            assert!((m - 15.0).abs() < 1.5, "{m}");
        }
    }
}
