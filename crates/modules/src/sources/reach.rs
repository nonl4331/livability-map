//! Which train, tram and bus lines can be walked to from each street corner.

use crate::inputs::Spot;
use livability_engine::routing::{TransitMode, TransitNetwork};
use livability_engine::streets::StreetGraph;
use rayon::prelude::*;

/// People walk further to a train.
pub fn catchment_m(mode: TransitMode) -> f32 {
    if mode == TransitMode::Train { 960.0 } else { 640.0 }
}

pub struct LineReach {
    first: Vec<u32>,
    /// Line and metres on foot to its nearest stop, corner by corner.
    lines: Vec<(u32, f32)>,
}

impl LineReach {
    pub fn new(network: &TransitNetwork, streets: &StreetGraph) -> Self {
        let mut stops_of: Vec<Vec<usize>> = vec![Vec::new(); network.lines.len()];
        for (i, s) in network.stops.iter().enumerate() {
            s.lines.iter().for_each(|&l| stops_of[l as usize].push(i));
        }
        let mut found: Vec<(u32, u32, f32)> = stops_of
            .par_iter()
            .enumerate()
            .flat_map_iter(|(line, stops)| {
                let mode = network.lines[line].mode;
                let radius = if mode == TransitMode::Train { 80.0 } else { 0.0 };
                let doors: Vec<(u32, f32)> =
                    stops.iter().flat_map(|&s| streets.entrances(network.stops[s].coord, radius)).collect();
                let mut out = Vec::new();
                // The search may improve on a corner after first reaching it; the last report is best.
                streets.walk_nearby(&doors, catchment_m(mode), |n, m| out.push((n, line as u32, m)));
                out
            })
            .collect();
        found.par_sort_unstable_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)).then(a.2.total_cmp(&b.2)));
        found.dedup_by_key(|f| (f.0, f.1));
        let mut first = vec![0u32; streets.nodes() + 1];
        found.iter().for_each(|f| first[f.0 as usize + 1] += 1);
        for i in 1..first.len() {
            first[i] += first[i - 1];
        }
        Self { first, lines: found.into_iter().map(|f| (f.1, f.2)).collect() }
    }

    /// Lines in reach of a door, each with the metres to its nearest stop.
    pub fn at(&self, spot: &Spot) -> Vec<(u32, f32)> {
        let mut out: Vec<(u32, f32)> = spot
            .link
            .ends()
            .flat_map(|(n, extra)| {
                let range = self.first[n as usize] as usize..self.first[n as usize + 1] as usize;
                self.lines[range].iter().map(move |&(l, m)| (l, m + extra))
            })
            .collect();
        out.sort_unstable_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
        out.dedup_by_key(|x| x.0);
        out
    }
}
