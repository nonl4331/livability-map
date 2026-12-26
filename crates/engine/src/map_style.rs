//! What the stored map looks like: colours, widths and symbols of the online OpenStreetMap tiles
//! (the French style, tile.openstreetmap.fr), measured from those tiles. `map_drawing` does the drawing.

use crate::vector_tile::Feature;
use std::collections::HashMap;
use std::sync::OnceLock;

pub const LAND: u32 = 0xF2EFE9;
pub const WATER: u32 = 0xB5D0D0;

/// What lies on what. By kind first and only then by size: the size of an area differs from tile
/// to tile, so bushland that fills a park would be on top at one zoom level and hidden at the next.
pub fn area_order(kind: &str) -> u8 {
    match kind {
        "residential" | "industrial" | "commercial" | "retail" | "railway" | "farmland" | "military" | "nature_reserve" | "national_park" => 0,
        "construction" | "sports_centre" | "park" | "dog_park" | "zoo" | "garden" | "golf_course" | "recreation_ground" | "village_green" | "cemetery" | "school"
        | "university" | "college" | "hospital" | "kindergarten" | "aerodrome" | "airfield" => 1,
        "parking" | "pitch" | "grass_pitch" | "clay_pitch" | "playground" | "track" | "stadium" | "pedestrian" | "platform" | "pier" | "runway" | "taxiway" => 3,
        _ => 2,
    }
}

/// How much an area hides what is below: parks take on a little of it.
pub fn area_strength(kind: &str) -> f32 {
    if kind == "park" { 0.62 } else { 1.0 }
}

pub fn area_colour(layer: &str, kind: &str, z: u8) -> Option<u32> {
    Some(match (layer, kind) {
        ("earth", _) => LAND,
        ("water", "swimming_pool") if z >= 14 => 0x9FF2FA,
        ("water", "swimming_pool" | "reef") => return None,
        ("water", _) => WATER,
        ("landcover", "barren") if z <= 7 => 0xFBECC5,
        ("landcover", "glacier") => 0xDDECEC,
        ("landuse", "wood" | "forest") if z <= 7 => 0xADD193,
        ("landuse", "wood" | "forest" | "wetland") => 0x8DC56C,
        // The rest would only be specks from this far.
        ("landuse", _) if z <= 7 => return None,
        ("landuse", "residential") => 0xDDDDDD,
        ("landuse", "farmland") => 0xF2E4CE,
        ("landuse", "industrial" | "railway") => 0xDFD4D9,
        ("landuse", "commercial") => 0xF1DDDC,
        ("landuse", "military") => 0xF3E3DD,
        ("landuse", "park") => 0xB8FDB7,
        ("landuse", "dog_park" | "zoo") => 0xCEF8CA,
        ("landuse", "golf_course" | "scrub") => 0xB5E3B5,
        ("landuse", "grass" | "garden" | "meadow" | "grassland" | "recreation_ground" | "village_green") => 0xCFECA8,
        ("landuse", "cemetery") => 0xAACBAF,
        ("landuse", "allotments") => 0xE5C7AB,
        ("landuse", "playground") => 0xCCFFF1,
        ("landuse", "pitch") => 0x8AD3AF,
        ("landuse", "grass_pitch") => 0x54A854,
        ("landuse", "clay_pitch") => 0xC8755F,
        ("landuse", "sports_centre") => 0xC4E6D5,
        ("landuse", "retail") => 0xF1DADA,
        ("landuse", "construction") => 0xB7B692,
        ("landuse", "parking") => 0xE8E8E8,
        ("landuse", "stadium") => 0x54A854,
        ("landuse", "track") => 0x74DCBA,
        ("landuse", "beach" | "sand") => 0xFAECC5,
        ("landuse", "school" | "university" | "college" | "hospital" | "kindergarten") => 0xF0F0D8,
        ("landuse", "aerodrome" | "airfield") => 0xE4E2DE,
        ("landuse", "runway" | "taxiway") => 0xBBBBCC,
        ("landuse", "platform") if z >= 15 => 0xBBBBBB,
        ("landuse", "pedestrian") if z >= 13 => 0xEDEDED,
        ("landuse", "pier") if z >= 12 => LAND,
        ("buildings", "building" | "building_part") => match z {
            0..=12 => return None,
            13..=15 => 0xC4B7B7,
            16 => 0xCCBEBD,
            17 => 0xD0C5C5,
            18 => 0xD4CBCB,
            _ => 0xD7CECA,
        },
        _ => return None,
    })
}

/// Colour, strength and width of the line around an area.
pub fn area_outline(layer: &str, kind: &str, z: u8) -> Option<(u32, f32, f32)> {
    Some(match (layer, kind) {
        ("buildings", "building") if z >= 16 => (0x9C8484, 0.35, 0.6),
        ("landuse", "nature_reserve" | "national_park") if z >= 10 => (0x2C9A1E, 0.75, if z >= 12 { 2.0 } else { 1.0 }),
        ("landuse", "pitch" | "grass_pitch" | "clay_pitch") if z >= 15 => (0x5FA889, 0.8, 0.6),
        ("landuse", "residential") if z >= 17 => (0x777777, 0.6, 0.5),
        ("landuse", "school" | "university" | "college" | "hospital" | "kindergarten") if z >= 14 => (0xC0A878, 0.5, 0.5),
        ("landuse", "pedestrian") if z >= 16 => (0x999999, 0.6, 0.6),
        ("water", "swimming_pool") if z >= 16 => (0x7CC4DC, 0.8, 0.7),
        _ => return None,
    })
}

#[derive(Clone, Copy, PartialEq)]
pub struct Road {
    /// Drawn in this order.
    pub rank: u8,
    pub fill: u32,
    pub casing: u32,
    pub width: f32,
    pub look: Look,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Look {
    Street,
    /// On, off: a dashed line on a pale strip.
    Dashed(f32, f32),
    /// Plain line without outline.
    Line,
    /// White line with dashes as wide.
    Building,
    /// Dark line with pale dashes inside.
    Railway,
}

/// Width in pixels at zoom 8 to 20.
type Widths = [f32; 13];
const MOTORWAY: Widths = [1.0, 1.5, 2.0, 2.6, 4.0, 7.5, 9.0, 13.0, 13.0, 17.0, 21.0, 31.0, 58.0];
const MAIN: Widths = [0.8, 1.0, 1.4, 2.0, 3.0, 7.0, 8.5, 10.5, 11.5, 15.5, 20.0, 30.0, 56.0];
const SECONDARY: Widths = [0.0, 0.6, 0.9, 1.3, 2.2, 6.5, 8.0, 10.5, 11.5, 15.5, 20.0, 30.0, 56.0];
const TERTIARY: Widths = [0.0, 0.0, 0.6, 0.9, 1.7, 5.3, 6.8, 9.5, 10.0, 13.5, 16.0, 27.0, 50.0];
const LINK: Widths = [0.0, 0.0, 0.0, 0.9, 1.5, 4.5, 5.0, 7.5, 8.0, 12.0, 14.0, 20.0, 38.0];
const STREET: Widths = [0.0, 0.0, 0.5, 0.6, 0.9, 2.2, 3.2, 5.0, 7.0, 12.5, 13.0, 25.5, 46.0];
const SERVICE: Widths = [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.3, 2.3, 3.5, 5.0, 5.5, 11.0, 20.0];

pub fn road(f: &Feature, z: u8) -> Option<Road> {
    let (kind, detail) = (f.tag("kind"), f.tag("kind_detail"));
    let at = |w: &Widths| w[usize::from(z.clamp(8, 20)) - 8];
    let link = detail.ends_with("_link");
    let far = z >= 17;
    let street = |rank, fill, casing: [u32; 2], w: &Widths| {
        // From afar a road is one thin line, and streets are grey.
        let width = at(if link { &LINK } else { w });
        (width > 0.0).then_some(Road { rank, fill, casing: casing[usize::from(far)], width, look: Look::Street })
    };
    let line = |rank, fill, width, look| Some(Road { rank, fill, casing: 0, width, look });
    match (kind, detail.trim_end_matches("_link")) {
        ("highway", _) if z >= 5 => street(9, 0x809BC0, [0x64799A, 0x4D6180], &MOTORWAY),
        ("major_road", "trunk") if z >= 7 => street(8, 0x9DE09D, [0x7FAE80, 0x5F9A60], &MAIN),
        ("major_road", "primary") if z >= 8 => street(7, 0xEC989A, [0xB87C7E, 0xA2595C], &MAIN),
        ("major_road", "secondary") => street(6, 0xFED7A5, [0xC4A47E, 0xB58E5C], &SECONDARY),
        ("major_road", _) => street(5, 0xFFFFB3, [0xBDBC92, 0xA9A878], &TERTIARY),
        ("minor_road", "service" | "alley" | "laneway" | "parking_aisle" | "raceway") => street(2, 0xFFFFFF, [0xB8B8B8, 0x8E8E8E], &SERVICE),
        ("minor_road", _) if z < 13 => street(4, 0xBDBDBD, [0, 0], &STREET),
        ("minor_road", _) => street(4, 0xFFFFFF, [0xB4B4B4, 0x8E8E8E], &STREET),
        ("other", "living_street") if z >= 13 => street(3, 0xEDEDED, [0xB4B4B4, 0x8E8E8E], &STREET),
        ("other", "busway") if z >= 13 => line(3, 0x86B4B4, at(&LINK) * 0.6, Look::Dashed(5.0, 5.0)),
        ("path", "pedestrian" | "laneway" | "alley") if z >= 14 => street(3, 0xEDEDED, [0xA8A8A8, 0x8E8E8E], &STREET),
        // Pavements along every street would bury the rest until there is room for them.
        ("path", "sidewalk" | "crossing") if z < 19 => None,
        ("path", "corridor" | "pier") => None,
        ("path", "steps") if z >= 15 => line(1, 0xFA8173, if z >= 17 { 5.0 } else { 3.5 }, Look::Dashed(1.6, 1.0)),
        ("path", "cycleway") if z >= 13 => line(1, 0x1414FF, 1.3, Look::Dashed(1.5, 2.5)),
        ("path", "path" | "track") if z >= 14 => line(1, 0x3C3C3C, 1.0, Look::Dashed(5.0, 3.0)),
        ("path", _) if z >= 14 => line(1, 0xFA8173, 1.3, Look::Dashed(1.6, 2.4)),
        ("rail", "platform" | "station" | "disused" | "yard" | "turntable" | "traverser" | "yes") => None,
        ("rail", "tram") if !f.tag("service").is_empty() => (z >= 15).then_some(()).and_then(|()| line(11, 0x444444, 0.8, Look::Line)),
        ("rail", "tram") => (z >= 12).then_some(())
            .and_then(|()| line(11, 0x444444, [0.7, 0.8, 1.0, 1.8, 2.2, 2.4, 2.6, 2.8][usize::from(z.min(19) - 12)], Look::Line)),
        ("rail", _) if z >= 13 && f.tag("service").is_empty() => line(10, 0x898989, if z >= 17 { 3.2 } else { 2.6 }, Look::Railway),
        ("rail", _) if z >= 13 => line(10, 0x898989, 1.2, Look::Line),
        ("rail", _) if z >= 7 && f.tag("service").is_empty() => line(10, 0x828282, if z >= 11 { 1.6 } else { 0.8 }, Look::Line),
        // Being built: dashed in the colour it will have.
        ("construction", what) => {
            let rgb = match what {
                "motorway" => 0x809BC0,
                "trunk" => 0x9DE09D,
                "primary" => 0xEC989A,
                "secondary" => 0xFED7A5,
                "tertiary" => 0xE5E58A,
                _ => 0x99CCCC,
            };
            let wide = [3.0, 5.0, 5.0, 6.5, 8.0, 10.0, 14.0][usize::from(z.clamp(13, 19) - 13)];
            let small = matches!(what, "service" | "steps" | "parking");
            (z >= if small { 15 } else { 13 }).then_some(())
                .and_then(|()| line(3, rgb, if small { wide * 0.6 } else { wide }, Look::Building))
        }
        ("ferry", _) if z >= 8 => line(0, 0x6C6CFA, 0.8, Look::Dashed(5.0, 4.0)),
        ("aeroway", "runway") if z >= 10 => line(0, 0xBBBBCC, 2f32.powi(i32::from(z) - 11).clamp(1.5, 40.0), Look::Line),
        ("aeroway", _) if z >= 12 => line(0, 0xBBBBCC, 2f32.powi(i32::from(z) - 14).clamp(0.8, 14.0), Look::Line),
        _ => None,
    }
}

/// Size of the name of a school or university, whose grounds are `across` pixels wide.
pub fn grounds_text(across: f32) -> f32 {
    (10.0 + (across - 80.0) / 25.0).clamp(10.0, 18.0)
}

/// Size of a street's name.
pub fn road_text(f: &Feature, z: u8) -> Option<f32> {
    let main = matches!(f.tag("kind"), "highway" | "major_road");
    let tertiary = f.tag("kind_detail") == "tertiary";
    if z >= 17 && (f.tag("kind_detail") == "service" || f.tag("kind") == "path") {
        return Some(10.0);
    }
    match (z, main) {
        (13, true) if !tertiary => Some(8.0),
        (14, true) => Some(8.5),
        (15, true) => Some(9.0),
        (16, true) => Some(10.0),
        (17 | 18, true) => Some(11.0),
        (19.., true) => Some(12.5),
        (15, false) => Some(8.0),
        (16, false) => Some(9.0),
        (17 | 18, false) => Some(10.0),
        (19.., false) => Some(12.0),
        _ => None,
    }
}

/// Badge with the road's number: its colour.
pub fn shield(f: &Feature, z: u8) -> Option<u32> {
    let (from, colour) = match (f.tag("kind"), f.tag("kind_detail")) {
        ("highway", "motorway") => (10, 0x819CC0),
        ("major_road", "trunk") => (10, 0x86B486),
        ("major_road", "primary") => (10, 0xC98488),
        ("major_road", "secondary") => (12, 0xCDAF88),
        ("major_road", "tertiary") => (13, 0xC4C493),
        _ => return None,
    };
    (z >= from).then_some(colour)
}

/// Radius of the round end of a dead-end street.
pub fn turning_circle(z: u8) -> Option<f32> {
    (z >= 15).then(|| [7.0, 9.0, 11.5, 12.0, 21.0, 38.0][usize::from(z.min(20) - 15)])
}

#[derive(Clone, Copy, PartialEq)]
pub enum Face {
    Plain,
    Bold,
    Slanted,
}

/// A place marked on the map: its symbol and name.
pub struct Mark {
    pub icon: Icon,
    pub ink: u32,
    /// Size and face of the name, once there is room for it.
    pub text: Option<(f32, Face, u32)>,
    pub rank: f32,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Icon {
    None,
    Square(f32),
    Dot(f32),
    /// One bold letter.
    Letter(&'static str),
    /// White letter on a coloured square.
    Boxed(&'static str),
    /// From `symbols.txt`.
    Symbol(&'static str),
}

const BLUE: u32 = 0x0080D0;
const RAIL: u32 = 0x7981B0;
const RAIL_TEXT: u32 = 0x6B6BF2;
const BROWN: u32 = 0x734A08;
const SHOP: u32 = 0xA83CA8;
const HEALTH: u32 = 0xDA0092;
const GREEN: u32 = 0x2F7A34;

pub fn mark(f: &Feature, z: u8) -> Option<Mark> {
    let from = |icon_z: u8, text_z: u8, rank: f32, icon: Icon, ink: u32, px: f32, face: Face| {
        (z >= icon_z).then_some(Mark { icon, ink, text: (z >= text_z).then_some((px, face, ink)), rank })
    };
    let symbol = |icon_z, text_z, name, ink| from(icon_z, text_z, 9.0, Icon::Symbol(name), ink, 10.0, Face::Plain);
    let shop = |name| {
        // Dots until there is room for pictures.
        let icon = if z >= 18 { Icon::Symbol(name) } else { Icon::Dot(1.6) };
        from(17, 19, 10.5, icon, SHOP, 10.0, Face::Plain)
    };
    let kind = f.tag("kind");
    match kind {
        "station" | "halt" => (z >= 12).then(|| Mark {
            icon: Icon::Square(if z >= 15 { 8.0 } else { 6.0 }),
            ink: RAIL,
            text: (z >= 14).then_some((if z >= 15 { 11.0 } else { 9.0 }, Face::Bold, RAIL_TEXT)),
            rank: 2.0,
        }),
        "tram_stop" => (z >= 14).then(|| Mark {
            icon: Icon::Square(if z >= 16 { 6.0 } else { 4.0 }),
            ink: RAIL,
            text: (z >= 15).then_some((10.0, Face::Plain, RAIL_TEXT)),
            rank: 5.2,
        }),
        "bus_stop" => // Before street names (6.6 and up), or those would push stops off the map.
            from(16, 19, 5.3, if z >= 17 { Icon::Symbol("bus_stop") } else { Icon::Square(5.0) }, BLUE, 9.0, Face::Plain),
        "bus_station" => symbol(15, 16, "bus_stop", BLUE),
        "ferry_terminal" => symbol(15, 17, "ferry", BLUE),
        "aerodrome" => symbol(10, 11, "aerodrome", 0x8461C4),
        "hospital" => from(13, 16, 5.0, Icon::Boxed("H"), 0x3A50D8, 10.0, Face::Plain),
        "clinic" => from(15, 17, 8.0, Icon::Boxed("H"), 0x3A50D8, 10.0, Face::Plain),
        "pharmacy" => symbol(16, 18, "+", 0x0A9A4A),
        "doctors" => symbol(17, 18, "doctors", HEALTH),
        "dentist" => symbol(17, 18, "dentist", 0x3A50D8),
        "veterinary" => symbol(17, 18, "veterinary", HEALTH),
        "parking" => from(16, 20, 9.2, Icon::Letter("P"), BLUE, 10.0, Face::Plain),
        // From the details, which say themselves from which zoom on.
        "car_park" => {
            let ink = if f.tag("private").is_empty() { BLUE } else { 0x6BB9EE };
            Some(Mark { icon: Icon::Letter("P"), ink, text: None, rank: 6.3 })
        }
        "exit" => Some(Mark { icon: Icon::None, ink: RAIL_TEXT, text: Some((10.0, Face::Plain, 0x5B5BF0)), rank: 5.1 }),
        "place_of_worship" => symbol(16, 17, match f.tag("kind_detail") {
            "christian" => "christian",
            "muslim" => "muslim",
            "jewish" => "jewish",
            "buddhist" => "buddhist",
            "hindu" => "hinduist",
            "sikh" => "sikhist",
            _ => "place_of_worship",
        }, 0x111111),
        "school" | "university" | "college" | "library" | "theatre" | "arts_centre" | "museum" | "gallery" | "zoo"
        | "attraction" | "stadium" | "monument" => {
            let (icon, icon_z) = match kind {
                "library" => (Icon::Symbol("library"), 16),
                "theatre" | "arts_centre" => (Icon::Symbol("theatre"), 16),
                "museum" => (Icon::Symbol("museum"), 14),
                "monument" => (Icon::Symbol("monument"), 16),
                _ => (Icon::None, 15),
            };
            let bold = matches!(kind, "museum" | "attraction" | "zoo");
            let ink = if matches!(kind, "school" | "university" | "college") { 0x5A5030 } else { BROWN };
            from(icon_z, if kind == "university" { 15 } else { 16.max(icon_z) - u8::from(kind == "school") }, 6.0, icon, ink, 10.0,
                if bold { Face::Bold } else { Face::Plain })
        }
        "kindergarten" => from(17, 17, 8.0, Icon::None, 0x555555, 10.0, Face::Slanted),
        "park" | "garden" | "nature_reserve" | "national_park" | "forest" | "cemetery" | "recreation_ground" | "golf_course" => {
            let first = f.number("min_zoom");
            let icon = if kind == "golf_course" { Icon::Symbol("golf_pin") } else { Icon::None };
            let px = (9.0 + (f32::from(z) - first.max(11.0)) * 0.9).clamp(9.0, 12.5) + f32::from(u8::from(z >= 17));
            (z >= 13 && f32::from(z) >= first + 1.0).then_some(Mark { icon, ink: GREEN, text: Some((px, Face::Slanted, GREEN)), rank: 5.0 })
        }
        "playground" => symbol(17, 19, "playground", BROWN),
        "mall" | "department_store" => symbol(14, 16, "department_store", SHOP),
        "supermarket" => {
            let mut m = symbol(15, 16, "supermarket", SHOP)?;
            m.rank = 6.5;
            Some(m)
        }
        "hotel" => symbol(16, 18, "hotel", BLUE),
        "hostel" => symbol(16, 18, "hostel", BLUE),
        "post_office" => symbol(16, 18, "post_office", BROWN),
        "post_box" => symbol(18, 20, "post_box", BROWN),
        "police" => symbol(16, 17, "police", BROWN),
        "fire_station" => symbol(16, 17, "firestation", BROWN),
        "townhall" => symbol(16, 17, "town_hall", BROWN),
        "courthouse" => symbol(16, 17, "courthouse", BROWN),
        "community_centre" => symbol(17, 18, "community_centre", BROWN),
        "social_facility" => symbol(17, 18, "social_facility", BROWN),
        "cinema" => symbol(16, 17, "cinema", BROWN),
        "nightclub" => symbol(17, 18, "nightclub", BROWN),
        "restaurant" | "food_court" => symbol(17, 18, "restaurant", BROWN),
        "cafe" => symbol(17, 18, "cafe", BROWN),
        "fast_food" => symbol(17, 18, "fast_food", BROWN),
        "pub" => symbol(17, 18, "pub", BROWN),
        "bar" => symbol(17, 18, "bar", BROWN),
        "ice_cream" => symbol(18, 19, "ice_cream", BROWN),
        "bank" => symbol(17, 18, "bank", BROWN),
        "atm" => symbol(18, 20, "atm", BROWN),
        "fuel" => symbol(17, 18, "fuel", BLUE),
        "charging_station" => symbol(18, 20, "charging_station", BLUE),
        "car_rental" | "car_sharing" => symbol(17, 19, "rental_car", BLUE),
        "car_wash" => symbol(17, 19, "car_wash", BLUE),
        "taxi" => symbol(17, 19, "taxi", BLUE),
        "bicycle_parking" => symbol(18, 20, "bicycle_parking", BLUE),
        "motorcycle_parking" => symbol(18, 20, "motorcycle_parking", BLUE),
        "bicycle_repair_station" => symbol(18, 20, "bicycle_repair_station", BROWN),
        "toilets" => symbol(17, 20, "toilets", BROWN),
        "drinking_water" => symbol(18, 20, "drinking_water", BROWN),
        "fountain" => symbol(18, 19, "fountain", 0x5792AE),
        "telephone" => symbol(18, 20, "telephone", BROWN),
        "recycling" => symbol(18, 20, "recycling", 0x3F9A48),
        "waste_basket" => symbol(19, 20, "waste_basket", BROWN),
        "bench" => symbol(19, 20, "bench", BROWN),
        "bbq" => symbol(18, 20, "bbq", BROWN),
        "shelter" => symbol(18, 20, "shelter", BLUE),
        "picnic_site" | "picnic_table" => symbol(18, 19, "picnic", BROWN),
        "viewpoint" => symbol(17, 18, "viewpoint", BROWN),
        "information" => symbol(18, 20, "office", BROWN),
        "artwork" => symbol(18, 19, "artwork", BROWN),
        "memorial" => symbol(18, 19, "memorial", BROWN),
        "traffic_signals" => symbol(18, 20, "traffic_light", 0x545454),
        "fitness_centre" | "sports_centre" => symbol(17, 18, "fitness", GREEN),
        "tree" => (z >= 18).then_some(Mark { icon: Icon::Dot(if z >= 19 { 7.0 } else { 4.5 }), ink: 0x8FC48D, text: None, rank: 20.0 }),
        "bakery" | "pastry" => shop("bakery"),
        "butcher" => shop("butcher"),
        "greengrocer" => shop("greengrocer"),
        "alcohol" | "wine" => shop("alcohol"),
        "clothes" | "fashion_accessories" => shop("clothes"),
        "shoes" => shop("shoes"),
        "hairdresser" => shop("hairdresser"),
        "beauty" | "cosmetics" => shop("beauty"),
        "massage" => shop("massage"),
        "laundry" | "dry_cleaning" => shop("laundry"),
        "bicycle" => shop("bicycle"),
        "car" => shop("car"),
        "tyres" => shop("tyres"),
        "florist" => shop("florist"),
        "gift" => shop("gift"),
        "jewelry" | "watches" => shop("jewelry"),
        "optician" => shop("optician"),
        "mobile_phone" => shop("mobile_phone"),
        "computer" => shop("computer"),
        "electronics" => shop("electronics"),
        "furniture" => shop("furniture"),
        "hardware" => shop("diy"),
        "pet" => shop("pet"),
        "toys" => shop("toys"),
        "sports" => shop("sports"),
        "outdoor" => shop("outdoor"),
        "stationery" => shop("stationery"),
        "newsagent" => shop("newsagent"),
        "tobacco" => shop("tobacco"),
        "travel_agency" => shop("travel_agency"),
        "confectionery" | "chocolate" => shop("confectionery"),
        "deli" => shop("deli"),
        "variety_store" => shop("variety_store"),
        "marketplace" => shop("marketplace"),
        "charity" => shop("charity"),
        "art" => shop("art"),
        "music" => shop("music"),
        "bag" => shop("bag"),
        "perfumery" => shop("perfumery"),
        "copyshop" => shop("copyshop"),
        "convenience" => shop("convenience"),
        "chemist" => shop("chemist"),
        "books" => shop("library"),
        "car_repair" => shop("car_repair"),
        "houseware" => shop("houseware"),
         "interior_decoration" | "tailor" | "tattoo"
        | "musical_instrument" | "antiques" | "fabric" | "photo" | "games" | "estate_agent" | "bookmaker" => {
            from(17, 19, 10.5, Icon::Dot(if z >= 18 { 2.4 } else { 1.6 }), SHOP, 10.0, Face::Plain)
        }
        _ => None,
    }
}

pub struct Symbol {
    pub size: [f32; 2],
    pub rings: Vec<Vec<[f32; 2]>>,
}

/// Outlines from openstreetmap-carto (public domain).
pub fn symbol(name: &str) -> Option<&'static Symbol> {
    static ALL: OnceLock<HashMap<&'static str, Symbol>> = OnceLock::new();
    let all = ALL.get_or_init(|| {
        let read = |line: &'static str| {
            let mut parts = line.splitn(4, ' ');
            let (name, w, h): (_, f32, f32) = (parts.next()?, parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
            let point = |p: &str| {
                let (x, y) = p.split_once(',')?;
                Some([x.parse::<f32>().ok()? / 10.0, y.parse::<f32>().ok()? / 10.0])
            };
            // A little larger online than the original.
            let by = if name == "bus_stop" { 1.2 } else { 1.0 };
            let rings = parts.next()?.split('|').map(|r| r.split(' ').filter_map(point).map(|p| p.map(|v| v * by)).collect()).collect();
            Some((name, Symbol { size: [w * by, h * by], rings }))
        };
        let mut all: HashMap<_, _> =
            include_str!("../assets/symbols.txt").lines().filter(|l| !l.starts_with('#')).filter_map(read).collect();
        let cross = [[4., 0.], [8., 0.], [8., 4.], [12., 4.], [12., 8.], [8., 8.], [8., 12.], [4., 12.], [4., 8.], [0., 8.], [0., 4.], [4., 4.]];
        all.insert("+", Symbol { size: [12.0, 12.0], rings: vec![cross.to_vec()] });
        all
    });
    all.get(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_symbol_named_here_exists() {
        for part in include_str!("map_style.rs").split("mod tests").next().unwrap().lines() {
            let names = part.split("shop(\"").skip(1).chain(part.split("Symbol(\"").skip(1)).filter_map(|p| p.split('"').next());
            for name in names {
                assert!(symbol(name).is_some_and(|s| !s.rings.is_empty()), "{name}");
            }
            if let Some(call) = part.split("symbol(1").nth(1).filter(|c| !c.contains("match")) {
                let name = call.split('"').nth(1);
                assert!(name.is_none_or(|n| symbol(n).is_some()), "{part}");
            }
        }
    }
}
