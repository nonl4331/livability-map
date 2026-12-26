//! Streets coloured by how stressful they are to ride.

use super::{Feature, Layer};
use crate::state::AppState;
use crate::theme::SwissPalette;
use crate::ui::map_overlays::PaneView;
use eframe::egui::{self, Color32, Pos2, Stroke};
use livability_engine::streets::{RIDE_BACK, RIDE_OUT, StreetKind};

pub static FEATURE: Feature = Feature {
    id: "bike_map",
    name: "Cycling comfort map",
    about: "A map layer colouring paths and streets from calm to stressful for cycling. Appears zoomed in. Paths closed to walkers are missing.",
    layer: Some(Layer { label: "Cycling comfort (zoom in)", draw, key: &KEY }),
    ..Feature::NONE
};

const MIN_ZOOM: f64 = 13.3;

/// By traffic stress: paths first, then streets from level 1 to 4.
const KEY: [(Color32, &str); 5] = [
    (Color32::from_rgb(0x04, 0x78, 0x57), "Off-road path"),
    (Color32::from_rgb(0x4D, 0xA6, 0x7A), "Quiet street"),
    (Color32::from_rgb(0x25, 0x63, 0xEB), "Fine for most adults"),
    (Color32::from_rgb(0xD9, 0x77, 0x06), "For confident riders"),
    (Color32::from_rgb(0xB9, 0x1C, 0x1C), "Busy road, few would ride"),
];

fn colour(stress: u8, is_path: bool) -> Color32 {
    let row = if is_path && stress <= 1 { 0 } else { usize::from(stress.clamp(1, 4)) };
    KEY[row].0
}

fn draw(painter: &egui::Painter, view: &PaneView, state: &AppState, _p: &SwissPalette) {
    let Some(streets) = state.transit.streets().filter(|_| view.camera.zoom >= MIN_ZOOM) else { return };
    let size = [view.rect.width(), view.rect.height()];
    let at = |n: u32| {
        let [x, y] = view.camera.lat_lon_to_screen(streets.coord(n), size);
        Pos2::new(view.rect.min.x + x, view.rect.min.y + y)
    };
    let close = view.camera.zoom >= 15.0;
    for e in streets.edges_within(view.camera.visible_bbox(size)) {
        let is_path = e.kind == StreetKind::Path as u8;
        // Driveways and car parks only clutter the map.
        if e.stress == 0 || e.kind == StreetKind::Service as u8 || e.flags & (RIDE_OUT | RIDE_BACK) == 0 {
            continue;
        }
        // From further out, the quiet back streets are left to speak for themselves.
        if !close && e.stress == 1 && !is_path {
            continue;
        }
        let width = if e.stress >= 3 || is_path { 2.2_f32 } else { 1.4 };
        painter.line_segment([at(e.a), at(e.b)], Stroke::new(width, colour(e.stress, is_path)));
    }
}
