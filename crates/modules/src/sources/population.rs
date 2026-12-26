//! How many people live in each suburb.
//!
//! The Bureau of Statistics publishes small statistical areas that do not follow suburb lines, so
//! residents are spread along the streets people live on and counted up again by suburb.

use super::areas::Areas;
use crate::inputs::Inputs;
use anyhow::{Result, ensure};
use livability_engine::geo::LatLon;
use livability_engine::streets::StreetKind;
use rayon::prelude::*;
use std::collections::HashMap;

const LAYER: &str = "https://plan-gis.mapshare.vic.gov.au/arcgis/rest/services/Planning/ABS_Population/MapServer/2";

const SQUARE_M: f64 = 200.0;

pub struct Population {
    pub by_suburb: Vec<f32>,
    squares: HashMap<(i32, i32), f32>,
}

fn square(p: LatLon) -> (i32, i32) {
    ((p.lat * 111_195.0 / SQUARE_M).floor() as i32, (p.lon * 87_800.0 / SQUARE_M).floor() as i32)
}

impl Population {
    /// Residents per square kilometre, over the square kilometre around `p`.
    pub fn density(&self, p: LatLon) -> f32 {
        let (y, x) = square(p);
        (y - 2..=y + 2).flat_map(|y| (x - 2..=x + 2).map(move |x| (y, x))).filter_map(|k| self.squares.get(&k)).sum()
    }
}

pub fn read(inputs: &Inputs) -> Result<Population> {
    let areas = Areas::from_service(inputs, LAYER, "SA2_NAME16%2CPOPJUNE2019", 365)?;
    ensure!(!areas.list.is_empty(), "no population figures");
    // Every ordinary street: (middle, statistical area, suburb, metres).
    let streets = inputs.streets;
    let homes: Vec<(LatLon, usize, Option<usize>, f32)> = streets
        .edges()
        .par_iter()
        .filter(|e| e.kind == StreetKind::Local as u8)
        .filter_map(|e| {
            let (a, b) = (streets.coord(e.a), streets.coord(e.b));
            let mid = LatLon::new((a.lat + b.lat) / 2.0, (a.lon + b.lon) / 2.0);
            Some((mid, areas.at(mid).next()?.0, inputs.suburbs.find_at(mid), e.metres))
        })
        .collect();
    let mut metres = vec![0.0f32; areas.list.len()];
    homes.iter().for_each(|h| metres[h.1] += h.3);
    let mut out = Population { by_suburb: vec![0.0; inputs.suburbs.len()], squares: HashMap::new() };
    for (at, area, suburb, m) in homes {
        let people = areas.list[area].properties["POPJUNE2019"].as_f64().unwrap_or(0.0) as f32 * m / metres[area];
        *out.squares.entry(square(at)).or_default() += people;
        if let Some(s) = suburb {
            out.by_suburb[s] += people;
        }
    }
    Ok(out)
}
