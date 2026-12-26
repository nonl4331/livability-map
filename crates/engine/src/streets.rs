//! The street and path network, and searches over it.
//!
//! Every distance on foot, by bike or by car follows real streets, paths and bridges, so a river,
//! freeway or railway without a crossing costs the detour it costs in life. One search spreads out
//! from a set of starting points and prices every corner of the city at once; a building then only
//! has to look at the two ends of the street segment in front of it.

use crate::geo::{BoundingBox, LatLon};
use crate::storage::{load_compressed_blob, save_compressed_blob};
use crate::timetable::WALK_M_PER_MIN;
use anyhow::{Context, Result, ensure};
use bytemuck::{Pod, Zeroable};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::BinaryHeap;

const M_PER_DEG: f64 = 111_195.0;
const COS_MELBOURNE: f64 = 0.7899;
const ORIGIN: LatLon = LatLon { lat: -37.8136, lon: 144.9631 };
/// Side of the squares used to find the street nearest to a point.
const CELL_M: f32 = 120.0;
/// Points further than this from any street are not reachable.
const MAX_OFF_STREET_M: f32 = 1_000.0;

const STREETS_BLOB: &str = "street_network";
const STREETS_VERSION: u32 = 1;
const SUPERMARKETS_BLOB: &str = "supermarkets";

pub const WALK: u8 = 1;
/// Riding or driving from the first end to the second, and back.
pub const RIDE_OUT: u8 = 2;
pub const RIDE_BACK: u8 = 4;
pub const DRIVE_OUT: u8 = 8;
pub const DRIVE_BACK: u8 = 16;

/// Kinds of street, which decide the driving speed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum StreetKind {
    Path,
    Service,
    Local,
    Tertiary,
    Secondary,
    Primary,
    Trunk,
    Motorway,
}

/// Morning-peak driving speed in metres a minute, by [`StreetKind`], lights and queues included.
/// Assumed values, not measurements.
const DRIVE_M_PER_MIN: [f32; 8] = [80.0, 200.0, 420.0, 530.0, 570.0, 600.0, 730.0, 1130.0];
const RIDE_M_PER_MIN: f32 = 265.0;
/// Getting to the car, and parking.
const PARKING_MIN: f32 = 3.0;
const UNLOCK_MIN: f32 = 1.5;
/// Cars are left within this walk of the door.
const TO_CAR_MIN: f32 = 6.0;
/// Nothing beyond this is worth pricing.
const MAX_MINUTES: f32 = 240.0;

/// One straight piece of street between two nodes, with its length on the ground.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Pod, Zeroable)]
pub struct StreetEdge {
    pub a: u32,
    pub b: u32,
    pub metres: f32,
    pub kind: u8,
    pub flags: u8,
    /// How stressful it is to ride: 1 anyone would, 2 most adults, 3 confident riders, 4 few.
    /// Zero in networks saved before this was recorded.
    pub stress: u8,
    pub _pad: u8,
}

/// A street leaving a node; flags read from that node outward.
#[derive(Debug, Clone, Copy)]
struct Arc {
    to: u32,
    metres: f32,
    kind: u8,
    flags: u8,
    stress: u8,
}

/// How a point joins the network: metres on foot to both ends of the nearest walkable segment.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Link {
    a: u32,
    b: u32,
    a_m: f32,
    b_m: f32,
}

impl Link {
    /// Both ends of the segment with the metres to them; empty for [`Self::NONE`].
    pub fn ends(self) -> impl Iterator<Item = (u32, f32)> {
        [(self.a, self.a_m), (self.b, self.b_m)].into_iter().filter(|(n, _)| *n != u32::MAX)
    }

    /// For points with no street in reach.
    pub const NONE: Self = Self { a: u32::MAX, b: u32::MAX, a_m: f32::INFINITY, b_m: f32::INFINITY };
}

/// Minutes (or metres) from each node to the closest starting point, and which one that is.
#[derive(Debug, Clone, Default)]
pub struct Field {
    pub cost: Vec<f32>,
    pub from: Vec<u32>,
}

impl Field {
    pub const NOWHERE: u32 = u32::MAX;

    /// Cost at a point joined by `link`; `per_metre` converts its last few steps.
    pub fn at(&self, link: Link, per_metre: f32) -> (f32, u32) {
        if link.a == u32::MAX {
            return (f32::INFINITY, Self::NOWHERE);
        }
        let (a, b) = (link.a as usize, link.b as usize);
        let (ca, cb) = (self.cost[a] + link.a_m * per_metre, self.cost[b] + link.b_m * per_metre);
        if ca <= cb { (ca, self.from[a]) } else { (cb, self.from[b]) }
    }
}

/// A place to start from: node, cost already spent, and a label to report back.
pub type Seed = (u32, f32, u32);

#[derive(Debug, Clone, Default)]
pub struct StreetGraph {
    coords: Vec<LatLon>,
    /// Metres east and north of the CBD.
    xy: Vec<[f32; 2]>,
    edges: Vec<StreetEdge>,
    first: Vec<u32>,
    arcs: Vec<Arc>,
    grid: EdgeGrid,
}

/// Walkable edges bucketed into squares.
#[derive(Debug, Clone, Default)]
struct EdgeGrid {
    min: [i32; 2],
    cols: i32,
    rows: i32,
    first: Vec<u32>,
    edges: Vec<u32>,
}

fn to_xy(p: LatLon) -> [f32; 2] {
    [
        ((p.lon - ORIGIN.lon) * M_PER_DEG * COS_MELBOURNE) as f32,
        ((p.lat - ORIGIN.lat) * M_PER_DEG) as f32,
    ]
}

fn cell_of(xy: [f32; 2]) -> [i32; 2] {
    xy.map(|v| (v / CELL_M).floor() as i32)
}

fn gap(a: [f32; 2], b: [f32; 2]) -> f32 {
    (a[0] - b[0]).hypot(a[1] - b[1])
}

impl EdgeGrid {
    fn build(xy: &[[f32; 2]], edges: &[StreetEdge]) -> Self {
        let walkable = || edges.iter().enumerate().filter(|(_, e)| e.flags & WALK != 0);
        let cells = |e: &StreetEdge| {
            let (p, q) = (cell_of(xy[e.a as usize]), cell_of(xy[e.b as usize]));
            [p[0].min(q[0]), p[1].min(q[1]), p[0].max(q[0]), p[1].max(q[1])]
        };
        let mut range = [i32::MAX, i32::MAX, i32::MIN, i32::MIN];
        for (_, e) in walkable() {
            let c = cells(e);
            range = [range[0].min(c[0]), range[1].min(c[1]), range[2].max(c[2]), range[3].max(c[3])];
        }
        if range[0] > range[2] {
            return Self::default();
        }
        let min = [range[0], range[1]];
        let (cols, rows) = (range[2] - range[0] + 1, range[3] - range[1] + 1);
        let mut pairs: Vec<(u32, u32)> = Vec::new();
        for (i, e) in walkable() {
            let c = cells(e);
            for y in c[1]..=c[3] {
                for x in c[0]..=c[2] {
                    pairs.push((((y - min[1]) * cols + x - min[0]) as u32, i as u32));
                }
            }
        }
        let mut first = vec![0u32; (cols * rows) as usize + 1];
        for (c, _) in &pairs {
            first[*c as usize + 1] += 1;
        }
        for i in 1..first.len() {
            first[i] += first[i - 1];
        }
        let mut next = first.clone();
        let mut sorted = vec![0u32; pairs.len()];
        for (c, e) in pairs {
            sorted[next[c as usize] as usize] = e;
            next[c as usize] += 1;
        }
        Self { min, cols, rows, first, edges: sorted }
    }

    fn in_cell(&self, x: i32, y: i32) -> &[u32] {
        let (x, y) = (x - self.min[0], y - self.min[1]);
        if x < 0 || y < 0 || x >= self.cols || y >= self.rows {
            return &[];
        }
        let c = (y * self.cols + x) as usize;
        &self.edges[self.first[c] as usize..self.first[c + 1] as usize]
    }
}

/// Working memory for small searches, kept per thread so each one only clears what it touched.
#[derive(Default)]
struct Scratch {
    cost: Vec<f32>,
    touched: Vec<u32>,
}

thread_local! {
    static SCRATCH: RefCell<Scratch> = RefCell::default();
}

/// Heap key: cheapest first. Bits of non-negative floats sort like the floats.
fn key(cost: f32, node: u32) -> Reverse<u64> {
    Reverse(u64::from(cost.to_bits()) << 32 | u64::from(node))
}

fn unkey(k: Reverse<u64>) -> (f32, usize) {
    (f32::from_bits((k.0 >> 32) as u32), (k.0 & 0xFFFF_FFFF) as usize)
}

fn walk_cost(a: &Arc) -> f32 {
    if a.flags & WALK != 0 { a.metres / WALK_M_PER_MIN } else { f32::INFINITY }
}

/// Riding *towards* the start, so an arc is used against its direction. Bikes are pushed where
/// riding is not allowed.
fn ride_cost(a: &Arc) -> f32 {
    if a.flags & RIDE_BACK != 0 { a.metres / RIDE_M_PER_MIN } else { walk_cost(a) }
}

fn drive_cost(a: &Arc) -> f32 {
    if a.flags & DRIVE_BACK != 0 { a.metres / DRIVE_M_PER_MIN[usize::from(a.kind)] } else { f32::INFINITY }
}

impl StreetGraph {
    pub fn new(coords: Vec<LatLon>, edges: Vec<StreetEdge>) -> Self {
        let n = coords.len();
        let xy: Vec<[f32; 2]> = coords.iter().map(|&c| to_xy(c)).collect();
        let mut first = vec![0u32; n + 1];
        for e in &edges {
            first[e.a as usize + 1] += 1;
            first[e.b as usize + 1] += 1;
        }
        for i in 1..=n {
            first[i] += first[i - 1];
        }
        let mut next = first.clone();
        let mut arcs = vec![Arc { to: 0, metres: 0.0, kind: 0, flags: 0, stress: 0 }; edges.len() * 2];
        for e in &edges {
            let turned = e.flags & WALK
                | (e.flags & (RIDE_OUT | DRIVE_OUT)) << 1
                | (e.flags & (RIDE_BACK | DRIVE_BACK)) >> 1;
            for (from, to, flags) in [(e.a, e.b, e.flags), (e.b, e.a, turned)] {
                let slot = &mut next[from as usize];
                arcs[*slot as usize] = Arc { to, metres: e.metres, kind: e.kind, flags, stress: e.stress };
                *slot += 1;
            }
        }
        let grid = EdgeGrid::build(&xy, &edges);
        Self { coords, xy, edges, first, arcs, grid }
    }

    pub fn is_empty(&self) -> bool {
        self.edges.is_empty()
    }

    pub fn nodes(&self) -> usize {
        self.coords.len()
    }

    pub fn edge_count(&self) -> usize {
        self.edges.len()
    }

    pub fn save(&self, conn: &Connection) -> Result<()> {
        let coords: Vec<[i32; 2]> =
            self.coords.iter().map(|c| [(c.lat * 1e7).round() as i32, (c.lon * 1e7).round() as i32]).collect();
        let mut raw = (coords.len() as u64).to_le_bytes().to_vec();
        raw.extend_from_slice(bytemuck::cast_slice(&coords));
        raw.extend_from_slice(bytemuck::cast_slice(&self.edges));
        save_compressed_blob(conn, STREETS_BLOB, STREETS_VERSION, &raw)
    }

    /// `None` until a region has been synced with street data.
    pub fn load(conn: &Connection) -> Result<Option<Self>> {
        let version: Option<i64> = conn
            .query_row("SELECT schema_version FROM binary_blobs WHERE blob_key = ?1", [STREETS_BLOB], |r| r.get(0))
            .ok();
        if version != Some(i64::from(STREETS_VERSION)) {
            return Ok(None);
        }
        let Some(raw) = load_compressed_blob(conn, STREETS_BLOB)? else { return Ok(None) };
        let (count, rest) = raw.split_first_chunk::<8>().context("street network is cut short")?;
        let split = (u64::from_le_bytes(*count) as usize).saturating_mul(8);
        ensure!(split <= rest.len() && (rest.len() - split) % size_of::<StreetEdge>() == 0, "street network is damaged");
        let coords: Vec<LatLon> = rest[..split]
            .chunks_exact(8)
            .map(bytemuck::pod_read_unaligned::<[i32; 2]>)
            .map(|[lat, lon]| LatLon::new(f64::from(lat) / 1e7, f64::from(lon) / 1e7))
            .collect();
        let edges: Vec<StreetEdge> =
            rest[split..].chunks_exact(size_of::<StreetEdge>()).map(bytemuck::pod_read_unaligned).collect();
        ensure!(
            edges.iter().all(|e| (e.a.max(e.b) as usize) < coords.len() && usize::from(e.kind) < DRIVE_M_PER_MIN.len()),
            "street network is damaged"
        );
        Ok(Some(Self::new(coords, edges)))
    }

    /// Join a point to the nearest walkable street.
    pub fn link(&self, pt: LatLon) -> Link {
        self.link_within(pt, MAX_OFF_STREET_M)
    }

    pub fn link_within(&self, pt: LatLon, reach_m: f32) -> Link {
        let p = to_xy(pt);
        let [cx, cy] = cell_of(p);
        let mut best = (reach_m, Link::NONE);
        for ring in 0..=(reach_m / CELL_M).ceil() as i32 {
            // Everything in this ring or beyond is at least this far away.
            if (ring - 1) as f32 * CELL_M > best.0 {
                break;
            }
            for y in cy - ring..=cy + ring {
                let step = if (y - cy).abs() == ring { 1 } else { (2 * ring).max(1) };
                let mut x = cx - ring;
                while x <= cx + ring {
                    for &e in self.grid.in_cell(x, y) {
                        let e = &self.edges[e as usize];
                        let (a, b) = (self.xy[e.a as usize], self.xy[e.b as usize]);
                        let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
                        let t = (((p[0] - a[0]) * dx + (p[1] - a[1]) * dy) / (dx * dx + dy * dy).max(1e-6)).clamp(0.0, 1.0);
                        let off = gap(p, [a[0] + t * dx, a[1] + t * dy]);
                        if off < best.0 {
                            let (a_m, b_m) = (off + t * e.metres, off + (1.0 - t) * e.metres);
                            best = (off, Link { a: e.a, b: e.b, a_m, b_m });
                        }
                    }
                    x += step;
                }
            }
        }
        best.1
    }

    /// Join a place with several ways in (a station, a shopping centre): the nearest street, plus
    /// every corner within `radius_m`. `(node, metres on foot)`.
    pub fn entrances(&self, pt: LatLon, radius_m: f32) -> Vec<(u32, f32)> {
        let p = to_xy(pt);
        let link = self.link(pt);
        let mut out: Vec<(u32, f32)> = Vec::new();
        if link != Link::NONE {
            out.extend([(link.a, link.a_m), (link.b, link.b_m)]);
        }
        let ([x0, y0], [x1, y1]) =
            (cell_of([p[0] - radius_m, p[1] - radius_m]), cell_of([p[0] + radius_m, p[1] + radius_m]));
        for y in y0..=y1 {
            for x in x0..=x1 {
                for &e in self.grid.in_cell(x, y) {
                    let e = &self.edges[e as usize];
                    for n in [e.a, e.b] {
                        let m = gap(p, self.xy[n as usize]);
                        if m <= radius_m {
                            out.push((n, m * 1.1));
                        }
                    }
                }
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
        out.dedup_by_key(|x| x.0);
        out
    }

    fn arcs(&self, node: usize) -> &[Arc] {
        &self.arcs[self.first[node] as usize..self.first[node + 1] as usize]
    }

    /// Cheapest cost from every node to the nearest seed (Dijkstra).
    fn spread(&self, seeds: impl IntoIterator<Item = Seed>, limit: f32, cost_of: impl Fn(&Arc) -> f32) -> Field {
        let n = self.nodes();
        let mut f = Field { cost: vec![f32::INFINITY; n], from: vec![Field::NOWHERE; n] };
        let mut heap = Vec::new();
        for (node, cost, label) in seeds {
            if cost <= limit && cost < f.cost[node as usize] {
                f.cost[node as usize] = cost;
                f.from[node as usize] = label;
                heap.push(key(cost, node));
            }
        }
        let mut heap = BinaryHeap::from(heap);
        while let Some(k) = heap.pop() {
            let (cost, node) = unkey(k);
            if cost > f.cost[node] {
                continue;
            }
            for arc in self.arcs(node) {
                let next = cost + cost_of(arc);
                if next < f.cost[arc.to as usize] && next <= limit {
                    f.cost[arc.to as usize] = next;
                    f.from[arc.to as usize] = f.from[node];
                    heap.push(key(next, arc.to));
                }
            }
        }
        f
    }

    fn door(link: Link, m_per_min: f32, extra: f32, label: u32) -> impl Iterator<Item = Seed> {
        [(link.a, link.a_m), (link.b, link.b_m)]
            .into_iter()
            .filter(|(n, _)| *n != u32::MAX)
            .map(move |(n, m)| (n, m / m_per_min + extra, label))
    }

    /// Minutes on foot to the nearest of `seeds` (whose costs are minutes).
    pub fn walk_field(&self, seeds: impl IntoIterator<Item = Seed>) -> Field {
        self.spread(seeds, MAX_MINUTES, walk_cost)
    }

    /// Minutes on foot, by bike or by car from everywhere to `to`.
    pub fn walk_to(&self, to: LatLon, label: u32, max_minutes: f32) -> Field {
        self.spread(Self::door(self.link(to), WALK_M_PER_MIN, 0.0, label), max_minutes, walk_cost)
    }

    pub fn ride_to(&self, to: LatLon, label: u32) -> Field {
        self.spread(Self::door(self.link(to), WALK_M_PER_MIN, UNLOCK_MIN, label), MAX_MINUTES, ride_cost)
    }

    /// Minutes by bike to the nearest of `seeds`, keeping to streets no more stressful than `most`.
    /// Along anything worse the bike is pushed on the footpath.
    pub fn calm_ride_field(&self, seeds: impl IntoIterator<Item = Seed>, most: u8, max_minutes: f32) -> Field {
        self.spread(seeds, max_minutes, |a| if a.stress <= most { ride_cost(a) } else { walk_cost(a) })
    }

    pub fn edges(&self) -> &[StreetEdge] {
        &self.edges
    }

    /// Walkable streets in or near an area.
    pub fn edges_within(&self, area: BoundingBox) -> impl Iterator<Item = &StreetEdge> {
        let corner = |lat, lon| cell_of(to_xy(LatLon::new(lat, lon)));
        let ([x0, y0], [x1, y1]) = (corner(area.min_lat, area.min_lon), corner(area.max_lat, area.max_lon));
        let mut found: Vec<u32> = (y0..=y1)
            .flat_map(|y| (x0..=x1).flat_map(move |x| self.grid.in_cell(x, y).iter().copied()))
            .collect();
        // Long streets are listed in every square they touch.
        found.sort_unstable();
        found.dedup();
        found.into_iter().map(|i| &self.edges[i as usize])
    }

    pub fn coord(&self, node: u32) -> LatLon {
        self.coords[node as usize]
    }

    /// Drive close, then walk the rest; short trips come out as a walk (`walk_label`).
    pub fn drive_to(&self, to: LatLon, label: u32, walk_label: u32) -> Field {
        let on_foot = |f: &Field, extra: f32, label: u32| {
            let list: Vec<Seed> = f
                .cost
                .iter()
                .enumerate()
                .filter(|(_, c)| c.is_finite())
                .map(|(n, c)| (n as u32, c + extra, label))
                .collect();
            list
        };
        let near = self.walk_to(to, walk_label, TO_CAR_MIN);
        let driven = self.spread(on_foot(&near, PARKING_MIN, label), MAX_MINUTES, drive_cost);
        let mut seeds = on_foot(&driven, 0.0, label);
        seeds.extend(Self::door(self.link(to), WALK_M_PER_MIN, 0.0, walk_label));
        self.spread(seeds, MAX_MINUTES, walk_cost)
    }

    /// Visit every node within `max_m` metres' walk of the starting nodes.
    pub fn walk_nearby(&self, start: &[(u32, f32)], max_m: f32, mut visit: impl FnMut(u32, f32)) {
        SCRATCH.with_borrow_mut(|s| {
            s.cost.resize(self.nodes().max(s.cost.len()), f32::INFINITY);
            let mut heap = BinaryHeap::new();
            for &(n, m) in start {
                if m <= max_m && m < s.cost[n as usize] {
                    s.cost[n as usize] = m;
                    s.touched.push(n);
                    heap.push(key(m, n));
                }
            }
            while let Some(k) = heap.pop() {
                let (m, node) = unkey(k);
                if m > s.cost[node] {
                    continue;
                }
                visit(node as u32, m);
                for arc in self.arcs(node).iter().filter(|a| a.flags & WALK != 0) {
                    let next = m + arc.metres;
                    if next <= max_m && next < s.cost[arc.to as usize] {
                        s.cost[arc.to as usize] = next;
                        s.touched.push(arc.to);
                        heap.push(key(next, arc.to));
                    }
                }
            }
            for n in s.touched.drain(..) {
                s.cost[n as usize] = f32::INFINITY;
            }
        });
    }

    /// Metres on foot from `a` to `b`, or `None` if there is no way within `max_m`.
    pub fn walk_metres(&self, a: LatLon, b: LatLon, max_m: f32) -> Option<f32> {
        let (from, to) = (self.link(a), self.link(b));
        let mut best = f32::INFINITY;
        if from == Link::NONE || to == Link::NONE {
            return None;
        }
        self.walk_nearby(&[(from.a, from.a_m), (from.b, from.b_m)], max_m, |n, m| {
            for (end, extra) in [(to.a, to.a_m), (to.b, to.b_m)] {
                if n == end {
                    best = best.min(m + extra);
                }
            }
        });
        (best <= max_m).then_some(best)
    }

    /// South-west and north-east corners of the walkable network.
    pub fn bounds(&self) -> (LatLon, LatLon) {
        let g = &self.grid;
        let corner = |x: i32, y: i32| {
            LatLon::new(
                ORIGIN.lat + f64::from(y) * f64::from(CELL_M) / M_PER_DEG,
                ORIGIN.lon + f64::from(x) * f64::from(CELL_M) / (M_PER_DEG * COS_MELBOURNE),
            )
        };
        (corner(g.min[0], g.min[1]), corner(g.min[0] + g.cols, g.min[1] + g.rows))
    }
}

/// A store of one of the big chains.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Supermarket {
    pub chain: String,
    pub name: String,
    pub coord: LatLon,
}

pub fn save_supermarkets(conn: &Connection, list: &[Supermarket]) -> Result<()> {
    save_compressed_blob(conn, SUPERMARKETS_BLOB, 1, &serde_json::to_vec(list)?)
}

pub fn load_supermarkets(conn: &Connection) -> Result<Vec<Supermarket>> {
    Ok(match load_compressed_blob(conn, SUPERMARKETS_BLOB)? {
        Some(raw) => serde_json::from_slice(&raw)?,
        None => Vec::new(),
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn at(east_m: f64, north_m: f64) -> LatLon {
        LatLon::new(ORIGIN.lat + north_m / M_PER_DEG, ORIGIN.lon + east_m / (M_PER_DEG * COS_MELBOURNE))
    }

    fn street(a: u32, b: u32, metres: f32, flags: u8) -> StreetEdge {
        StreetEdge { a, b, metres, kind: StreetKind::Local as u8, flags, stress: 1, _pad: 0 }
    }

    /// Two parallel streets 100 m apart, either side of a creek, joined only by a bridge 1 km east.
    fn creek() -> StreetGraph {
        const ALL: u8 = WALK | RIDE_OUT | RIDE_BACK | DRIVE_OUT | DRIVE_BACK;
        StreetGraph::new(
            vec![at(0.0, 0.0), at(1000.0, 0.0), at(0.0, 100.0), at(1000.0, 100.0)],
            vec![street(0, 1, 1000.0, ALL), street(2, 3, 1000.0, ALL & !DRIVE_BACK), street(1, 3, 100.0, ALL)],
        )
    }

    #[test]
    fn walking_goes_round_by_the_bridge() {
        let g = creek();
        let (home, shop) = (at(200.0, 0.0), at(200.0, 100.0));
        let m = g.walk_metres(home, shop, 5_000.0).unwrap();
        assert!((m - 1_700.0).abs() < 2.0, "{m}");
        assert_eq!(g.walk_metres(home, shop, 1_000.0), None);
        let f = g.walk_to(shop, 7, 60.0);
        let (min, label) = f.at(g.link(home), 1.0 / WALK_M_PER_MIN);
        assert!((min - 1_700.0 / WALK_M_PER_MIN).abs() < 0.05 && label == 7);
    }

    #[test]
    fn one_way_streets_only_bind_drivers_and_only_one_way() {
        let g = creek();
        let (west, east) = (at(0.0, 100.0), at(1000.0, 100.0));
        let per_m = 1.0 / WALK_M_PER_MIN;
        let there = g.drive_to(east, 1, 0).at(g.link(west), per_m).0;
        let back = g.drive_to(west, 1, 0).at(g.link(east), per_m).0;
        assert!((there - (PARKING_MIN + 1000.0 / 420.0)).abs() < 0.1, "{there}");
        // The way back is 1200 m round the other side, bar the walk at the start.
        assert!(back > there + 0.3, "{back} {there}");
        let ride = g.ride_to(west, 1).at(g.link(east), per_m).0;
        assert!((ride - UNLOCK_MIN - 1000.0 / RIDE_M_PER_MIN).abs() < 0.05);
    }

    #[test]
    fn survives_being_stored() {
        let conn = crate::storage::init_region_db(std::path::Path::new(":memory:")).unwrap();
        assert!(StreetGraph::load(&conn).unwrap().is_none());
        creek().save(&conn).unwrap();
        let g = StreetGraph::load(&conn).unwrap().unwrap();
        assert_eq!((g.nodes(), &g.edges), (4, &creek().edges));
        assert_eq!(g.link(at(5_000.0, 5_000.0)), Link::NONE);
    }
}
