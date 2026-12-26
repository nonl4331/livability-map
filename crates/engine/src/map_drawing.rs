//! Draws vector tiles the way the online OpenStreetMap tiles look. Colours and sizes are in `map_style`.
//!
//! The letters in `assets` are DejaVu Sans 2.37, cut down to Latin, Greek and Cyrillic. Free to use and change;
//! the licence is kept inside each file and at <https://dejavu-fonts.github.io/License.html>. The symbols are
//! those of openstreetmap-carto 5.9.0, public domain (CC0).

use crate::geo::TileCoord;
use crate::map_details::Detail;
use crate::map_style::{Face, Icon, LAND, Look, Road, WATER, area_colour, area_outline, area_order, area_strength, grounds_text, mark, road, road_text, shield, symbol, turning_circle};
use crate::vector_tile::{Feature, Shape, VectorTile};
use ab_glyph::{Font, FontRef, OutlineCurve, PxScale, ScaleFont};
use rayon::prelude::*;
use std::sync::OnceLock;
use tiny_skia::{Color, FillRule, FilterQuality, LineCap, LineJoin, Mask, Paint, Path, PathBuilder, Pattern, Pixmap, Rect, SpreadMode, Stroke, StrokeDash, Transform};

/// The most detailed level of the online tiles.
const LAST_ZOOM: u8 = 19;

type P = [f32; 2];

fn colour(rgb: u32, strength: f32) -> Color {
    let [_, r, g, b] = rgb.to_be_bytes();
    Color::from_rgba8(r, g, b, (strength * 255.0) as u8)
}

fn paint(rgb: u32) -> Paint<'static> {
    faint(rgb, 1.0)
}

fn faint(rgb: u32, strength: f32) -> Paint<'static> {
    let mut p = Paint { anti_alias: true, ..Paint::default() };
    p.set_color(colour(rgb, strength));
    p
}

/// Where a tile's units land on the picture.
#[derive(Clone, Copy)]
struct Place {
    scale: f32,
    origin: P,
}

impl Place {
    fn put(&self, p: P) -> P {
        [self.origin[0] + p[0] * self.scale, self.origin[1] + p[1] * self.scale]
    }
}

/// Cut a ring to a box: tiles seen from far within reach millions of pixels, which would be slow.
fn cut_ring(ring: Vec<P>, lo: f32, hi: f32) -> Vec<P> {
    let mut ring = ring;
    for (axis, limit, keep_above) in [(0, lo, true), (0, hi, false), (1, lo, true), (1, hi, false)] {
        let inside = |p: P| (p[axis] >= limit) == keep_above;
        let mut out = Vec::with_capacity(ring.len() + 4);
        for i in 0..ring.len() {
            let (a, b) = (ring[(i + ring.len() - 1) % ring.len()], ring[i]);
            if inside(a) != inside(b) {
                let t = (limit - a[axis]) / (b[axis] - a[axis]);
                let mut cross = [a[0] + t * (b[0] - a[0]), a[1] + t * (b[1] - a[1])];
                cross[axis] = limit;
                out.push(cross);
            }
            if inside(b) {
                out.push(b);
            }
        }
        ring = out;
    }
    // What only touches the box is cut down to a line.
    let b = bounds(ring.iter());
    if b[2] > b[0] && b[3] > b[1] { ring } else { Vec::new() }
}

/// The parts of a line that come near a box.
fn cut_line(line: &[P], lo: f32, hi: f32) -> Vec<Vec<P>> {
    let mut out: Vec<Vec<P>> = Vec::new();
    let mut joined = false;
    for w in line.windows(2) {
        // Liang-Barsky.
        let (mut t0, mut t1) = (0f32, 1f32);
        for axis in 0..2 {
            let d = w[1][axis] - w[0][axis];
            for (dir, room) in [(-d, w[0][axis] - lo), (d, hi - w[0][axis])] {
                if dir == 0.0 {
                    if room < 0.0 {
                        t1 = -1.0;
                    }
                } else if dir < 0.0 {
                    t0 = t0.max(room / dir);
                } else {
                    t1 = t1.min(room / dir);
                }
            }
        }
        if t0 >= t1 {
            joined = false;
            continue;
        }
        let at = |t: f32| [w[0][0] + t * (w[1][0] - w[0][0]), w[0][1] + t * (w[1][1] - w[0][1])];
        match out.last_mut() {
            Some(part) if joined && t0 == 0.0 => part.push(at(t1)),
            _ => out.push(vec![at(t0), at(t1)]),
        }
        joined = t1 == 1.0;
    }
    out
}

fn path<'a>(parts: impl IntoIterator<Item = &'a Vec<P>>, close: bool) -> Option<Path> {
    let mut b = PathBuilder::new();
    for part in parts.into_iter().filter(|p| p.len() > 1) {
        let mut last = part[0];
        b.move_to(last[0], last[1]);
        for (i, &p) in part.iter().enumerate().skip(1) {
            // Bends too small to see only cost time.
            if i + 1 == part.len() || (p[0] - last[0]).abs() + (p[1] - last[1]).abs() > 0.4 {
                b.line_to(p[0], p[1]);
                last = p;
            }
        }
        if close {
            b.close();
        }
    }
    b.finish()
}

fn stroke(width: f32, cap: LineCap, dash: Option<[f32; 2]>) -> Stroke {
    // Nobody sees whether a thin line has round corners, but they take most of the time.
    let thin = width < 3.6;
    Stroke {
        width,
        line_cap: if thin && cap == LineCap::Round { LineCap::Square } else { cap },
        line_join: if thin { LineJoin::Bevel } else { LineJoin::Round },
        dash: dash.and_then(|d| StrokeDash::new(d.to_vec(), 0.0)),
        ..Stroke::default()
    }
}

/// The real edges of an area: a tile cuts areas at its border, and those cuts must not be drawn.
fn edges(f: &Feature, extent: f32, place: &Place, lo: f32, hi: f32) -> Vec<Vec<P>> {
    let mut out = Vec::new();
    for ring in &f.paths {
        let mut run: Vec<P> = Vec::new();
        for i in 0..ring.len() {
            let (a, b) = (ring[i], ring[(i + 1) % ring.len()]);
            let cut = (0..2).any(|k| a[k] == b[k] && (a[k] <= 0.0 || a[k] >= extent));
            if cut {
                out.extend(cut_line(&std::mem::take(&mut run), lo, hi));
                continue;
            }
            if run.is_empty() {
                run.push(place.put(a));
            }
            run.push(place.put(b));
        }
        out.extend(cut_line(&run, lo, hi));
    }
    out
}

fn holds(ring: &[P], p: P) -> bool {
    let edges = ring.iter().zip(ring.iter().cycle().skip(1));
    edges.filter(|(a, b)| (a[1] > p[1]) != (b[1] > p[1]) && p[0] < (b[0] - a[0]) * (p[1] - a[1]) / (b[1] - a[1]) + a[0]).count() % 2 == 1
}

fn size_of(rings: &[Vec<P>]) -> f32 {
    let ring = |r: &Vec<P>| (0..r.len()).map(|i| {
        let (a, b) = (r[i], r[(i + 1) % r.len()]);
        a[0] * b[1] - b[0] * a[1]
    }).sum::<f32>();
    rings.iter().map(ring).sum::<f32>().abs()
}

fn font(face: Face) -> &'static FontRef<'static> {
    static FONTS: OnceLock<[FontRef<'static>; 3]> = OnceLock::new();
    let read = |data: &'static [u8]| FontRef::try_from_slice(data).expect("bundled font");
    let [plain, bold, slanted] = FONTS.get_or_init(|| {
        [
            read(include_bytes!("../assets/DejaVuSans.ttf")),
            read(include_bytes!("../assets/DejaVuSans-Bold.ttf")),
            read(include_bytes!("../assets/DejaVuSans-Oblique.ttf")),
        ]
    });
    match face {
        Face::Plain => plain,
        Face::Bold => bold,
        Face::Slanted => slanted,
    }
}

/// One letter, its left end at the origin and the middle of small letters on the axis.
struct Letter {
    path: Option<Path>,
    wide: f32,
}

fn letters(text: &str, px: f32, face: Face) -> Option<Vec<Letter>> {
    let font = font(face);
    // Names in scripts the font lacks would come out as boxes.
    if text.is_empty() || text.chars().any(|c| font.glyph_id(c).0 == 0) {
        return None;
    }
    // Sizes are per em, as in the online map's style, while the font library counts line heights.
    let em = font.height_unscaled() / font.units_per_em()?;
    let scaled = font.as_scaled(PxScale::from(px * em));
    let (sx, sy) = (scaled.h_scale_factor(), scaled.v_scale_factor());
    let base = px * 0.33;
    let letter = |c: char| {
        let id = font.glyph_id(c);
        let mut b = PathBuilder::new();
        let mut last = None;
        for curve in font.outline(id).iter().flat_map(|o| &o.curves) {
            let q = |p: &ab_glyph::Point| (p.x * sx, base - p.y * sy);
            let (start, end) = match curve {
                OutlineCurve::Line(a, e) | OutlineCurve::Quad(a, _, e) | OutlineCurve::Cubic(a, _, _, e) => (q(a), q(e)),
            };
            if last != Some(start) {
                if last.is_some() {
                    b.close();
                }
                b.move_to(start.0, start.1);
            }
            match curve {
                OutlineCurve::Line(..) => b.line_to(end.0, end.1),
                OutlineCurve::Quad(_, c, _) => b.quad_to(q(c).0, q(c).1, end.0, end.1),
                OutlineCurve::Cubic(_, c, d, _) => b.cubic_to(q(c).0, q(c).1, q(d).0, q(d).1, end.0, end.1),
            }
            last = Some(end);
        }
        if last.is_some() {
            b.close();
        }
        Letter { path: b.finish(), wide: scaled.h_advance(id) }
    };
    Some(text.chars().map(letter).collect())
}

fn long(word: &[Letter]) -> f32 {
    word.iter().map(|l| l.wide).sum()
}

enum Spot {
    /// Centred on a point, moved down by this much, on several lines when longer than `wrap`.
    At { p: P, down: f32, wrap: f32 },
    /// Along a line, letter by letter.
    Along(Vec<P>),
    /// White on a badge of this colour.
    Badge(P, u32),
    Icon(P, Icon),
}

struct Label {
    /// Smallest first.
    rank: f32,
    text: String,
    spot: Spot,
    px: f32,
    face: Face,
    ink: u32,
    /// Colour behind the letters, and how far it reaches.
    halo: (u32, f32),
    /// Keep the same text this far apart.
    apart: f32,
    /// The name of a bus or tram stop.
    stop: bool,
}

/// Where each letter goes along a line, or nothing where the line is too short or bends sharply.
/// One entry per place the name fits, `gap` apart; in each the best spot first, then others nearby.
fn along(line: &[P], word: &[Letter], gap: f32, room: f32) -> Vec<Vec<Vec<(P, f32)>>> {
    let mut far = vec![0f32];
    for w in line.windows(2) {
        far.push(far[far.len() - 1] + (w[1][0] - w[0][0]).hypot(w[1][1] - w[0][1]));
    }
    let (total, need) = (far[far.len() - 1], long(word));
    if total < need + room {
        return Vec::new();
    }
    let at = |d: f32| {
        let i = far.partition_point(|&f| f <= d).clamp(1, line.len() - 1);
        let (a, b, len) = (line[i - 1], line[i], (far[i] - far[i - 1]).max(1e-3));
        let t = ((d - far[i - 1]) / len).clamp(0.0, 1.0);
        ([a[0] + t * (b[0] - a[0]), a[1] + t * (b[1] - a[1])], (b[1] - a[1]).atan2(b[0] - a[0]))
    };
    let count = ((total / (need + gap)).floor() as usize).max(1);
    let mut out = Vec::new();
    for n in 0..count {
        let middle = total * (n as f32 + 0.5) / count as f32;
        let mut fits = Vec::new();
        // To either side when the middle is on a bend or taken.
        for shift in [0.0, -0.25, 0.25, -0.6, 0.6, -1.1, 1.1] {
            let start = middle - need / 2.0 + shift * need;
            if start < 0.0 || start + need > total {
                continue;
            }
            let backwards = at(start).0[0] > at(start + need).0[0];
            let mut spots = Vec::with_capacity(word.len());
            let mut d = 0.0;
            for l in word {
                let half = d + l.wide / 2.0;
                let (p, angle) = at(if backwards { start + need - half } else { start + half });
                spots.push((p, if backwards { angle + std::f32::consts::PI } else { angle }));
                d += l.wide;
            }
            let turn = |a: f32, b: f32| (a - b).sin().atan2((a - b).cos()).abs();
            if spots.windows(2).all(|w| turn(w[0].1, w[1].1) < 0.42) {
                fits.push(spots);
            }
        }
        if !fits.is_empty() {
            out.push(fits);
        }
    }
    out
}

fn wrapped(text: &str, px: f32, face: Face, wrap: f32) -> Option<Vec<Vec<Letter>>> {
    let mut lines: Vec<String> = Vec::new();
    for w in text.split_whitespace() {
        match lines.last_mut() {
            Some(l) if long(&letters(&format!("{l} {w}"), px, face)?) <= wrap => {
                l.push(' ');
                l.push_str(w);
            }
            _ => lines.push(w.to_owned()),
        }
    }
    lines.iter().map(|l| letters(l, px, face)).collect()
}

fn name_of(f: &Feature) -> &str {
    let english = f.tag("name:en");
    if english.is_empty() { f.tag("name") } else { english }
}

fn place_label(f: &Feature, z: u8) -> Option<(f32, f32, Face, u32)> {
    let people = f.number("population_rank");
    let capital = matches!(f.tag("capital"), "yes" | "2" | "4");
    let (kind, detail) = (f.tag("kind"), f.tag("kind_detail"));
    // Order, size, face, colour.
    let (shown, style) = match (kind, detail) {
        ("country", _) => ((2..=6).contains(&z), (0.0, if z < 4 { 9.0 } else { 10.0 }, Face::Plain, 0x8A4C9C)),
        ("region", _) => ((4..=7).contains(&z), (3.5, 8.0, Face::Plain, 0x8A4C9C)),
        ("locality", "city") => {
            let px = match z {
                ..=6 => 8.5 + f32::from(u8::from(capital)),
                7..=8 => 10.0,
                9..=11 => 11.0,
                _ => 14.0,
            };
            ((4..=14).contains(&z), (1.0 - people / 100.0, px, if z >= 12 { Face::Slanted } else { Face::Plain }, 0x000000))
        }
        ("locality", "town") => ((6..=15).contains(&z), (3.0 - people / 100.0, if z < 9 { 8.5 } else { 10.0 }, Face::Plain, 0x111111)),
        ("locality", _) => ((9..=16).contains(&z), (4.0 - people / 100.0, if z < 13 { 8.5 } else { 11.0 }, Face::Plain, 0x222222)),
        (_, "suburb") => {
            let px = [8.5, 8.5, 9.0, 9.0, 11.0, 12.5, 14.0][usize::from(z.clamp(11, 17) - 11)];
            ((12..=17).contains(&z), (3.0 - people / 100.0, px, Face::Slanted, 0x777777))
        }
        _ => ((14..=18).contains(&z), (6.2, if z < 16 { 8.0 } else { 12.0 }, Face::Slanted, 0x777777)),
    };
    shown.then_some(style)
}

/// `across`: width in pixels of the grounds a school stands on.
fn labels(z: u8, layer: &str, f: &Feature, across: Option<f32>, parts: &[Vec<P>], out: &mut Vec<Label>) {
    const WHITE: (u32, f32) = (0xFFFFFF, 1.1);
    let name = name_of(f);
    let kind = f.tag("kind");
    let stop = matches!(kind, "tram_stop" | "bus_stop");
    let first = parts.first().and_then(|p| p.first()).copied();
    let point = |out: &mut Vec<Label>, rank: f32, px: f32, face: Face, ink: u32, down: f32, wrap: f32, apart: f32| {
        if let Some(p) = first.filter(|_| !name.is_empty()) {
            out.push(Label { rank, text: name.to_owned(), spot: Spot::At { p, down, wrap }, px, face, ink, halo: WHITE, apart, stop });
        }
    };
    match (layer, f.shape) {
        ("places", Shape::Point) => {
            if let Some((rank, px, face, ink)) = place_label(f, z) {
                let dot = z <= 7 && f.tag("kind_detail") == "city";
                if let Some(p) = first.filter(|_| dot) {
                    let spot = Spot::Icon(p, Icon::Dot(1.8));
                    out.push(Label { rank, text: String::new(), spot, px: 0.0, face, ink: 0, halo: WHITE, apart: 0.0, stop: false });
                }
                point(out, rank, px, face, ink, if dot { -px } else { 0.0 }, if z < 12 { px * 7.0 } else { px * 11.0 }, 250.0);
            }
        }
        ("earth", Shape::Point) if z >= 4 => point(out, 5.5, 8.0, Face::Slanted, 0x111111, 0.0, 60.0, 200.0),
        ("water", Shape::Point) => {
            let (from, px) = match kind {
                "ocean" => (2, 13.0),
                "sea" | "strait" => (4, 12.0),
                "bay" => (7, if z < 12 { 9.0 } else { 10.0 }),
                _ => (14, 10.0),
            };
            if z >= from && kind != "swimming_pool" && (kind != "fountain" || z >= 18) {
                point(out, 5.0, px, Face::Slanted, 0x2F7F9C, 0.0, 75.0, 300.0);
            }
        }
        ("water", Shape::Line) if z >= 13 && !name.is_empty() => {
            for part in parts {
                let (px, ink) = (if kind == "river" { 10.0 } else { 9.0 }, 0x6699CC);
                out.push(Label { rank: 6.0, text: name.to_owned(), spot: Spot::Along(part.clone()), px, face: Face::Slanted, ink, halo: WHITE, apart: 350.0, stop: false });
            }
        }
        ("roads", Shape::Line) => {
            let class = match kind {
                "highway" => 0.0,
                "major_road" => 0.2,
                _ => 1.0,
            };
            let number = f.tag("shield_text");
            if let Some(ink) = shield(f, z).filter(|_| (1..=5).contains(&number.len())) {
                for part in parts.iter().filter(|p| p.len() > 1) {
                    let p = part[part.len() / 2];
                    let halo = (0xFFFFFF, 0.0);
                    out.push(Label { rank: 4.0 + class, text: number.to_owned(), spot: Spot::Badge(p, ink), px: 9.0, face: Face::Bold, ink: 0xFFFFFF, halo, apart: 330.0, stop: false });
                }
            }
            let text = if matches!(kind, "rail" | "ferry") { None } else { road_text(f, z) };
            let Some(px) = text.or((kind == "path" && z >= 16).then_some(9.0)).filter(|_| !name.is_empty()) else { return };
            let behind = road(f, z).filter(|r| r.look == Look::Street).map_or(0xFFFFFF, |r| r.fill);
            for part in parts {
                let spot = Spot::Along(part.clone());
                out.push(Label { rank: 6.6 + class, text: name.to_owned(), spot, px, face: Face::Plain, ink: if z >= 18 { 0x333333 } else { 0x000000 }, halo: (behind, 1.0), apart: 180.0, stop: false });
            }
        }
        ("pois", _) => {
            let Some(m) = mark(f, z) else { return };
            let Some(p) = first else { return };
            let half = match m.icon {
                Icon::None => 0.0,
                Icon::Square(s) => s / 2.0,
                Icon::Dot(r) => r,
                _ => 7.0,
            };
            if m.icon != Icon::None {
                let spot = Spot::Icon(p, m.icon);
                out.push(Label { rank: m.rank, text: String::new(), spot, px: 0.0, face: Face::Plain, ink: m.ink, halo: WHITE, apart: 0.0, stop });
            }
            if let Some((px, face, ink)) = m.text {
                let px = across.map_or(px, grounds_text);
                let face = if across.is_some() && px > 12.0 { Face::Slanted } else { face };
                let above = matches!(kind, "station" | "halt" | "tram_stop");
                let down = if half > 0.0 { (half + px * 0.75) * if above { -1.0 } else { 1.0 } } else { 0.0 };
                // Stops carry long names, always on one line.
                let wrap = if stop { 400.0 } else { px * 7.2 };
                point(out, m.rank + 0.5, px, face, ink, down, wrap, 14.0);
            }
        }
        ("borders", Shape::Line) => {
            // The name of each side on its own side.
            for (key, by, from, rank) in [("left_council", -8.0, 12, 6.4), ("right_council", 8.0, 12, 6.4), ("left", -8.0, 15, 6.5), ("right", 8.0, 15, 6.5)] {
                let text = f.tag(key).to_owned();
                if z < from || text.is_empty() {
                    continue;
                }
                for part in parts {
                    let spot = Spot::Along(beside(part, by));
                    out.push(Label { rank, text: text.clone(), spot, px: 10.0, face: Face::Slanted, ink: 0xA046A8, halo: WHITE, apart: 400.0, stop: false });
                }
            }
        }
        ("landuse", Shape::Area) if kind == "construction" => {
            if let Some(b) = parts.iter().map(|p| bounds(p.iter())).max_by(|a, b| (a[2] - a[0]).total_cmp(&(b[2] - b[0]))).filter(|b| !name.is_empty() && b[2] - b[0] > 60.0) {
                let p = [(b[0] + b[2]) / 2.0, (b[1] + b[3]) / 2.0];
                if parts.iter().any(|r| holds(r, p)) {
                    let spot = Spot::At { p, down: 0.0, wrap: 90.0 };
                    let px = if b[2] - b[0] > 150.0 { 12.5 } else { 10.0 };
                    out.push(Label { rank: 6.3, text: name.to_owned(), spot, px, face: Face::Slanted, ink: 0x555555, halo: WHITE, apart: 300.0, stop: false });
                }
            }
        }
        ("buildings", Shape::Point) if z >= 17 => {
            if let Some(p) = first {
                let px = if z == 17 { 7.5 } else { 9.0 };
                let spot = Spot::At { p, down: 0.0, wrap: 90.0 };
                let text = f.tag("addr_housenumber").to_owned();
                out.push(Label { rank: 12.0, text, spot, px, face: Face::Plain, ink: 0x666666, halo: (0xFFFFFF, 0.0), apart: 0.0, stop: false });
            }
        }
        _ => {}
    }
}

type Box4 = [f32; 4];

fn meets(a: &Box4, b: &Box4) -> bool {
    a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3]
}

/// What a name belongs to. Names of stops and streets may cross, as they do online: along a bus
/// route there is no room for both otherwise.
#[derive(Clone, Copy, PartialEq)]
enum On {
    Street,
    Stop,
    Other,
}

/// Names never run off the picture: the next one would not continue them.
struct Labels<'a> {
    pix: &'a mut Pixmap,
    side: f32,
    grow: Transform,
    taken: Vec<(Box4, On)>,
    /// Names and symbols of stops: drawn last, on top of the street names they cross.
    stops: Vec<(&'a Label, P)>,
    written: Vec<(String, P)>,
    badges: Vec<P>,
    badge_gap: f32,
}

impl<'a> Labels<'a> {
    fn free(&self, boxes: &[Box4], on: On) -> bool {
        let share = |other: On| matches!((on, other), (On::Street, On::Stop) | (On::Stop, On::Street));
        boxes.iter().all(|b| {
            b[0] >= 0.0 && b[1] >= 0.0 && b[2] <= self.side && b[3] <= self.side && !self.taken.iter().any(|(t, other)| meets(b, t) && !share(*other))
        })
    }

    fn repeats(&self, text: &str, p: P, apart: f32) -> bool {
        apart > 0.0 && self.written.iter().any(|(t, q)| t == text && (p[0] - q[0]).hypot(p[1] - q[1]) < apart)
    }

    fn write(&mut self, l: &Label, spots: &[(&Letter, Transform)]) {
        if l.halo.1 > 0.0 {
            let around = stroke(l.halo.1 * 2.0, LineCap::Round, None);
            for (letter, at) in spots {
                if let Some(path) = &letter.path {
                    self.pix.stroke_path(path, &faint(l.halo.0, 0.9), &around, at.post_concat(self.grow), None);
                }
            }
        }
        for (letter, at) in spots {
            if let Some(path) = &letter.path {
                self.pix.fill_path(path, &paint(l.ink), FillRule::Winding, at.post_concat(self.grow), None);
            }
        }
    }

    fn write_lines(&mut self, l: &Label, lines: &[Vec<Letter>], centre: P) {
        let step = l.px * 1.18;
        let mut spots = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            let y = centre[1] + (i as f32 - (lines.len() - 1) as f32 / 2.0) * step;
            // Whole pixels keep small letters crisp.
            let mut x = (centre[0] - long(line) / 2.0).round();
            for letter in line {
                spots.push((letter, Transform::from_translate(x, y.round())));
                x += letter.wide;
            }
        }
        self.write(l, &spots);
    }

    fn at_point(&mut self, l: &'a Label, p: P, down: f32, wrap: f32) -> bool {
        let on = if l.stop { On::Stop } else { On::Other };
        let Some(lines) = wrapped(&l.text, l.px, l.face, wrap) else { return false };
        let wide = lines.iter().map(|w| long(w)).fold(0.0, f32::max);
        let tall = l.px * 1.18 * lines.len() as f32;
        // Beside an icon the first line stays put; otherwise the name is centred.
        let mut c = [p[0], p[1] + down + if down > 0.0 { (tall - l.px * 1.18) / 2.0 } else { 0.0 }];
        let (hx, hy) = (wide / 2.0 + 2.0, tall / 2.0 + 1.0);
        if hx * 2.0 > self.side {
            return false;
        }
        // Move a name inside rather than cut it at the edge of the block.
        c = [c[0].clamp(hx, self.side - hx), c[1].clamp(hy, self.side - hy)];
        let area = [[c[0] - hx, c[1] - hy, c[0] + hx, c[1] + hy]];
        if self.repeats(&l.text, c, l.apart) || !self.free(&area, on) {
            return false;
        }
        if l.stop {
            self.stops.push((l, c));
        } else {
            self.write_lines(l, &lines, c);
        }
        self.taken.extend(area.map(|a| (a, on)));
        self.written.push((l.text.clone(), c));
        true
    }

    fn along(&mut self, l: &Label, line: &[P]) {
        if line.len() < 2 {
            return;
        }
        let Some(word) = letters(&l.text, l.px, l.face) else { return };
        let r = l.px * 0.5;
        for fits in along(line, &word, l.apart, 4.0) {
            let around = |spots: &[(P, f32)]| spots.iter().map(|(p, _)| [p[0] - r, p[1] - r, p[0] + r, p[1] + r]).collect::<Vec<Box4>>();
            let free = |s: &&Vec<(P, f32)>, on: On| !self.repeats(&l.text, s[s.len() / 2].0, l.apart) && self.free(&around(s), on);
            // Clear of everything if possible, across a stop otherwise.
            let best = fits.iter().find(|s| free(s, On::Other)).or_else(|| fits.iter().find(|s| free(s, On::Street)));
            let Some(spots) = best else { continue };
            let (middle, boxes) = (spots[spots.len() / 2].0, around(spots));
            let placed: Vec<(&Letter, Transform)> = word
                .iter()
                .zip(spots)
                .map(|(w, (p, a))| (w, Transform::from_translate(-w.wide / 2.0, 0.0).post_rotate(a.to_degrees()).post_translate(p[0], p[1])))
                .collect();
            self.write(l, &placed);
            self.taken.extend(boxes.into_iter().map(|b| (b, On::Street)));
            self.written.push((l.text.clone(), middle));
        }
    }

    fn badge(&mut self, l: &Label, p: P, fill: u32) {
        let Some(word) = letters(&l.text, l.px, l.face) else { return };
        let (hx, hy) = (long(&word) / 2.0 + 6.0, 8.0);
        let area = [[p[0] - hx, p[1] - hy, p[0] + hx, p[1] + hy]];
        // Seen from afar there would be a badge on every corner.
        let crowded = self.badges.iter().any(|q| (p[0] - q[0]).hypot(p[1] - q[1]) < self.badge_gap);
        if crowded || self.repeats(&l.text, p, l.apart) || !self.free(&area, On::Other) {
            return;
        }
        self.badges.push(p);
        for (inset, rgb) in [(0.0, fill), (1.1, 0xFFFFFF), (2.2, fill)] {
            if let Some(shape) = rounded(p, hx - inset, hy - inset, hy - inset) {
                self.pix.fill_path(&shape, &paint(rgb), FillRule::Winding, self.grow, None);
            }
        }
        self.write_lines(l, &[word], p);
        self.taken.extend(area.map(|a| (a, On::Other)));
        self.written.push((l.text.clone(), p));
    }

    fn icon(&mut self, l: &'a Label, p: P, icon: Icon) {
        let half = half_of(icon);
        // Whole on this side rather than half on each.
        let p = p.map(|v| v.clamp(half + 1.0, self.side - half - 1.0).round());
        let area = [[p[0] - half, p[1] - half, p[0] + half, p[1] + half]];
        // Small marks may touch each other, as they do online.
        let small = matches!(icon, Icon::Square(_) | Icon::Dot(_));
        let on_badge = |q: &P| (p[0] - q[0]).abs() < 16.0 && (p[1] - q[1]).abs() < 11.0;
        if (small && self.badges.iter().any(on_badge)) || (!small && !self.free(&area, On::Other)) {
            return;
        }
        if !small {
            self.taken.extend(area.map(|a| (a, if l.stop { On::Stop } else { On::Other })));
        }
        if l.stop {
            self.stops.push((l, p));
            return;
        }
        self.draw_icon(l, p, icon);
    }

    fn draw_icon(&mut self, l: &Label, p: P, icon: Icon) {
        let (shift, half) = (self.grow, half_of(icon));
        let area = [[p[0] - half, p[1] - half, p[0] + half, p[1] + half]];
        match icon {
            Icon::Square(_) => {
                if let Some(r) = Rect::from_ltrb(area[0][0], area[0][1], area[0][2], area[0][3]) {
                    self.pix.fill_rect(r, &paint(l.ink), shift, None);
                }
            }
            Icon::Dot(r) => {
                if let Some(c) = PathBuilder::from_circle(p[0], p[1], r) {
                    self.pix.fill_path(&c, &faint(l.ink, 0.8), FillRule::Winding, shift, None);
                }
                // The trunk of a tree.
                if let Some(c) = PathBuilder::from_circle(p[0], p[1], 1.2).filter(|_| r >= 7.0) {
                    self.pix.fill_path(&c, &paint(0xA07850), FillRule::Winding, shift, None);
                }
            }
            Icon::Letter(t) | Icon::Boxed(t) => {
                let boxed = matches!(icon, Icon::Boxed(_));
                let px = if boxed { 11.0 } else { 18.0 };
                let Some(word) = letters(t, px, Face::Bold) else { return };
                if let Some(shape) = rounded(p, 7.0, 7.0, 1.5).filter(|_| boxed) {
                    self.pix.fill_path(&shape, &paint(l.ink), FillRule::Winding, shift, None);
                }
                let (ink, halo) = if boxed { (0xFFFFFF, (0, 0.0)) } else { (l.ink, l.halo) };
                let own = Label { rank: 0.0, text: String::new(), spot: Spot::Icon(p, icon), px, face: Face::Bold, ink, halo, apart: 0.0, stop: false };
                self.write_lines(&own, &[word], p);
            }
            Icon::Symbol(name) => {
                let Some(s) = symbol(name) else { return };
                let Some(shape) = path(&s.rings, true) else { return };
                let at = Transform::from_translate((p[0] - s.size[0] / 2.0).round(), (p[1] - s.size[1] / 2.0).round()).post_concat(shift);
                self.pix.stroke_path(&shape, &faint(0xFFFFFF, 0.6), &stroke(1.6, LineCap::Round, None), at, None);
                self.pix.fill_path(&shape, &paint(l.ink), FillRule::Winding, at, None);
            }
            Icon::None => {}
        }
    }
}

fn half_of(icon: Icon) -> f32 {
    match icon {
        Icon::Square(s) => s / 2.0,
        Icon::Dot(r) => r,
        _ => 7.0,
    }
}

fn rounded(c: P, hx: f32, hy: f32, r: f32) -> Option<Path> {
    let (l, t, rt, b) = (c[0] - hx, c[1] - hy, c[0] + hx, c[1] + hy);
    let mut p = PathBuilder::new();
    p.move_to(l + r, t);
    p.line_to(rt - r, t);
    p.quad_to(rt, t, rt, t + r);
    p.line_to(rt, b - r);
    p.quad_to(rt, b, rt - r, b);
    p.line_to(l + r, b);
    p.quad_to(l, b, l, b - r);
    p.line_to(l, t + r);
    p.quad_to(l, t, l + r, t);
    p.close();
    p.finish()
}

fn draw_labels(pix: &mut Pixmap, z: u8, big: f32, all: &mut [Label]) {
    let side = pix.width() as f32 / big;
    let start = |l: &Label| match &l.spot {
        Spot::At { p, .. } | Spot::Badge(p, _) | Spot::Icon(p, _) => *p,
        Spot::Along(line) => line.first().copied().unwrap_or_default(),
    };
    all.sort_by(|a, b| a.rank.total_cmp(&b.rank).then_with(|| a.text.cmp(&b.text)).then(start(a)[0].total_cmp(&start(b)[0])));
    let mut out = Labels { pix, side, grow: Transform::from_scale(big, big), taken: Vec::new(), stops: Vec::new(), written: Vec::new(), badges: Vec::new(), badge_gap: if z <= 12 { 70.0 } else { 30.0 } };
    let near = |p: P| p.iter().all(|v| (0.0..=side).contains(v));
    for l in all.iter() {
        match &l.spot {
            Spot::At { p, down, wrap } if near(*p) => {
                // A stop's name goes on the other side of the stop when there is no room on its own.
                if !out.at_point(l, *p, *down, *wrap) && l.stop {
                    out.at_point(l, *p, -*down, *wrap);
                }
            }
            Spot::Badge(p, fill) => out.badge(l, *p, *fill),
            Spot::Icon(p, icon) if near(*p) => out.icon(l, *p, *icon),
            Spot::Along(line) => out.along(l, line),
            _ => {}
        }
    }
    for (l, p) in std::mem::take(&mut out.stops) {
        match l.spot {
            Spot::Icon(_, icon) => out.draw_icon(l, p, icon),
            _ => {
                if let Some(word) = letters(&l.text, l.px, l.face) {
                    out.write_lines(l, &[word], p);
                }
            }
        }
    }
}

/// Lines, towers (a crossed square) and poles.
fn draw_power(pix: &mut Pixmap, z: u8, shapes: &[Shaped], at: Transform, mask: Option<&Mask>) {
    let ink = faint(0x666666, if z >= 17 { 0.85 } else { 0.6 });
    for s in shapes.iter().filter(|s| s.layer == "power") {
        let thin = stroke(if z >= 17 { 0.9 } else { 0.6 }, LineCap::Butt, None);
        if s.f.shape == Shape::Line {
            if let Some(line) = path(s.parts.iter(), false) {
                pix.stroke_path(&line, &ink, &thin, at, mask);
            }
            continue;
        }
        let tower = s.f.tag("kind") == "tower";
        let r = match (tower, z) {
            (true, 17..) => 3.5,
            (true, _) => 2.0,
            _ => 1.2,
        };
        for &[x, y] in s.parts.iter().flatten() {
            let Some(square) = Rect::from_ltrb(x - r, y - r, x + r, y + r) else { continue };
            if !tower || z < 17 {
                pix.fill_rect(square, &ink, at, mask);
                continue;
            }
            pix.fill_rect(square, &faint(0xFFFFFF, 0.8), at, mask);
            let mut b = PathBuilder::new();
            b.push_rect(square);
            for d in [r, -r] {
                b.move_to(x - r, y - d);
                b.line_to(x + r, y + d);
            }
            if let Some(shape) = b.finish() {
                pix.stroke_path(&shape, &ink, &thin, at, mask);
            }
        }
    }
}

/// The same line, `by` pixels to the right of it.
fn beside(line: &[P], by: f32) -> Vec<P> {
    (0..line.len())
        .map(|i| {
            let (a, b) = (line[i.saturating_sub(1)], line[(i + 1).min(line.len() - 1)]);
            let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
            let len = dx.hypot(dy).max(1e-3);
            [line[i][0] - dy / len * by, line[i][1] + dx / len * by]
        })
        .collect()
}

/// Small arrows that show which way traffic may go.
fn arrows(pix: &mut Pixmap, parts: &[&Vec<P>], back: bool, at: Transform, mask: Option<&Mask>) {
    let mut b = PathBuilder::new();
    for line in parts {
        let mut left = 45.0;
        for w in line.windows(2) {
            let (dx, dy) = (w[1][0] - w[0][0], w[1][1] - w[0][1]);
            let len = dx.hypot(dy);
            while left < len {
                let c = [w[0][0] + dx * left / len, w[0][1] + dy * left / len];
                let (ux, uy) = if back { (-dx / len, -dy / len) } else { (dx / len, dy / len) };
                let q = |a: f32, s: f32| (c[0] + a * ux - s * uy, c[1] + a * uy + s * ux);
                for (i, (a, s)) in [(-5.0, -0.7), (0.5, -0.7), (0.5, -2.2), (5.0, 0.0), (0.5, 2.2), (0.5, 0.7), (-5.0, 0.7)].into_iter().enumerate() {
                    let (x, y) = q(a, s);
                    if i == 0 { b.move_to(x, y) } else { b.line_to(x, y) }
                }
                b.close();
                left += 110.0;
            }
            left -= len;
        }
    }
    if let Some(p) = b.finish() {
        pix.fill_path(&p, &paint(0x6C70D5), FillRule::Winding, at, mask);
    }
}

fn reserve(kind: &str) -> bool {
    matches!(kind, "nature_reserve" | "national_park")
}

struct Way<'a> {
    road: Road,
    feature: &'a Feature,
    parts: Vec<&'a Vec<P>>,
    /// Tunnels below, bridges on top.
    level: i8,
}

/// Ways that look the same, drawn in one go: much faster than one by one.
struct Bundle {
    road: Road,
    level: i8,
    path: Path,
    /// Those of them not open to everyone.
    private: Option<Path>,
}

fn bundles(ways: &[Way], z: u8) -> Vec<Bundle> {
    let same = |a: &Way, b: &Way| a.road == b.road && a.level == b.level;
    let bundle = |group: &[Way]| {
        let closed = |w: &&Way| matches!(w.feature.tag("access"), "no" | "private");
        let (road, level) = (group[0].road, group[0].level);
        let marked = z >= 15 && road.rank <= 4 && road.look == Look::Street;
        let private = marked.then(|| path(group.iter().filter(closed).flat_map(|w| w.parts.iter().copied()), false)).flatten();
        Some(Bundle { road, level, path: path(group.iter().flat_map(|w| w.parts.iter().copied()), false)?, private })
    };
    ways.chunk_by(same).filter_map(bundle).collect()
}

fn draw_roads(pix: &mut Pixmap, z: u8, ways: &[Way], circles: &[P], shift: Transform, mask: Option<&Mask>) {
    let round = |pix: &mut Pixmap, extra: f32, rgb: u32| {
        let Some(r) = turning_circle(z) else { return };
        for c in circles.iter().filter_map(|c| PathBuilder::from_circle(c[0], c[1], r + extra)) {
            pix.fill_path(&c, &paint(rgb), FillRule::Winding, shift, mask);
        }
    };
    let bundles = bundles(ways, z);
    for level in -1..=1 {
        let here = || bundles.iter().filter(move |w| w.level == level);
        // All outlines before all fillings, so that crossings look joined.
        if level == 0 {
            round(pix, 0.7, if z >= 17 { 0x8E8E8E } else { 0xB4B4B4 });
        }
        for w in here() {
            let r = &w.road;
            let wide = r.width + if z >= 17 { 1.6 } else { 1.2 };
            let footbridge = matches!(r.look, Look::Dashed(..));
            if level == 1 && z >= 13 && !(footbridge && z >= 17) && (r.look != Look::Line || r.rank >= 10) {
                // The black edges of a bridge.
                pix.stroke_path(&w.path, &faint(0x000000, 0.85), &stroke(wide + 1.6, LineCap::Butt, None), shift, mask);
                if r.look != Look::Street {
                    pix.stroke_path(&w.path, &paint(0xFFFFFF), &stroke(wide, LineCap::Butt, None), shift, mask);
                }
            } else if r.look == Look::Street && r.casing != 0 && r.width >= if z < 13 { 2.5 } else { 1.9 } {
                let (cap, dash) = if level < 0 { (LineCap::Butt, Some([4.0, 2.0])) } else { (LineCap::Round, None) };
                pix.stroke_path(&w.path, &paint(r.casing), &stroke(wide, cap, dash), shift, mask);
            }
        }
        if level == 0 {
            round(pix, 0.0, 0xFFFFFF);
        }
        for w in here() {
            let r = &w.road;
            let strength = if level < 0 { 0.55 } else { 1.0 };
            match r.look {
                Look::Street => {
                    if level < 0 {
                        pix.stroke_path(&w.path, &paint(0xF4F2EE), &stroke(r.width, LineCap::Round, None), shift, mask);
                    }
                    pix.stroke_path(&w.path, &faint(r.fill, strength), &stroke(r.width, LineCap::Round, None), shift, mask);
                    if let Some(private) = &w.private {
                        let line = stroke((r.width * 0.9).min(6.0), LineCap::Butt, Some([6.0, 8.0]));
                        pix.stroke_path(private, &faint(0xEFA9A9, 0.6), &line, shift, mask);
                    }
                }
                Look::Dashed(on, off) => {
                    if z >= 15 && r.rank == 1 && r.fill != 0x3C3C3C {
                        pix.stroke_path(&w.path, &faint(0xFFFFFF, 0.4), &stroke(r.width + 1.6, LineCap::Round, None), shift, mask);
                    }
                    pix.stroke_path(&w.path, &faint(r.fill, strength), &stroke(r.width, LineCap::Butt, Some([on, off])), shift, mask);
                }
                Look::Building => {
                    pix.stroke_path(&w.path, &paint(0xFFFFFF), &stroke(r.width, LineCap::Butt, None), shift, mask);
                    let dash = stroke(r.width, LineCap::Butt, Some([r.width, r.width]));
                    pix.stroke_path(&w.path, &paint(r.fill), &dash, shift, mask);
                }
                Look::Line => pix.stroke_path(&w.path, &faint(r.fill, strength), &stroke(r.width, LineCap::Butt, None), shift, mask),
                Look::Railway => {
                    pix.stroke_path(&w.path, &faint(r.fill, strength), &stroke(r.width, LineCap::Butt, None), shift, mask);
                    if z >= 14 {
                        let inside = stroke(r.width - 1.6, LineCap::Butt, Some([8.0, 8.0]));
                        pix.stroke_path(&w.path, &paint(0xFFFFFF), &inside, shift, mask);
                    }
                }
            }
        }
    }
    if z >= 16 {
        for w in ways.iter().filter(|w| w.road.look == Look::Street && w.road.rank >= 2) {
            match w.feature.tag("oneway") {
                "yes" => arrows(pix, &w.parts, false, shift, mask),
                "-1" => arrows(pix, &w.parts, true, shift, mask),
                _ => {}
            }
        }
    }
}

struct Shaped<'a> {
    layer: &'a str,
    f: &'a Feature,
    parts: Vec<Vec<P>>,
    place: Place,
    extent: f32,
    size: f32,
    around: Box4,
    /// From the details rather than the basemap.
    extra: bool,
}

impl Shaped<'_> {
    fn meets(&self, view: &Box4) -> bool {
        meets(&self.around, view)
    }
}

/// What the tiles of one zoom level hold.
struct Level<'a> {
    shapes: Vec<Shaped<'a>>,
    squares: Option<Vec<Rect>>,
}

fn bounds<'a>(points: impl Iterator<Item = &'a P>) -> Box4 {
    points.fold([f32::MAX, f32::MAX, f32::MIN, f32::MIN], |b, p| [b[0].min(p[0]), b[1].min(p[1]), b[2].max(p[0]), b[3].max(p[1])])
}

/// Everything but the names. Four quarters at the same time, as this takes longest. Lines are kept
/// whole, so that dashes and arrows continue from one quarter to the next.
fn in_quarters(z: u8, side: u32, big: f32, ground: u32, levels: &[Level]) -> Option<Pixmap> {
    let half = side / 2;
    let quarters: Vec<Pixmap> =
        [(0, 0), (half, 0), (0, half), (half, half)].into_par_iter().map(|from| draw_part(z, from, half, side, big, ground, levels)).collect::<Option<_>>()?;
    let mut out = Pixmap::new(side, side)?;
    let (row, half) = (side as usize * 4, half as usize);
    for (y, line) in out.data_mut().chunks_exact_mut(row).enumerate() {
        let (left, right) = line.split_at_mut(row / 2);
        for (x, to) in [left, right].into_iter().enumerate() {
            to.copy_from_slice(&quarters[y / half * 2 + x].data()[y % half * row / 2..][..row / 2]);
        }
    }
    Some(out)
}

fn draw_part(z: u8, from: (u32, u32), wide: u32, side: u32, big: f32, ground: u32, levels: &[Level]) -> Option<Pixmap> {
    let mut pix = Pixmap::new(wide, wide)?;
    pix.fill(colour(ground, 1.0));
    let (x, y, w) = (from.0 as f32 / big, from.1 as f32 / big, wide as f32 / big);
    let shift = Transform::from_scale(big, big).pre_translate(-x, -y);
    let (lo, hi) = (-24.0, side as f32 / big + 24.0);
    // With room for the widest line.
    let view = [x - 34.0, y - 34.0, x + w + 34.0, y + w + 34.0];
    fn within(parts: &[Vec<P>], view: Box4) -> impl Iterator<Item = &Vec<P>> {
        parts.iter().filter(move |p| meets(&bounds(p.iter()), &view))
    }
    let mut ripples = Pixmap::new(4, 4)?;
    ripples.fill_rect(Rect::from_xywh(0.0, 0.0, 4.0, 1.0)?, &paint(0x9EC3B1), Transform::identity(), None);
    let here = |parts| within(parts, view);
    let edge = |s: &Shaped| path(within(&edges(s.f, s.extent, &s.place, lo, hi), view), false);
    for Level { shapes, squares } in levels {
        let mask = squares.as_ref().and_then(|squares| {
            let mut m = Mask::new(wide, wide)?;
            for r in squares {
                m.fill_path(&PathBuilder::from_rect(*r), FillRule::Winding, false, shift);
            }
            Some(m)
        });
        for layer in ["earth", "landcover", "landuse", "water", "buildings"] {
            // Wetland that the basemap has as open water: what grows there shows instead.
            let dry = || shapes.iter().filter(|s| s.layer == "dry" && s.meets(&view));
            let wet_mask = (layer == "water" && dry().next().is_some()).then(|| {
                let mut m = Mask::new(wide, wide)?;
                for s in dry() {
                    m.fill_path(&path(here(&s.parts), true)?, FillRule::EvenOdd, true, shift);
                }
                m.invert();
                if let Some(squares) = squares {
                    let mut all = PathBuilder::new();
                    squares.iter().for_each(|r| all.push_rect(*r));
                    m.intersect_path(&all.finish()?, FillRule::Winding, false, shift);
                }
                Some(m)
            }).flatten();
            let mask = wet_mask.as_ref().or(mask.as_ref());
            let hatch = |pix: &mut Pixmap, shape: &Path, mask: Option<&Mask>| {
                let mut water = Paint { anti_alias: true, ..Paint::default() };
                water.shader = Pattern::new(ripples.as_ref(), SpreadMode::Repeat, FilterQuality::Nearest, 1.0, Transform::identity());
                pix.fill_path(shape, &water, FillRule::EvenOdd, shift, mask);
            };
            if layer == "buildings" {
                for s in dry() {
                    if let Some(shape) = path(here(&s.parts), true) {
                        hatch(&mut pix, &shape, mask);
                    }
                }
            }
            let mut own: Vec<(u8, bool, f32, &Shaped)> = shapes
                .iter()
                .filter(|s| s.layer == layer && s.meets(&view))
                .map(|s| (area_order(s.f.tag("kind")), s.extra, -s.size, s))
                .collect();
            // Small areas on top of large ones.
            own.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)).then(a.2.total_cmp(&b.2)));
            for (.., s) in own {
                let kind = s.f.tag("kind");
                match s.f.shape {
                    Shape::Area => {
                        if let (Some(rgb), Some(shape)) = (area_colour(layer, kind, z), path(here(&s.parts), true)) {
                            pix.fill_path(&shape, &faint(rgb, area_strength(kind)), FillRule::EvenOdd, shift, mask);
                            if kind == "wetland" {
                                hatch(&mut pix, &shape, mask);
                            }
                        }
                        if let Some((rgb, strength, width)) = area_outline(layer, kind, z).filter(|_| !reserve(kind))
                            && let Some(line) = edge(s)
                        {
                            pix.stroke_path(&line, &faint(rgb, strength), &stroke(width, LineCap::Butt, None), shift, mask);
                        }
                    }
                    Shape::Line if layer == "water" => {
                        if let Some(shape) = path(here(&s.parts), false) {
                            let main = matches!(kind, "river" | "canal");
                            let w = if main { 0.8 + 0.6 * (f32::from(z) - 9.0).max(0.0) } else { 0.5 + 0.3 * (f32::from(z) - 12.0).max(0.0) };
                            pix.stroke_path(&shape, &paint(WATER), &stroke(w, LineCap::Round, None), shift, mask);
                        }
                    }
                    _ => {}
                }
            }
        }
        // The edges of reserves lie on top of whatever grows there.
        for s in shapes.iter().filter(|s| s.layer == "landuse" && reserve(s.f.tag("kind")) && s.meets(&view)) {
            if let Some((rgb, strength, width)) = area_outline(s.layer, s.f.tag("kind"), z)
                && let Some(line) = edge(s)
            {
                for (strength, width) in [(0.3, width * 3.0), (strength, width)] {
                    pix.stroke_path(&line, &faint(rgb, strength), &stroke(width, LineCap::Butt, None), shift, mask.as_ref());
                }
            }
        }
        let circles: Vec<P> = shapes
            .iter()
            .filter(|s| s.layer == "pois" && matches!(s.f.tag("kind"), "turning_circle" | "turning_loop"))
            .filter_map(|s| s.parts.first()?.first().copied())
            .collect();
        let mut ways: Vec<Way> = shapes
            .iter()
            .filter(|s| s.layer == "roads" && s.f.shape == Shape::Line && s.meets(&view))
            .filter_map(|s| {
                let level = if !s.f.tag("is_tunnel").is_empty() { -1 } else { i8::from(!s.f.tag("is_bridge").is_empty()) };
                Some(Way { road: road(s.f, z)?, feature: s.f, parts: here(&s.parts).collect(), level })
            })
            .collect();
        ways.sort_by(|a, b| {
            let key = |w: &Way| (w.level, w.road.rank, w.road.fill);
            key(a).cmp(&key(b)).then(a.road.width.total_cmp(&b.road.width))
        });
        draw_roads(&mut pix, z, &ways, &circles, shift, mask.as_ref());
        draw_power(&mut pix, z, shapes, shift, mask.as_ref());
        for s in shapes.iter().filter(|s| s.layer == "borders" && z >= 14 && s.meets(&view)) {
            // Councils' borders are in the basemap.
            if let Some(shape) = path(here(&s.parts), false).filter(|_| s.f.tag("council").is_empty()) {
                pix.stroke_path(&shape, &faint(0x8A4C8E, 0.6), &stroke(1.0, LineCap::Butt, Some([4.0, 3.0])), shift, mask.as_ref());
            }
        }
        for s in shapes.iter().filter(|s| s.layer == "boundaries" && s.f.shape == Shape::Line) {
            let line = match s.f.tag("kind") {
                "country" => Some((0x9A4FA8, stroke(1.2, LineCap::Butt, None))),
                "region" if z >= 4 => Some((0x9A4FA8, stroke(0.8, LineCap::Butt, Some([5.0, 3.0])))),
                "county" if z >= 11 => Some((0x8A4C8E, stroke(1.4, LineCap::Butt, Some([5.0, 3.0])))),
                _ => None,
            };
            if let (Some((rgb, line)), Some(shape)) = (line, path(here(&s.parts), false)) {
                pix.stroke_path(&shape, &faint(rgb, 0.6), &line, shift, mask.as_ref());
            }
        }
    }
    Some(pix)
}

/// Draw a square block of `side` pixels whose first tile is `first` at zoom `z`.
/// Returns RGBA rows. `tiles` may be of lower zoom, and must be sorted by zoom.
/// `details` lie on top of the finest tiles, in fractions of the picture.
pub fn draw(z: u8, first: (u32, u32), side: u32, tiles: &[(TileCoord, VectorTile)], details: Option<&[Detail]>) -> Option<Vec<u8>> {
    // The online tiles end at `LAST_ZOOM` and are enlarged beyond it. Here the same picture is drawn
    // larger, so that names and symbols grow alike but stay sharp.
    let grow = 1u32 << z.saturating_sub(LAST_ZOOM);
    let (z, first, whole, side) = (z.min(LAST_ZOOM), (first.0 / grow, first.1 / grow), side, side / grow);
    let any = |name: &str| tiles.iter().any(|t| t.1.layers.iter().any(|l| l.name == name));
    // Open sea has no land shape at all.
    let ground = if any("earth") || any("water") { WATER } else { LAND };
    let (lo, hi) = (-24.0, side as f32 + 24.0);
    let mut texts = Vec::new();
    let mut levels: Vec<Level> = Vec::new();
    let mut start = 0;
    // One zoom level at a time: finer tiles cover the rough ones completely.
    while start < tiles.len() {
        let level = tiles[start].0.z;
        let end = start + tiles[start..].iter().take_while(|t| t.0.z == level).count();
        let group = &tiles[start..end];
        start = end;
        let up = z - level;
        let size = 256.0 * 2f64.powi(i32::from(up));
        // Which squares this level fills, when it does not fill them all.
        let squares = (end < tiles.len() || start != group.len()).then(|| {
            let corner = |v: u32, f: u32| (f64::from(v) * size - f64::from(f) * 256.0).clamp(0.0, f64::from(side)) as f32;
            group.iter().filter_map(|(c, _)| {
                Rect::from_ltrb(corner(c.x, first.0), corner(c.y, first.1), corner(c.x + 1, first.0), corner(c.y + 1, first.1))
            }).collect::<Vec<Rect>>()
        });
        let mut shapes: Vec<Shaped> = Vec::new();
        let mut sources: Vec<(Place, f64, &str, f32, &[Feature], bool)> = Vec::new();
        for (c, t) in group {
            for l in &t.layers {
                let place = Place {
                    scale: (size / f64::from(l.extent)) as f32,
                    origin: [
                        (f64::from(c.x) * size - f64::from(first.0) * 256.0) as f32,
                        (f64::from(c.y) * size - f64::from(first.1) * 256.0) as f32,
                    ],
                };
                sources.push((place, size, &l.name, l.extent, &l.features, false));
            }
        }
        if end == tiles.len() {
            let place = Place { scale: side as f32, origin: [0.0, 0.0] };
            sources.extend(details.unwrap_or_default().iter().map(|d| (place, f64::from(side), d.layer.as_str(), 1.0, std::slice::from_ref(&d.feature), true)));
        }
        {
            for (place, size, layer, extent, features, extra) in sources {
                for f in features {
                    // The details know all car parks, the basemap only some.
                    if details.is_some() && !extra && f.tag("kind") == "parking" {
                        continue;
                    }
                    let parts = f.paths.iter().map(|p| p.iter().map(|&q| place.put(q)).collect::<Vec<P>>());
                    // Before cutting, so that it does not depend on the edges of this picture.
                    let whole = if f.shape == Shape::Area { size_of(&parts.clone().collect::<Vec<_>>()) } else { 0.0 };
                    // See-through areas must not overlap where two tiles meet.
                    let own = |p: Vec<P>| {
                        if area_strength(f.tag("kind")) == 1.0 || f.shape != Shape::Area {
                            return p;
                        }
                        let [x, y] = place.origin;
                        let local = cut_ring(p.into_iter().map(|q| [q[0] - x, q[1] - y]).collect(), 0.0, size as f32);
                        local.into_iter().map(|q| [q[0] + x, q[1] + y]).collect()
                    };
                    let parts = parts.map(own);
                    let parts: Vec<Vec<P>> = match f.shape {
                        Shape::Area => parts.map(|p| cut_ring(p, lo, hi)).filter(|p| p.len() > 2).collect(),
                        Shape::Line => parts.flat_map(|p| cut_line(&p, lo, hi)).collect(),
                        // Points in the margin belong to the tile next door.
                        Shape::Point => {
                            let own = |p: &Vec<P>| p.iter().all(|q| (0..2).all(|a| {
                                let from = place.origin[a];
                                q[a] >= from && q[a] < from + size as f32
                            }));
                            parts.filter(|p| layer == "power" || own(p)).collect()
                        }
                    };
                    if !parts.is_empty() {
                        let around = bounds(parts.iter().flatten());
                        shapes.push(Shaped { layer, f, parts, place, extent, size: whole, around, extra });
                    }
                }
            }
        }
        for s in &shapes {
            let kind = s.f.tag("kind");
            let campus = s.layer == "pois" && matches!(kind, "school" | "university" | "college");
            let across = s.parts[0].first().filter(|_| campus).and_then(|&p| {
                let own = |g: &&Shaped| g.layer == "landuse" && g.f.tag("kind") == kind && g.parts.iter().any(|r| holds(r, p));
                shapes.iter().find(own).map(|g| g.size.sqrt())
            });
            labels(z, s.layer, s.f, across, &s.parts, &mut texts);
        }
        levels.push(Level { shapes, squares });
    }
    let mut pix = in_quarters(z, whole, grow as f32, ground, &levels)?;
    draw_labels(&mut pix, z, grow as f32, &mut texts);
    // Everything is opaque, so premultiplied and plain colours are the same.
    Some(pix.take())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shapes_are_cut_to_the_picture() {
        let huge = vec![[-1e6, -1e6], [1e6, -1e6], [1e6, 1e6], [-1e6, 1e6]];
        let cut = cut_ring(huge, 0.0, 100.0);
        assert!(cut.len() >= 4 && cut.iter().flatten().all(|v| (0.0..=100.0).contains(v)));
        assert!(cut_ring(vec![[200.0, 0.0], [300.0, 0.0], [300.0, 50.0]], 0.0, 100.0).is_empty());
        let line = cut_line(&[[-50.0, 50.0], [50.0, 50.0], [150.0, 50.0], [150.0, 500.0], [50.0, 500.0], [50.0, 50.0]], 0.0, 100.0);
        assert_eq!(line, [vec![[0.0, 50.0], [50.0, 50.0], [100.0, 50.0]], vec![[50.0, 100.0], [50.0, 50.0]]]);
    }

    #[test]
    fn names_follow_streets_and_are_never_upside_down() {
        let word = letters("High Street", 10.0, Face::Plain).unwrap();
        let line = [[200.0, 0.0], [100.0, 6.0], [0.0, 0.0]];
        let spots = along(&line, &word, 200.0, 4.0);
        assert_eq!(spots.len(), 1);
        assert!(spots[0][0].windows(2).all(|w| w[0].0[0] < w[1].0[0]), "reads from left to right");
        assert!(spots[0][0].iter().all(|s| s.1.cos() > 0.9));
        let corner = [[0.0, 0.0], [50.0, 0.0], [50.0, 50.0]];
        assert!(along(&corner, &word, 200.0, 4.0).is_empty(), "no letters around a corner");
        assert!(along(&[[0.0, 0.0], [20.0, 0.0]], &word, 200.0, 4.0).is_empty(), "too short");
        assert!(along(&[[0.0, 0.0], [900.0, 0.0]], &word, 200.0, 4.0).len() >= 3, "long streets are named again");
    }

    fn feature(shape: Shape, tags: &[(&str, &str)], path: &[P]) -> Feature {
        Feature { shape, tags: tags.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect(), paths: vec![path.to_vec()] }
    }

    fn picture(z: u8, layers: Vec<(&str, Vec<Feature>)>) -> impl Fn(u32, u32) -> u32 {
        let layers = layers.into_iter().map(|(name, features)| crate::vector_tile::Layer { name: name.to_owned(), extent: 1024.0, features });
        let tile = VectorTile { layers: layers.collect() };
        let rgba = draw(z, (0, 0), 1024, &[(TileCoord::new(15, 0, 0), tile)], None).unwrap();
        move |x, y| {
            let i = ((y * 1024 + x) * 4) as usize;
            u32::from_be_bytes([0, rgba[i], rgba[i + 1], rgba[i + 2]])
        }
    }

    #[test]
    fn bushland_shows_on_parks_at_every_zoom() {
        let square = |r: f32| [[0.0, 0.0], [r, 0.0], [r, r], [0.0, r]];
        // Which of the two is larger changes from tile to tile.
        for (park, wood) in [(1000.0, 1024.0), (1024.0, 1000.0), (1024.0, 1024.0)] {
            for z in 15..=20 {
                let areas = vec![
                    feature(Shape::Area, &[("kind", "wood")], &square(wood)),
                    feature(Shape::Area, &[("kind", "park")], &square(park)),
                ];
                assert_eq!(picture(z, vec![("landuse", areas)])(100, 100), 0x8DC56C, "zoom {z}, park {park}, wood {wood}");
            }
        }
    }

    #[test]
    fn details_lie_on_the_basemap() {
        let all = [[0.0, 0.0], [1024.0, 0.0], [1024.0, 1024.0], [0.0, 1024.0]];
        let half = [[0.0, 0.0], [0.5, 0.0], [0.5, 1.0], [0.0, 1.0]];
        let layer = |name: &str, kind: &str| crate::vector_tile::Layer { name: name.into(), extent: 1024.0, features: vec![feature(Shape::Area, &[("kind", kind)], &all)] };
        let tiles = [(TileCoord::new(13, 0, 0), VectorTile { layers: vec![layer("landuse", "wood"), layer("water", "water")] })];
        let detail = |layer: &str, kind: &str| [Detail { layer: layer.into(), feature: feature(Shape::Area, &[("kind", kind)], &half) }];
        let at = |details: Option<&[Detail]>, x: usize, y: usize| {
            let rgba = draw(15, (0, 0), 1024, &tiles, details).unwrap();
            let i = (y * 1024 + x) * 4;
            u32::from_be_bytes([0, rgba[i], rgba[i + 1], rgba[i + 2]])
        };
        assert_eq!(at(None, 101, 102), WATER);
        // Wetland: the wood shows between ripples, and the other half stays water.
        assert_eq!(at(Some(&detail("dry", "")), 101, 102), 0x8DC56C);
        assert_ne!(at(Some(&detail("dry", "")), 101, 100), 0x8DC56C);
        assert_eq!(at(Some(&detail("dry", "")), 900, 102), WATER);
    }

    #[test]
    fn stops_on_a_named_street_keep_their_names() {
        // The sizes at zoom 20 are those of zoom 19 enlarged, as with the online tiles.
        for (z, by) in [(19, 1), (20, 2)] {
            let p = [32.0, 32.0];
            let street = feature(Shape::Line, &[("kind", "minor_road"), ("kind_detail", "residential"), ("name", "High Street")], &[[0.0, 32.0], [64.0, 32.0]]);
            let stop = feature(Shape::Point, &[("kind", "bus_stop"), ("name", "Low Street/High Street")], &[p]);
            let at = picture(z, vec![("roads", vec![street]), ("pois", vec![stop])]);
            let scale = 1 << (z - 17);
            let (cx, cy) = (32 * scale, 32 * scale);
            let blue = |c: u32| c & 0xFF > 0xB0 && c >> 16 < 0x50;
            let count = |x: std::ops::Range<u32>, y: std::ops::Range<u32>, ink: &dyn Fn(u32) -> bool| {
                y.flat_map(|y| x.clone().map(move |x| (x, y))).filter(|&(x, y)| ink(at(x, y))).count()
            };
            assert!(count(cx - 5 * by..cx + 5 * by, cy - 5 * by..cy + 5 * by, &blue) > 20, "symbol at zoom {z}");
            let wide = (0..1024).filter(|&x| (cy + 8 * by..cy + 20 * by).any(|y| blue(at(x, y)))).count() as u32;
            assert!((60 * by..200 * by).contains(&wide), "name at zoom {z}: {wide}");
            assert!(count(0..cx * 2, cy - 8 * by..cy + 8 * by, &|c| c == 0x333333) > 10, "street name at zoom {z}");
        }
    }

    #[test]
    fn long_names_take_several_lines() {
        assert_eq!(wrapped("Royal Exhibition Building", 9.0, Face::Bold, 95.0).unwrap().len(), 2);
        assert_eq!(wrapped("Kew", 9.0, Face::Plain, 5.0).unwrap().len(), 1);
    }

    #[test]
    fn unknown_scripts_are_left_out() {
        assert!(letters("Lygon Street", 12.0, Face::Plain).is_some());
        assert!(letters("墨爾本", 12.0, Face::Plain).is_none());
    }

    #[test]
    fn cuts_at_the_border_of_a_tile_are_not_outlined() {
        let ring = vec![[-64.0, 10.0], [100.0, 10.0], [100.0, 90.0], [-64.0, 90.0]];
        let f = Feature { shape: Shape::Area, tags: Default::default(), paths: vec![ring] };
        let place = Place { scale: 1.0, origin: [0.0, 0.0] };
        let lines = edges(&f, 4096.0, &place, -200.0, 200.0);
        assert_eq!(lines, [vec![[-64.0, 10.0], [100.0, 10.0], [100.0, 90.0], [-64.0, 90.0]]]);
    }
}
