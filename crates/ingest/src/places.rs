//! Everyday destinations, green space, water and rail lines from the OpenStreetMap extract.
//!
//! The base app does not use any of this: it exists for the optional modules, which share one
//! reading of the file.

use crate::osm_extract::{Nodes, metres, stitch};
use anyhow::Result;
use livability_engine::geo::{BoundingBox, LatLon, polygon_area_sqm};
use osmpbf::{Element, ElementReader, RelMemberType};
use std::collections::{HashMap, HashSet};
use std::io::Cursor;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PlaceKind {
    Groceries,
    Cafe,
    Restaurant,
    /// Pubs, bars and clubs.
    LateVenue,
    Pharmacy,
    Doctor,
    Hospital,
    School,
    Childcare,
    Services,
    Shop,
    Sport,
}

#[derive(Debug, Clone)]
pub struct Place {
    pub kind: PlaceKind,
    pub name: String,
    pub at: LatLon,
}

#[derive(Debug, Clone)]
pub struct Green {
    pub name: String,
    pub hectares: f32,
    /// Outer edges, open rings.
    pub rings: Vec<Vec<LatLon>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RailKind {
    Train,
    Tram,
}

#[derive(Debug, Default)]
pub struct Places {
    pub places: Vec<Place>,
    pub greens: Vec<Green>,
    /// Above-ground track.
    pub rails: Vec<(RailKind, [LatLon; 2])>,
}

fn kind_of<'a>(tag: impl Fn(&str) -> Option<&'a str>) -> Option<PlaceKind> {
    use PlaceKind::*;
    if tag("disused").is_some_and(|v| v == "yes") || tag("access") == Some("private") {
        return None;
    }
    let by_amenity = match tag("amenity") {
        Some("cafe") => Some(Cafe),
        Some("restaurant" | "fast_food" | "food_court") => Some(Restaurant),
        Some("pub" | "bar" | "nightclub" | "biergarten") => Some(LateVenue),
        Some("pharmacy") => Some(Pharmacy),
        Some("doctors" | "clinic") => Some(Doctor),
        Some("hospital") => Some(Hospital),
        Some("school") => Some(School),
        Some("kindergarten" | "childcare") => Some(Childcare),
        Some("library" | "post_office" | "bank" | "community_centre") => Some(Services),
        _ => None,
    };
    by_amenity
        .or_else(|| match tag("shop")? {
            "supermarket" | "greengrocer" | "grocery" => Some(Groceries),
            "chemist" => Some(Pharmacy),
            "vacant" | "no" | "car" | "car_repair" | "car_parts" | "tyres" | "trade" => None,
            _ => Some(Shop),
        })
        .or_else(|| match tag("healthcare")? {
            "doctor" | "clinic" | "centre" => Some(Doctor),
            "pharmacy" => Some(Pharmacy),
            "hospital" => Some(Hospital),
            _ => None,
        })
        .or_else(|| match tag("leisure")? {
            "sports_centre" | "fitness_centre" | "swimming_pool" => Some(Sport),
            _ => None,
        })
}

/// Open to anybody: golf courses, school ovals and private gardens are not parks.
fn is_green<'a>(tag: impl Fn(&str) -> Option<&'a str>) -> bool {
    !matches!(tag("access"), Some("private" | "no" | "customers"))
        && (matches!(tag("leisure"), Some("park" | "nature_reserve" | "recreation_ground"))
            || matches!(tag("landuse"), Some("recreation_ground"))
            || matches!(tag("boundary"), Some("national_park")))
}

fn green(name: Option<&str>, rings: Vec<Vec<LatLon>>) -> Option<Green> {
    let hectares = rings.iter().map(|r| polygon_area_sqm(r).abs()).sum::<f32>() / 10_000.0;
    (hectares > 0.05).then(|| Green { name: name.unwrap_or("Unnamed park").to_owned(), hectares, rings })
}

/// A shop is often drawn both as a point and as the building around it.
fn drop_doubles(mut found: Vec<Place>) -> Vec<Place> {
    found.sort_by(|a, b| {
        (a.kind, &a.name).cmp(&(b.kind, &b.name)).then(a.at.lat.total_cmp(&b.at.lat)).then(a.at.lon.total_cmp(&b.at.lon))
    });
    let mut kept: Vec<Place> = Vec::with_capacity(found.len());
    for p in found {
        let same = |k: &&Place| k.kind == p.kind && k.name == p.name;
        let double = !p.name.is_empty() && kept.iter().rev().take_while(same).any(|k| metres(k.at, p.at) < 80.0);
        if !double {
            kept.push(p);
        }
    }
    kept
}

pub fn read_places(pbf: &[u8]) -> Result<Places> {
    // Parks made of several pieces are relations, which come after the ways they name.
    let mut park_relations: Vec<(Option<String>, Vec<i64>)> = Vec::new();
    ElementReader::new(Cursor::new(pbf)).for_each(|el| {
        let Element::Relation(rel) = el else { return };
        let tag = |k: &str| rel.tags().find(|t| t.0 == k).map(|t| t.1);
        if is_green(tag) {
            let outer = rel
                .members()
                .filter(|m| m.member_type == RelMemberType::Way && m.role().is_ok_and(|r| r != "inner"))
                .map(|m| m.member_id)
                .collect();
            park_relations.push((tag("name").map(str::to_owned), outer));
        }
    })?;
    let wanted: HashSet<i64> = park_relations.iter().flat_map(|r| r.1.iter().copied()).collect();

    let mut nodes = Nodes::default();
    let mut refs_of: HashMap<i64, Vec<i64>> = HashMap::new();
    let mut out = Places::default();
    fn read_point<'a>(out: &mut Places, at: LatLon, tags: &[(&'a str, &'a str)]) {
        let get = |k: &str| tags.iter().find(|t| t.0 == k).map(|t| t.1);
        if let Some(kind) = kind_of(get) {
            out.places.push(Place { kind, name: get("name").unwrap_or("").to_owned(), at });
        }
    }
    ElementReader::new(Cursor::new(pbf)).for_each(|el| match el {
        Element::DenseNode(n) => {
            nodes.push(n.id(), n.decimicro_lat(), n.decimicro_lon());
            let tags: Vec<_> = n.tags().collect();
            read_point(&mut out, LatLon::new(n.lat(), n.lon()), &tags);
        }
        Element::Node(n) => {
            nodes.push(n.id(), n.decimicro_lat(), n.decimicro_lon());
            let tags: Vec<_> = n.tags().collect();
            read_point(&mut out, LatLon::new(n.lat(), n.lon()), &tags);
        }
        Element::Way(way) => {
            let refs = || way.refs().collect::<Vec<i64>>();
            if wanted.contains(&way.id()) {
                refs_of.insert(way.id(), refs());
            }
            let tags: Vec<_> = way.tags().collect();
            if tags.is_empty() {
                return;
            }
            let tag = |k: &str| tags.iter().find(|t| t.0 == k).map(|t| t.1);
            if is_green(tag) {
                out.greens.extend(nodes.ring(&refs()).filter(|r| r.len() >= 3).and_then(|r| green(tag("name"), vec![r])));
            }
            let rail = match tag("railway") {
                Some("rail") if !matches!(tag("service"), Some("yard" | "siding" | "spur")) => Some(RailKind::Train),
                Some("tram") if tag("service").is_none() => Some(RailKind::Tram),
                _ => None,
            };
            if let Some(kind) = rail
                && tag("tunnel").is_none_or(|t| t == "no")
            {
                let line: Vec<LatLon> = way.refs().filter_map(|r| nodes.get(r)).collect();
                out.rails.extend(line.windows(2).map(|w| (kind, [w[0], w[1]])));
            }
            if kind_of(tag).is_some() {
                let points: Vec<LatLon> = way.refs().filter_map(|r| nodes.get(r)).collect();
                if !points.is_empty() {
                    read_point(&mut out, BoundingBox::from_points(&points).center(), &tags);
                }
            }
        }
        Element::Relation(_) => {}
    })?;
    for (name, ways) in park_relations {
        let pieces: Vec<Vec<i64>> = ways.iter().filter_map(|w| refs_of.get(w).cloned()).filter(|w| w.len() > 1).collect();
        let rings: Vec<Vec<LatLon>> = stitch(pieces).iter().filter_map(|r| nodes.ring(r)).collect();
        out.greens.extend(green(name.as_deref(), rings));
    }
    out.places = drop_doubles(std::mem::take(&mut out.places));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(tags: &[(&'static str, &'static str)]) -> Option<PlaceKind> {
        kind_of(|k| tags.iter().find(|t| t.0 == k).map(|t| t.1))
    }

    #[test]
    fn tags_decide_what_a_place_is_for() {
        assert_eq!(kind(&[("amenity", "cafe")]), Some(PlaceKind::Cafe));
        assert_eq!(kind(&[("shop", "supermarket")]), Some(PlaceKind::Groceries));
        assert_eq!(kind(&[("shop", "bakery")]), Some(PlaceKind::Shop));
        assert_eq!(kind(&[("shop", "vacant")]), None);
        assert_eq!(kind(&[("healthcare", "doctor")]), Some(PlaceKind::Doctor));
        assert_eq!(kind(&[("leisure", "swimming_pool"), ("access", "private")]), None);
        assert_eq!(kind(&[("building", "yes")]), None);
    }

    #[test]
    fn golf_courses_are_not_parks() {
        let green = |tags: &[(&'static str, &'static str)]| is_green(|k| tags.iter().find(|t| t.0 == k).map(|t| t.1));
        assert!(green(&[("leisure", "park")]));
        assert!(!green(&[("leisure", "golf_course")]));
        assert!(!green(&[("leisure", "park"), ("access", "private")]));
    }

    #[test]
    fn a_shop_drawn_twice_counts_once() {
        let place = |name: &str, lat: f64| Place { kind: PlaceKind::Cafe, name: name.into(), at: LatLon::new(lat, 145.0) };
        let kept = drop_doubles(vec![
            place("A", -37.8), place("A", -37.8003), place("A", -37.9), place("", -37.8), place("", -37.8),
        ]);
        assert_eq!(kept.len(), 4);
    }
}
