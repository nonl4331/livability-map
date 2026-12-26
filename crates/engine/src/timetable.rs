//! Timetabled public transport: lines, individual trips, and the search over them.
//!
//! Commutes are trips *to* an anchor, so the search runs backwards: for each arrival deadline
//! between 8 and 9 am it finds the latest departure from every stop (reverse RAPTOR). The time
//! shown for a stop is the median over the distinct departures found, which is what a journey
//! planner shows to someone who checks the timetable before leaving.

use crate::geo::LatLon;
use crate::routing::{TransitMode, TransitStop};
use crate::streets::StreetGraph;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

/// Times are tenths of a minute after midnight, which keeps a day within `u16`.
pub const TICKS_PER_MIN: i32 = 10;
/// Trips running within these hours are enough for any commute the search can find.
pub const WINDOW_TICKS: (u16, u16) = (5 * 600 + 300, 9 * 600 + 50);
const FIRST_ARRIVAL_MIN: i32 = 8 * 60;
const LAST_ARRIVAL_MIN: i32 = 9 * 60;
/// Vehicles ridden in one journey, at most.
const MAX_RIDES: usize = 3;
/// A change of vehicle must save at least this much, or people stay on (or walk).
const CHANGE_WORTH_TICKS: i32 = 2 * TICKS_PER_MIN;
pub const WALK_M_PER_MIN: f32 = 78.0;
/// Streets are longer than the straight line by about this much on foot.
pub const WALK_DETOUR: f32 = 1.22;
/// Furthest walk between the anchor and a stop, in street metres.
pub const MAX_ANCHOR_WALK_M: f32 = 1_800.0;
const M_PER_DEG: f64 = 111_195.0;
const COS_MELBOURNE: f64 = 0.7899;

/// One line as passengers know it: `Bus 246`, `Tram 96`, `Lilydale Line`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransitLine {
    pub mode: TransitMode,
    /// Route number, or the line's name for trains.
    pub short: String,
    /// Where it runs: `Elsternwick - Clifton Hill`.
    pub description: String,
    /// Typical gap between services in one direction, 7-9 am and 10 am-3 pm on a weekday.
    pub peak_gap_min: Option<f32>,
    pub day_gap_min: Option<f32>,
    /// The same between 9 pm and midnight.
    #[serde(default)]
    pub night_gap_min: Option<f32>,
    /// Path on the ground, one entry per branch or variant.
    pub shapes: Vec<Vec<LatLon>>,
}

impl TransitLine {
    pub fn label(&self) -> String {
        match self.mode {
            TransitMode::Train => self.short.clone(),
            mode => format!("{} {}", mode.label(), self.short),
        }
    }

    /// A point halfway along the main path, for flying to the line.
    pub fn midpoint(&self) -> LatLon {
        let path = self.shapes.iter().max_by_key(|s| s.len());
        path.and_then(|p| p.get(p.len() / 2)).copied().unwrap_or(LatLon::new(-37.8136, 144.9631))
    }

    pub fn frequency_text(&self) -> String {
        // Less than one service every hour and a half is not something to plan around.
        let gap = |g: Option<f32>| g.filter(|g| *g <= 90.0).map(|g| format!("{:.0}", g.round().max(1.0)));
        match (gap(self.peak_gap_min), gap(self.day_gap_min)) {
            (Some(p), Some(d)) if p == d => format!("every {p} min"),
            (Some(p), Some(d)) => format!("every {p} min peak, {d} daytime"),
            (Some(p), None) => format!("every {p} min, peak only"),
            (None, Some(d)) => format!("every {d} min, daytime only"),
            (None, None) => "few services".into(),
        }
    }
}

/// Trips of one line that call at the same stops. No trip overtakes another within a pattern.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TripPattern {
    pub line: u32,
    pub stops: Vec<u32>,
    pub can_board: Vec<bool>,
    pub can_alight: Vec<bool>,
    /// Trip after trip, earliest first, one value per stop.
    pub arr: Vec<u16>,
    pub dep: Vec<u16>,
}

impl TripPattern {
    pub fn trips(&self) -> usize {
        self.arr.len() / self.stops.len().max(1)
    }

    /// Latest trip arriving at stop position `pos` no later than `limit`.
    fn latest_arriving(&self, pos: usize, limit: i32) -> Option<usize> {
        let n = self.stops.len();
        let (mut lo, mut hi) = (0, self.trips());
        while lo < hi {
            let mid = (lo + hi) / 2;
            if i32::from(self.arr[mid * n + pos]) <= limit { lo = mid + 1 } else { hi = mid }
        }
        lo.checked_sub(1)
    }
}

/// Split trips with the same stops into groups in which none overtakes another.
pub fn build_patterns(
    line: u32,
    stops: &[u32],
    can_board: &[bool],
    can_alight: &[bool],
    mut trips: Vec<Vec<(u16, u16)>>,
) -> Vec<TripPattern> {
    trips.sort_unstable();
    trips.dedup();
    let mut groups: Vec<Vec<Vec<(u16, u16)>>> = Vec::new();
    for trip in trips {
        let fits = |g: &Vec<Vec<(u16, u16)>>| {
            g.last().is_some_and(|last| last.iter().zip(&trip).all(|(a, b)| a.0 <= b.0 && a.1 <= b.1))
        };
        match groups.iter_mut().find(|g| fits(g)) {
            Some(g) => g.push(trip),
            None => groups.push(vec![trip]),
        }
    }
    groups
        .into_iter()
        .map(|g| TripPattern {
            line,
            stops: stops.to_vec(),
            can_board: can_board.to_vec(),
            can_alight: can_alight.to_vec(),
            arr: g.iter().flatten().map(|t| t.0).collect(),
            dep: g.iter().flatten().map(|t| t.1).collect(),
        })
        .collect()
}

/// Metres on foot between two points. Flat-earth maths: within 0.1% across Melbourne.
pub fn walk_m(a: LatLon, b: LatLon) -> f32 {
    crow_m(a, b) * WALK_DETOUR
}

fn crow_m(a: LatLon, b: LatLon) -> f32 {
    let dy = (a.lat - b.lat) * M_PER_DEG;
    let dx = (a.lon - b.lon) * M_PER_DEG * COS_MELBOURNE;
    (dx * dx + dy * dy).sqrt() as f32
}

/// Furthest walk when changing at a stop, in street metres.
fn change_reach_m(mode: TransitMode) -> f32 {
    if mode == TransitMode::Train { 650.0 } else { 450.0 }
}

/// Walks between nearby stops along real streets, `(other stop, minutes)`. `entrances` are the
/// street corners each stop is reached from.
pub fn build_street_transfers(
    stops: &[TransitStop],
    entrances: &[Vec<(u32, f32)>],
    streets: &StreetGraph,
) -> Vec<Vec<(u32, f32)>> {
    let mut stops_at: Vec<(u32, u32, f32)> = entrances
        .iter()
        .enumerate()
        .flat_map(|(s, list)| list.iter().map(move |&(node, m)| (node, s as u32, m)))
        .collect();
    stops_at.sort_unstable_by_key(|x| (x.0, x.1));
    stops
        .par_iter()
        .enumerate()
        .map(|(i, s)| {
            let mut found: Vec<(u32, f32)> = Vec::new();
            streets.walk_nearby(&entrances[i], 650.0, |node, m| {
                let from = stops_at.partition_point(|x| x.0 < node);
                for &(_, t, extra) in stops_at[from..].iter().take_while(|x| x.0 == node) {
                    let reach = change_reach_m(s.mode).max(change_reach_m(stops[t as usize].mode));
                    if t as usize != i && m + extra <= reach {
                        found.push((t, (m + extra) / WALK_M_PER_MIN));
                    }
                }
            });
            found.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
            found.dedup_by_key(|x| x.0);
            found
        })
        .collect()
}

/// Walks between nearby stops when no street data is at hand, `(other stop, minutes)`.
pub fn build_transfers(stops: &[TransitStop]) -> Vec<Vec<(u32, f32)>> {
    let mut by_lat: Vec<u32> = (0..stops.len() as u32).collect();
    by_lat.sort_by(|a, b| stops[*a as usize].coord.lat.total_cmp(&stops[*b as usize].coord.lat));
    let band = 650.0 / M_PER_DEG;
    stops
        .par_iter()
        .enumerate()
        .map(|(i, s)| {
            let from = by_lat.partition_point(|&j| stops[j as usize].coord.lat < s.coord.lat - band);
            by_lat[from..]
                .iter()
                .take_while(|&&j| stops[j as usize].coord.lat <= s.coord.lat + band)
                .filter(|&&j| j as usize != i)
                .filter_map(|&j| {
                    let t = &stops[j as usize];
                    let m = walk_m(s.coord, t.coord);
                    (m <= change_reach_m(s.mode).max(change_reach_m(t.mode))).then_some((j, m / WALK_M_PER_MIN))
                })
                .collect()
        })
        .collect()
}

/// Part of a journey spent on one vehicle.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Ride {
    pub line: u32,
    pub from: u32,
    pub to: u32,
    pub minutes: f32,
}

/// Best journeys from every stop to one anchor.
#[derive(Debug, Clone, Default)]
pub struct StopTimes {
    /// Door-to-anchor minutes from each stop, including waiting; infinite if out of reach.
    pub minutes: Vec<f32>,
    pub rides: Vec<Vec<Ride>>,
    access: AccessGrid,
}

#[derive(Debug, Clone, Copy)]
enum Step {
    None,
    /// Walk to the anchor.
    Finish,
    Walk(u32),
    Ride { line: u32, to: u32, ticks: u16 },
}

/// Time to be at a stop before the vehicle leaves; stations take longer to walk through.
fn boarding_ticks(mode: TransitMode) -> i32 {
    match mode {
        TransitMode::Train => 2 * TICKS_PER_MIN,
        TransitMode::Tram | TransitMode::Bus => TICKS_PER_MIN,
    }
}

/// Latest time (ticks) to be at each stop and still reach the anchor by `deadline`; -1 if never.
fn latest_departures(
    stops: &[TransitStop],
    patterns: &[&TripPattern],
    transfers: &[Vec<(u32, f32)>],
    near_anchor: &[(u32, i32)],
    deadline: i32,
) -> (Vec<i32>, Vec<Step>) {
    let n = stops.len();
    let mut latest = vec![-1i32; n];
    let mut step = vec![Step::None; n];
    let mut marked = vec![false; n];
    for &(s, walk) in near_anchor {
        latest[s as usize] = deadline - walk;
        step[s as usize] = Step::Finish;
        marked[s as usize] = true;
    }
    for ride in 0..MAX_RIDES {
        let before = latest.clone();
        let mut next = vec![false; n];
        let mut ridden: Vec<u32> = Vec::new();
        for p in patterns {
            let len = p.stops.len();
            // The trip being ridden, and where to get off it.
            let mut on: Option<(usize, usize)> = None;
            for pos in (0..len).rev() {
                let s = p.stops[pos] as usize;
                if let Some((trip, off)) = on
                    && p.can_board[pos]
                {
                    let dep = p.dep[trip * len + pos];
                    let be_there = i32::from(dep) - boarding_ticks(stops[s].mode);
                    let worth = if ride > 0 && latest[s] >= 0 { CHANGE_WORTH_TICKS } else { 0 };
                    if be_there > latest[s] + worth {
                        latest[s] = be_there;
                        let ticks = p.arr[trip * len + off].saturating_sub(dep);
                        step[s] = Step::Ride { line: p.line, to: p.stops[off], ticks };
                        if !next[s] {
                            next[s] = true;
                            ridden.push(s as u32);
                        }
                    }
                }
                if marked[s]
                    && p.can_alight[pos]
                    && let Some(trip) = p.latest_arriving(pos, before[s])
                    && on.is_none_or(|(t, _)| trip > t)
                {
                    on = Some((trip, pos));
                }
            }
        }
        if ridden.is_empty() {
            break;
        }
        for &s in &ridden {
            let from = latest[s as usize];
            for &(t, walk) in &transfers[s as usize] {
                let be_there = from - (walk * TICKS_PER_MIN as f32).ceil() as i32;
                if be_there > latest[t as usize] {
                    latest[t as usize] = be_there;
                    step[t as usize] = Step::Walk(s);
                    next[t as usize] = true;
                }
            }
        }
        marked = next;
    }
    (latest, step)
}

/// Stops within a walk of the anchor by straight line, `(stop, minutes)`; if there are none, the
/// closest one within 10 km.
pub fn stops_near(anchor: LatLon, stops: &[TransitStop]) -> Vec<(u32, f32)> {
    let mut near: Vec<(u32, f32)> = Vec::new();
    let mut closest: Option<(f32, u32)> = None;
    for (i, s) in stops.iter().enumerate() {
        let m = walk_m(anchor, s.coord);
        if m <= MAX_ANCHOR_WALK_M {
            near.push((i as u32, m / WALK_M_PER_MIN));
        }
        if closest.is_none_or(|(best, _)| m < best) {
            closest = Some((m, i as u32));
        }
    }
    if near.is_empty()
        && let Some((m, i)) = closest
        && m < 10_000.0
    {
        near.push((i, m / WALK_M_PER_MIN));
    }
    near
}

/// Best journeys from every stop to an anchor that is `near` some stops (minutes' walk each).
pub fn stop_times_to(
    near: &[(u32, f32)],
    stops: &[TransitStop],
    patterns: &[&TripPattern],
    transfers: &[Vec<(u32, f32)>],
) -> StopTimes {
    let near: Vec<(u32, i32)> =
        near.iter().map(|&(s, min)| (s, (min * TICKS_PER_MIN as f32).round() as i32)).collect();

    let runs: Vec<(i32, Vec<i32>, Vec<Step>)> = (FIRST_ARRIVAL_MIN..=LAST_ARRIVAL_MIN)
        .into_par_iter()
        .map(|min| {
            let deadline = min * TICKS_PER_MIN;
            let (latest, step) = latest_departures(stops, patterns, transfers, &near, deadline);
            (deadline, latest, step)
        })
        .collect();

    let (minutes, rides): (Vec<f32>, Vec<Vec<Ride>>) = (0..stops.len())
        .into_par_iter()
        .map(|s| {
            // Each new departure first appears at the deadline it can just meet, so that deadline
            // minus the departure is the journey without idle time at the end. The first run is
            // the exception: its departure may have arrived well before 8.
            let mut found: Vec<(i32, usize)> = Vec::new();
            for (k, (deadline, latest, _)) in runs.iter().enumerate() {
                let is_new = k == 0 || latest[s] != runs[k - 1].1[s];
                if latest[s] >= 0 && is_new {
                    found.push((deadline - latest[s], k));
                }
            }
            if found.len() > 1 && found[0].1 == 0 {
                found.remove(0);
            }
            if found.is_empty() {
                return (f32::INFINITY, Vec::new());
            }
            found.sort_unstable();
            let (ticks, k) = found[(found.len() - 1) / 2];
            (ticks as f32 / TICKS_PER_MIN as f32, follow(&runs[k].2, s as u32))
        })
        .unzip();
    StopTimes { minutes, rides, access: AccessGrid::default() }
}

fn follow(step: &[Step], start: u32) -> Vec<Ride> {
    let mut rides = Vec::new();
    let mut at = start;
    // Every step moves strictly later in time, so this ends; the limit only guards against bugs.
    for _ in 0..4 * MAX_RIDES {
        match step[at as usize] {
            Step::Walk(to) => at = to,
            Step::Ride { line, to, ticks } => {
                rides.push(Ride { line, from: at, to, minutes: f32::from(ticks) / TICKS_PER_MIN as f32 });
                at = to;
            }
            Step::Finish | Step::None => break,
        }
    }
    rides
}

impl StopTimes {
    /// Speed up [`Self::from_point`], which is only needed where there is no street data.
    pub fn index_access(&mut self, stops: &[TransitStop]) {
        self.access = AccessGrid::build(stops, &self.minutes);
    }

    /// Fastest way from `pt`: walk to a stop, then follow its journey. `(minutes, stop)`.
    pub fn from_point(&self, stops: &[TransitStop], pt: LatLon) -> (f32, Option<usize>) {
        let mut best = (f32::INFINITY, None);
        let mut consider = |s: usize| {
            let total = self.minutes[s] + walk_m(stops[s].coord, pt) / WALK_M_PER_MIN;
            if total < best.0 {
                best = (total, Some(s));
            }
        };
        match self.access.candidates(pt) {
            Some(list) => list.iter().for_each(|&s| consider(s as usize)),
            None => (0..stops.len()).for_each(consider),
        }
        best
    }
}

/// For each square of a grid, the only stops that can be the best one for a point inside it.
#[derive(Debug, Clone, Default)]
struct AccessGrid {
    cells: Vec<Vec<u32>>,
}

impl AccessGrid {
    const SOUTH_WEST: LatLon = LatLon { lat: -38.00, lon: 144.73 };
    const SIDE: usize = 100;
    const CELL_LAT: f64 = 0.0037;
    const CELL_LON: f64 = 0.0047;

    fn build(stops: &[TransitStop], minutes: &[f32]) -> Self {
        let reachable: Vec<u32> = (0..stops.len() as u32).filter(|&s| minutes[s as usize].is_finite()).collect();
        let cells = (0..Self::SIDE * Self::SIDE)
            .into_par_iter()
            .map(|c| {
                let (row, col) = ((c / Self::SIDE) as f64, (c % Self::SIDE) as f64);
                let corner = |r: f64, k: f64| {
                    LatLon::new(Self::SOUTH_WEST.lat + r * Self::CELL_LAT, Self::SOUTH_WEST.lon + k * Self::CELL_LON)
                };
                let centre = corner(row + 0.5, col + 0.5);
                let slack = walk_m(centre, corner(row, col)) / WALK_M_PER_MIN + 0.01;
                let at_centre: Vec<(f32, u32)> = reachable
                    .iter()
                    .map(|&s| (minutes[s as usize] + walk_m(stops[s as usize].coord, centre) / WALK_M_PER_MIN, s))
                    .collect();
                let best = at_centre.iter().map(|t| t.0).fold(f32::INFINITY, f32::min);
                // Anywhere in the square each total is within `slack` of its value at the centre.
                at_centre.into_iter().filter(|t| t.0 <= best + 2.0 * slack).map(|t| t.1).collect()
            })
            .collect();
        Self { cells }
    }

    fn candidates(&self, pt: LatLon) -> Option<&[u32]> {
        let row = (pt.lat - Self::SOUTH_WEST.lat) / Self::CELL_LAT;
        let col = (pt.lon - Self::SOUTH_WEST.lon) / Self::CELL_LON;
        let inside = |v: f64| v >= 0.0 && v < Self::SIDE as f64;
        if !inside(row) || !inside(col) {
            return None;
        }
        self.cells.get(row as usize * Self::SIDE + col as usize).map(Vec::as_slice)
    }
}

/// Everything read from the published timetable, as stored in `melbourne.db`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Timetable {
    /// Last day the published timetable covers (Unix seconds).
    pub valid_until: i64,
    pub stops: Vec<TransitStop>,
    pub lines: Vec<TransitLine>,
    pub patterns: Vec<TripPattern>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stop(name: &str, mode: TransitMode, lat: f64, lon: f64) -> TransitStop {
        TransitStop { id: name.into(), name: name.into(), mode, lines: Vec::new(), coord: LatLon::new(lat, lon), step_free: None }
    }

    fn at(h: u16, m: u16) -> (u16, u16) {
        ((h * 60 + m) * 10, (h * 60 + m) * 10)
    }

    #[test]
    fn uses_real_departures_direction_and_changes() {
        let stops = vec![
            stop("Home", TransitMode::Bus, -37.900, 145.100),
            stop("Station bus stop", TransitMode::Bus, -37.880, 145.080),
            stop("Station", TransitMode::Train, -37.8802, 145.0802),
            stop("City", TransitMode::Train, -37.8183, 144.9671),
        ];
        let both = [true, true];
        let mut patterns = build_patterns(
            0,
            &[0, 1],
            &both,
            &both,
            (0..6).map(|i| vec![at(7, i * 20 % 60), at(7, i * 20 % 60 + 10)]).collect(),
        );
        // Train leaves 5 minutes after each bus arrives and takes 20 minutes.
        patterns.extend(build_patterns(
            1,
            &[2, 3],
            &both,
            &both,
            (0..18).map(|i| vec![at(7 + (15 + i * 10) / 60, (15 + i * 10) % 60), at(7 + (35 + i * 10) / 60, (35 + i * 10) % 60)]).collect(),
        ));
        let transfers = build_transfers(&stops);
        let patterns: Vec<&TripPattern> = patterns.iter().collect();
        let r = stop_times_to(&stops_near(stops[3].coord, &stops), &stops, &patterns, &transfers);
        // The last bus is 7:40, train 7:55, arriving 8:15; one minute to board the bus.
        assert!((r.minutes[0] - 36.0).abs() < 0.11, "{}", r.minutes[0]);
        assert_eq!(r.rides[0].iter().map(|x| x.line).collect::<Vec<_>>(), [0, 1]);
        assert!((r.minutes[2] - 22.0).abs() < 0.11, "{}", r.minutes[2]);
        // Nothing runs outward, so the station is out of reach from the city.
        let back = stop_times_to(&stops_near(stops[0].coord, &stops), &stops, &patterns, &transfers);
        assert!(back.minutes[3].is_infinite());
    }

    #[test]
    fn overtaking_trips_are_kept_apart_and_duplicates_dropped() {
        let slow = vec![at(8, 0), at(8, 30)];
        let fast = vec![at(8, 5), at(8, 20)];
        let p = build_patterns(0, &[0, 1], &[true; 2], &[true; 2], vec![slow.clone(), fast, slow]);
        assert_eq!(p.iter().map(TripPattern::trips).collect::<Vec<_>>(), [1, 1]);
    }

    #[test]
    fn access_grid_never_changes_the_answer() {
        let stops: Vec<TransitStop> = (0..400)
            .map(|i| stop("s", TransitMode::Bus, -37.95 + f64::from(i % 20) * 0.013, 144.78 + f64::from(i / 20) * 0.018))
            .collect();
        let minutes: Vec<f32> = (0..400).map(|i| ((i * 37) % 71) as f32).collect();
        let grid = StopTimes {
            access: AccessGrid::build(&stops, &minutes),
            rides: vec![Vec::new(); 400],
            minutes,
        };
        for i in 0..2000 {
            let pt = LatLon::new(-37.96 + f64::from(i % 50) * 0.0057, 144.77 + f64::from(i / 50) * 0.0097);
            let brute = (0..400)
                .map(|s| grid.minutes[s] + walk_m(stops[s].coord, pt) / WALK_M_PER_MIN)
                .fold(f32::INFINITY, f32::min);
            assert_eq!(grid.from_point(&stops, pt).0, brute);
        }
    }
}
