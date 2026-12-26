//! Turns OpenStreetMap ways into the street network: who may use each way, and where ways meet.

use crate::gtfs::simplify_mask;
use crate::osm_extract::{Nodes, metres};
use livability_engine::geo::LatLon;
use livability_engine::streets::{DRIVE_BACK, DRIVE_OUT, RIDE_BACK, RIDE_OUT, StreetEdge, StreetGraph, StreetKind, WALK};
use rayon::prelude::*;
use std::collections::HashMap;

/// Bends smaller than this are straightened (lengths are still measured along the original).
const BEND_TOLERANCE_M: f64 = 4.0;

pub(crate) struct StreetWay {
    pub refs: Vec<i64>,
    kind: StreetKind,
    flags: u8,
    stress: u8,
    residential: bool,
}

impl StreetWay {
    /// Streets people live on, as opposed to paths, lanes and through roads.
    pub fn is_address_street(&self) -> bool {
        self.residential
    }
}

pub(crate) fn street_way(way: &osmpbf::Way) -> Option<StreetWay> {
    let tag = |k: &str| way.tags().find(|t| t.0 == k).map(|t| t.1);
    let (kind, flags) = usable_by(tag)?;
    let refs: Vec<i64> = way.refs().collect();
    (refs.len() >= 2).then(|| StreetWay {
        refs,
        kind,
        flags,
        stress: riding_stress(kind, tag),
        residential: matches!(tag("highway"), Some("residential" | "living_street")),
    })
}

/// Kind of street, and who may use it in which direction. `None` for anything closed or unbuilt.
fn usable_by<'a>(tag: impl Fn(&str) -> Option<&'a str>) -> Option<(StreetKind, u8)> {
    use StreetKind::*;
    const RIDE: u8 = RIDE_OUT | RIDE_BACK;
    const DRIVE: u8 = DRIVE_OUT | DRIVE_BACK;
    let highway = tag("highway")?;
    let (kind, mut flags) = match highway {
        "motorway" => (Motorway, DRIVE),
        "motorway_link" => (Trunk, DRIVE),
        "trunk" | "trunk_link" => (Trunk, WALK | RIDE | DRIVE),
        "primary" | "primary_link" => (Primary, WALK | RIDE | DRIVE),
        "secondary" | "secondary_link" => (Secondary, WALK | RIDE | DRIVE),
        "tertiary" | "tertiary_link" => (Tertiary, WALK | RIDE | DRIVE),
        "residential" | "unclassified" | "living_street" | "road" => (Local, WALK | RIDE | DRIVE),
        "service" => (Service, WALK | RIDE | DRIVE),
        "cycleway" | "path" | "track" | "pedestrian" | "bridleway" => (Path, WALK | RIDE),
        "footway" | "steps" | "corridor" | "platform" => (Path, WALK),
        _ => return None,
    };
    let open = |v: &str| matches!(v, "yes" | "designated" | "permissive" | "official");
    let shut = |v: &str| matches!(v, "no" | "private");
    let mut allow = |bits: u8, rule: Option<&str>| match rule {
        Some(v) if open(v) => flags |= bits,
        Some(v) if shut(v) => flags &= !bits,
        _ => {}
    };
    // General rule first, then the ones that override it.
    if tag("access").is_some_and(shut) {
        allow(WALK | RIDE | DRIVE, Some("no"));
    }
    if tag("motorroad") == Some("yes") {
        allow(WALK | RIDE, Some("no"));
    }
    allow(WALK, tag("foot"));
    if tag("foot").is_none() {
        allow(WALK, tag("sidewalk").filter(|v| *v == "yes"));
    }
    allow(RIDE, tag("bicycle"));
    if kind != Path {
        allow(DRIVE, tag("vehicle"));
        allow(DRIVE, tag("motor_vehicle"));
    }
    let one_way = tag("oneway").or((highway == "motorway" || tag("junction") == Some("roundabout")).then_some("yes"));
    let against = match one_way {
        Some("yes" | "true" | "1") => DRIVE_BACK | RIDE_BACK,
        Some("-1" | "reverse") => DRIVE_OUT | RIDE_OUT,
        _ => 0,
    };
    flags &= !(against & DRIVE);
    if tag("oneway:bicycle") != Some("no") {
        flags &= !(against & RIDE);
    }
    (flags != 0).then_some((kind, flags))
}

/// Level of traffic stress for riders, 1 (anyone) to 4 (few), from the kind of street, its speed
/// limit, its width and any bike lane. A reading of the published method, not a survey.
fn riding_stress<'a>(kind: StreetKind, tag: impl Fn(&str) -> Option<&'a str>) -> u8 {
    use StreetKind::*;
    if kind == Path {
        return 1;
    }
    let lane = |v: &str| {
        ["cycleway", "cycleway:left", "cycleway:right", "cycleway:both"].iter().any(|k| tag(k) == Some(v))
    };
    if lane("track") || lane("separate") {
        return 1;
    }
    let usual = match kind {
        Path | Service | Local => 50.0,
        Tertiary | Secondary | Primary => 60.0,
        Trunk | Motorway => 80.0,
    };
    let limit: f32 = tag("maxspeed").and_then(|v| v.parse().ok()).unwrap_or(usual);
    let lanes: u32 = tag("lanes").and_then(|v| v.parse().ok()).unwrap_or(2);
    match kind {
        Service | Local => if limit <= 50.0 { 1 } else { 3 },
        _ if limit <= 30.0 => 1,
        Tertiary if limit <= 40.0 => 2,
        _ if lane("lane") && limit <= 50.0 && lanes <= 3 => 2,
        _ if lane("lane") && limit <= 60.0 => 3,
        Tertiary if limit <= 50.0 && lanes <= 2 => 3,
        _ if limit <= 40.0 => 3,
        _ => 4,
    }
}

/// Cut ways into straight pieces between the points where they meet or bend.
pub(crate) fn build_streets(ways: &[StreetWay], nodes: &Nodes) -> StreetGraph {
    // Points used more than once are where ways meet.
    let mut used: Vec<i64> = ways.iter().flat_map(|w| w.refs.iter().copied()).collect();
    used.par_sort_unstable();
    let shared = |id: i64| {
        let i = used.partition_point(|&x| x < id);
        used.get(i + 1) == Some(&id)
    };
    struct Piece {
        ends: [(i64, LatLon); 2],
        metres: f32,
        kind: StreetKind,
        flags: u8,
        stress: u8,
    }
    let pieces: Vec<Piece> = ways
        .par_iter()
        .flat_map_iter(|w| {
            let path: Vec<(i64, LatLon)> = w.refs.iter().filter_map(|&id| Some((id, nodes.get(id)?))).collect();
            let mut out = Vec::new();
            let mut start = 0;
            for end in 1..path.len() {
                if end + 1 < path.len() && !shared(path[end].0) {
                    continue;
                }
                let run = &path[start..=end];
                let line: Vec<LatLon> = run.iter().map(|p| p.1).collect();
                let keep = simplify_mask(&line, BEND_TOLERANCE_M);
                let (mut from, mut length) = (0, 0.0);
                for i in 1..run.len() {
                    length += metres(line[i - 1], line[i]);
                    if keep[i] {
                        if run[from].0 != run[i].0 {
                            let ends = [run[from], run[i]];
                            out.push(Piece { ends, metres: length as f32, kind: w.kind, flags: w.flags, stress: w.stress });
                        }
                        (from, length) = (i, 0.0);
                    }
                }
                start = end;
            }
            out
        })
        .collect();

    // Number the points square by square, so that neighbours sit together in memory.
    let mut points: Vec<(i64, LatLon)> = pieces.iter().flat_map(|p| p.ends).collect();
    let square = |p: LatLon| ((p.lat * 200.0).floor() as i32, (p.lon * 160.0).floor() as i32);
    points.par_sort_unstable_by_key(|(id, at)| (square(*at), *id));
    points.dedup_by_key(|p| p.0);
    let number: HashMap<i64, u32> = points.iter().enumerate().map(|(i, p)| (p.0, i as u32)).collect();
    let mut edges: Vec<StreetEdge> = pieces
        .iter()
        .map(|p| StreetEdge {
            a: number[&p.ends[0].0],
            b: number[&p.ends[1].0],
            metres: p.metres,
            kind: p.kind as u8,
            flags: p.flags,
            stress: p.stress,
            _pad: 0,
        })
        .collect();
    drop_walking_islands(&mut edges, points.len());
    StreetGraph::new(points.into_iter().map(|p| p.1).collect(), edges)
}

/// Close footpaths that connect to nothing else, or a building next to one would seem cut off.
fn drop_walking_islands(edges: &mut [StreetEdge], nodes: usize) {
    fn root(parent: &mut [u32], mut i: u32) -> u32 {
        while parent[i as usize] != i {
            parent[i as usize] = parent[parent[i as usize] as usize];
            i = parent[i as usize];
        }
        i
    }
    let mut parent: Vec<u32> = (0..nodes as u32).collect();
    for e in edges.iter().filter(|e| e.flags & WALK != 0) {
        let (a, b) = (root(&mut parent, e.a), root(&mut parent, e.b));
        parent[a as usize] = b;
    }
    let mut size = vec![0u32; nodes];
    for i in 0..nodes as u32 {
        size[root(&mut parent, i) as usize] += 1;
    }
    let main = (0..nodes).max_by_key(|&i| size[i]).unwrap_or(0) as u32;
    for e in edges {
        if root(&mut parent, e.a) != main {
            e.flags &= !WALK;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(tags: &[(&str, &'static str)]) -> Option<u8> {
        usable_by(|k| tags.iter().find(|t| t.0 == k).map(|t| t.1)).map(|x| x.1)
    }

    #[test]
    fn bike_lanes_and_low_limits_make_streets_calmer() {
        let stress = |kind, tags: &[(&str, &'static str)]| {
            riding_stress(kind, |k| tags.iter().find(|t| t.0 == k).map(|t| t.1))
        };
        assert_eq!(stress(StreetKind::Path, &[]), 1);
        assert_eq!(stress(StreetKind::Local, &[]), 1);
        assert_eq!(stress(StreetKind::Primary, &[]), 4);
        assert_eq!(stress(StreetKind::Primary, &[("cycleway:left", "track")]), 1);
        assert_eq!(stress(StreetKind::Secondary, &[("cycleway", "lane")]), 3);
        assert_eq!(stress(StreetKind::Secondary, &[("cycleway", "lane"), ("maxspeed", "40")]), 2);
        assert_eq!(stress(StreetKind::Tertiary, &[("maxspeed", "40")]), 2);
    }

    #[test]
    fn who_may_use_a_way() {
        let all = WALK | RIDE_OUT | RIDE_BACK | DRIVE_OUT | DRIVE_BACK;
        assert_eq!(flags(&[("highway", "residential")]), Some(all));
        assert_eq!(flags(&[("highway", "motorway")]), Some(DRIVE_OUT));
        assert_eq!(flags(&[("highway", "footway")]), Some(WALK));
        assert_eq!(flags(&[("highway", "footway"), ("bicycle", "designated")]), Some(WALK | RIDE_OUT | RIDE_BACK));
        assert_eq!(flags(&[("highway", "service"), ("access", "private")]), None);
        assert_eq!(flags(&[("highway", "service"), ("access", "private"), ("foot", "yes")]), Some(WALK));
        assert_eq!(flags(&[("highway", "tertiary"), ("oneway", "yes")]), Some(WALK | RIDE_OUT | DRIVE_OUT));
        assert_eq!(flags(&[("highway", "construction")]), None);
    }

    #[test]
    fn ways_join_where_they_share_a_point_and_islands_are_closed() {
        let mut nodes = Nodes::default();
        // A straight street 1-2-3 crossed at 2 by 4-2-5, and a loose path 6-7.
        for (id, lat, lon) in [
            (1, -378_000_000, 1_450_000_000),
            (2, -378_000_000, 1_450_010_000),
            (3, -378_000_000, 1_450_020_000),
            (4, -378_010_000, 1_450_010_000),
            (5, -377_990_000, 1_450_010_000),
            (6, -378_050_000, 1_450_000_000),
            (7, -378_050_000, 1_450_010_000),
        ] {
            nodes.push(id, lat, lon);
        }
        let way = |refs: &[i64]| StreetWay { refs: refs.to_vec(), kind: StreetKind::Local, flags: WALK, stress: 1, residential: true };
        let g = build_streets(&[way(&[1, 2, 3]), way(&[4, 2, 5]), way(&[6, 7])], &nodes);
        assert_eq!((g.nodes(), g.edge_count()), (7, 5));
        let p = |id| nodes.get(id).unwrap();
        let m = g.walk_metres(p(1), p(5), 1_000.0).unwrap();
        assert!((m - 87.8 - 111.2).abs() < 0.5, "{m}");
        // Next to the loose path, the walk starts at the real street.
        assert!(g.walk_metres(p(6), p(1), 2_000.0).unwrap() > 500.0);
    }
}
