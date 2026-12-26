//! Heights from the Copernicus 30 m elevation model.
//!
//! The model shows the surface a radar satellite saw, treetops and roofs included. That is what
//! blocks a view; for the ground itself, a low value from the neighbourhood is used instead.

use crate::inputs::Inputs;
use anyhow::{Context, Result, ensure};
use livability_engine::geo::LatLon;
use rayon::prelude::*;
use std::io::Cursor;
use tiff::decoder::{Decoder, DecodingResult, Limits};

/// Cells per degree in both directions, and the north-west corner.
const PER_DEG: f64 = 3600.0;
const NORTH: f64 = -37.0;
const WEST: f64 = 144.0;
const SIDE: usize = 7200;
/// Only this window is prepared: rows and columns around Greater Melbourne.
const ROWS: std::ops::Range<usize> = 1500..4100;
const COLS: std::ops::Range<usize> = 1900..5200;

fn tile_url(south: u32, east: u32) -> String {
    let name = format!("Copernicus_DSM_COG_10_S{south}_00_E{east}_00_DEM");
    format!("https://copernicus-dem-30m.s3.amazonaws.com/{name}/{name}.tif")
}

pub struct Terrain {
    cols: usize,
    rows: usize,
    /// Top of whatever stands there, in metres.
    surface: Vec<f32>,
    ground: Vec<f32>,
}

fn decode(bytes: &[u8]) -> Result<(usize, usize, Vec<f32>)> {
    let mut d = Decoder::new(Cursor::new(bytes))?.with_limits(Limits::unlimited());
    let (w, h) = d.dimensions()?;
    match d.read_image()? {
        DecodingResult::F32(v) => Ok((w as usize, h as usize, v)),
        _ => anyhow::bail!("elevation file has an unexpected format"),
    }
}

impl Terrain {
    pub fn fetch(inputs: &Inputs) -> Result<Self> {
        let mut whole = vec![0.0f32; SIDE * SIDE];
        for (ty, south) in [38, 39].into_iter().enumerate() {
            for (tx, east) in [144, 145].into_iter().enumerate() {
                let resp = inputs.fetch(&tile_url(south, east), 3650, "II*")?;
                let (w, h, v) = decode(&resp.bytes).context("reading an elevation tile")?;
                ensure!(w == SIDE / 2 && h == SIDE / 2, "elevation tile is {w} by {h}");
                for y in 0..h {
                    let at = (ty * h + y) * SIDE + tx * w;
                    whole[at..at + w].copy_from_slice(&v[y * w..(y + 1) * w]);
                }
            }
        }
        let surface = ROWS.flat_map(|y| whole[y * SIDE + COLS.start..y * SIDE + COLS.end].iter().copied()).collect();
        Ok(Self::new(COLS.len(), ROWS.len(), surface))
    }

    pub fn new(cols: usize, rows: usize, surface: Vec<f32>) -> Self {
        // Low end of a 210 m neighbourhood, then an average to take the steps out.
        let around = |x: usize, y: usize, r: usize| {
            let (x0, x1) = (x.saturating_sub(r), (x + r).min(cols - 1));
            (y.saturating_sub(r)..=(y + r).min(rows - 1)).flat_map(move |y| (x0..=x1).map(move |x| y * cols + x))
        };
        let low: Vec<f32> = (0..cols * rows)
            .into_par_iter()
            .map(|i| {
                let mut v: Vec<f32> = around(i % cols, i / cols, 3).map(|j| surface[j]).collect();
                let k = v.len() / 4;
                *v.select_nth_unstable_by(k, f32::total_cmp).1
            })
            .collect();
        let ground = (0..cols * rows)
            .into_par_iter()
            .map(|i| {
                let (sum, n) = around(i % cols, i / cols, 2).fold((0.0, 0.0), |a, j| (a.0 + low[j], a.1 + 1.0));
                sum / n
            })
            .collect();
        Self { cols, rows, surface, ground }
    }

    /// Column and row of a point, with fractions.
    pub fn cell(&self, p: LatLon) -> [f32; 2] {
        [
            ((p.lon - WEST) * PER_DEG - COLS.start as f64) as f32,
            ((NORTH - p.lat) * PER_DEG - ROWS.start as f64) as f32,
        ]
    }

    fn sample(&self, from: &[f32], [x, y]: [f32; 2]) -> f32 {
        let (x, y) = (x - 0.5, y - 0.5);
        if x < 0.0 || y < 0.0 || x >= (self.cols - 1) as f32 || y >= (self.rows - 1) as f32 {
            return f32::NAN;
        }
        let (i, j) = (x as usize, y as usize);
        let (fx, fy) = (x - i as f32, y - j as f32);
        let at = |i: usize, j: usize| from[j * self.cols + i];
        (at(i, j) * (1.0 - fx) + at(i + 1, j) * fx) * (1.0 - fy) + (at(i, j + 1) * (1.0 - fx) + at(i + 1, j + 1) * fx) * fy
    }

    pub fn ground(&self, p: LatLon) -> f32 {
        self.sample(&self.ground, self.cell(p))
    }

    /// Metres to the furthest land visible in each of `directions`, from `eye_m` above the ground.
    pub fn sight_lines(&self, p: LatLon, eye_m: f32, directions: usize) -> Vec<f32> {
        const CELL_M: f32 = 30.9;
        const FURTHEST_M: f32 = 15_000.0;
        /// What stands next door is the building itself and its trees, so rays start past it.
        const START_M: f32 = 75.0;
        /// Houses and street trees are flattened by the averaging inside each 30 m square, so every
        /// square stands at least this far above its ground.
        const CLUTTER_M: f32 = 6.5;
        let [x, y] = self.cell(p);
        let eye = self.sample(&self.ground, [x, y]) + eye_m;
        // East-west cells are narrower than north-south ones.
        let per_m = [1.0 / (CELL_M * 0.79), 1.0 / CELL_M];
        (0..directions)
            .map(|k| {
                let (sin, cos) = (std::f32::consts::TAU * k as f32 / directions as f32).sin_cos();
                let (mut d, mut horizon, mut seen) = (START_M, f32::NEG_INFINITY, 0.0);
                while d < FURTHEST_M {
                    let at = [x + sin * d * per_m[0], y - cos * d * per_m[1]];
                    let top = self.sample(&self.surface, at).max(self.sample(&self.ground, at) + CLUTTER_M);
                    if top.is_nan() {
                        break;
                    }
                    // The earth curves away, less a little for refraction.
                    let slope = (top - eye - d * d / 14_600_000.0) / d;
                    if slope >= horizon {
                        (horizon, seen) = (slope, d);
                    }
                    d += (d * 0.06).max(CELL_M);
                }
                seen
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 300 by 300 cells: flat, with a 60 m hill in the middle and a wall to its east.
    fn hill() -> Terrain {
        let n = 300;
        let surface = (0..n * n)
            .map(|i| {
                let (x, y) = ((i % n) as f32, (i / n) as f32);
                let d = (x - 150.0).hypot(y - 150.0);
                if (180.0..183.0).contains(&x) { 200.0 } else { (60.0 - d * 3.0).max(0.0) }
            })
            .collect();
        Terrain::new(n, n, surface)
    }

    fn at(t: &Terrain, x: f64, y: f64) -> LatLon {
        let p = LatLon::new(NORTH - (y + ROWS.start as f64) / PER_DEG, WEST + (x + COLS.start as f64) / PER_DEG);
        let c = t.cell(p);
        assert!((f64::from(c[0]) - x).abs() < 0.1 && (f64::from(c[1]) - y).abs() < 0.1);
        p
    }

    #[test]
    fn hilltops_see_far_except_through_walls() {
        let t = hill();
        // The averaged ground lies below a pointed summit, so look from a few floors up.
        let top = t.sight_lines(at(&t, 150.0, 150.0), 13.6, 4);
        let foot = t.sight_lines(at(&t, 120.0, 150.0), 6.0, 4);
        assert!(top[0] > 3_000.0 && top[2] > 3_000.0 && top[3] > 3_000.0, "{top:?}");
        assert!(top[1] < 1_000.0, "the wall blocks the east: {top:?}");
        assert!(foot[1] < 1_000.0, "the hill blocks the east: {foot:?}");
    }

    #[test]
    fn trees_and_roofs_do_not_count_as_ground() {
        let n = 60;
        let surface = (0..n * n).map(|i| if i % 3 == 0 { 25.0 } else { 10.0 }).collect();
        let t = Terrain::new(n, n, surface);
        assert!((t.ground(at(&t, 30.0, 30.0)) - 10.0).abs() < 0.01);
        assert!(t.ground(LatLon::new(-30.0, 145.0)).is_nan(), "outside the model");
    }
}
