//! Ways into parks.

use crate::inputs::Inputs;
use livability_engine::geo::LatLon;
use livability_engine::streets::Seed;
use livability_engine::timetable::WALK_M_PER_MIN;
use livability_ingest::places::Places;

/// Where streets and paths meet the edge of every park of at least `min_hectares`. The label is
/// the park's position in `places.greens`.
pub fn gates(inputs: &Inputs, places: &Places, min_hectares: f32) -> Vec<Seed> {
    const EVERY_M: f64 = 40.0;
    const TO_PATH_M: f32 = 30.0;
    let mut out = Vec::new();
    for (i, g) in places.greens.iter().enumerate().filter(|(_, g)| g.hectares >= min_hectares) {
        for ring in &g.rings {
            for k in 0..ring.len() {
                let (a, b) = (ring[k], ring[(k + 1) % ring.len()]);
                let metres = ((b.lat - a.lat) * 111_195.0).hypot((b.lon - a.lon) * 87_800.0);
                let steps = (metres / EVERY_M).ceil().max(1.0) as u32;
                for s in 0..steps {
                    let t = f64::from(s) / f64::from(steps);
                    let p = LatLon::new(a.lat + t * (b.lat - a.lat), a.lon + t * (b.lon - a.lon));
                    let link = inputs.streets.link_within(p, TO_PATH_M);
                    out.extend(link.ends().map(|(n, m)| (n, m / WALK_M_PER_MIN, i as u32)));
                }
            }
        }
    }
    out
}
