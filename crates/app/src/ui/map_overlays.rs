use crate::render::MapFillCallback;
use crate::state::{AppState, MapTool, Selection};
use crate::theme::SwissPalette;
use eframe::egui::{self, Align2, Color32, CornerRadius, FontId, Pos2, Rect, Stroke, Vec2};
use eframe::egui_wgpu;
use livability_engine::anchors::LandmarkRelationKind;
use livability_engine::camera::MapCamera;
use livability_engine::custom_layers::CustomShape;
use livability_engine::geo::{BoundingBox, LatLon, circle_ring, haversine_km};
use livability_engine::overlays::{OverlayKind, ResolvedScale};
use livability_engine::routing::TransitMode;
use livability_engine::scoring::{FactorMetric, Place};
use livability_engine::user_store::UserPolygonRole;

const INK: Color32 = Color32::from_rgb(0x11, 0x11, 0x10);

/// Where a pane is and what it is showing; everything `draw_map_vector_overlays` needs besides state.
pub struct PaneView<'a> {
    pub rect: Rect,
    pub viewport_id: u8,
    pub camera: &'a MapCamera,
    pub scale: ResolvedScale,
    /// Areas already used by pane chrome (view tag, tool banner) that labels must avoid.
    pub reserved: Vec<Rect>,
}

/// Paint the overlay stack bottom-to-top in the user's order, then selection, labels, tool drafts,
/// scale bar and tooltip on top of everything.
pub fn draw_map_vector_overlays(
    painter: &egui::Painter,
    view: &PaneView<'_>,
    state: &AppState,
    p: &SwissPalette,
) {
    let map_rect = view.rect;
    let camera = view.camera;
    // From here the whole city is a few pixels wide, and its lines only make spikes.
    if camera.zoom < 6.0 {
        return;
    }
    let vp = [map_rect.width(), map_rect.height()];
    let to_pos = |ll: LatLon| -> Pos2 {
        let pt = camera.lat_lon_to_screen(ll, vp);
        Pos2::new(map_rect.min.x + pt[0], map_rect.min.y + pt[1])
    };
    let project = |ring: &[LatLon]| -> Vec<Pos2> { ring.iter().map(|&ll| to_pos(ll)).collect() };

    let mut labels = LabelLayout::new(map_rect);
    // Scale bar corner (painted last, so no layer can cover it).
    labels.taken.push(Rect::from_min_max(
        Pos2::new(map_rect.min.x, map_rect.max.y - 42.0),
        Pos2::new(map_rect.min.x + 210.0, map_rect.max.y),
    ));
    labels.taken.extend(view.reserved.iter().copied());

    // The freshness audit recolours the same polygons, so only one of the two fills is drawn.
    let fill_kind = if state.overlays.is_visible(&OverlayKind::FreshnessDiagnostic) {
        OverlayKind::FreshnessDiagnostic
    } else {
        OverlayKind::LivabilityFill
    };

    let by_travel_time = state.overlays.shades_travel_time();
    if by_travel_time {
        // Takes the place of the livability fill, under everything else.
        draw_travel_shading(painter, state, state.overlays.opacity_of(&OverlayKind::TransitIsochrone), &to_pos);
    }
    for layer in state.overlays.layers.iter().rev() {
        if !state.overlays.is_visible(&layer.kind) {
            continue;
        }
        let alpha = layer.opacity;
        match &layer.kind {
            OverlayKind::LivabilityFill | OverlayKind::FreshnessDiagnostic => {
                if layer.kind == fill_kind && !by_travel_time {
                    painter.add(egui_wgpu::Callback::new_paint_callback(
                        map_rect,
                        MapFillCallback {
                            viewport_id: view.viewport_id,
                            visible: view.camera.visible_bbox([view.rect.width(), view.rect.height()]),
                            active_scale: view.scale,
                        },
                    ));
                    if state.overlays.show_polygon_outlines {
                        draw_outlines(painter, view, state, &project);
                    }
                }
            }
            OverlayKind::FloodOverlay => {
                let col = p.ink_primary.gamma_multiply(alpha);
                let seen = camera.visible_bbox(vp);
                let step = if camera.zoom < 12.0 { 16.0 } else { 8.0 };
                for area in &state.flood_zones {
                    let rings = visible_rings(area, &seen, &project);
                    draw_hatch(painter, map_rect, &rings, step, Stroke::new(1.0_f32, col.gamma_multiply(0.7)));
                    for ring in rings {
                        painter.add(egui::Shape::closed_line(ring, Stroke::new(1.2_f32, col)));
                    }
                }
            }
            OverlayKind::TransitNetwork => {
                let modes = [TransitMode::Tram, TransitMode::Train];
                draw_transit(painter, map_rect, state, camera.zoom, alpha, &modes, &project, &mut labels);
            }
            OverlayKind::BusNetwork => {
                draw_transit(painter, map_rect, state, camera.zoom, alpha, &[TransitMode::Bus], &project, &mut labels);
            }
            OverlayKind::NoiseCorridor => {
                let width = if camera.zoom >= 14.0 { 2.6_f32 } else { 1.8 };
                let stroke = Stroke::new(width, Color32::from_rgb(220, 38, 38).gamma_multiply(alpha));
                for c in &state.noise_corridors {
                    painter.add(egui::Shape::line(project(&c.points), stroke));
                }
            }
            OverlayKind::TransitIsochrone => draw_travel_time(painter, view, state, p, alpha, &to_pos, &mut labels),
            OverlayKind::Supermarkets => {
                draw_supermarkets(painter, map_rect, state, camera.zoom, alpha, &to_pos, &mut labels);
            }
            OverlayKind::LandmarkDistanceBand => {
                let stroke = Stroke::new(1.2_f32, p.cobalt.gamma_multiply(alpha));
                for rel in &state.active_profile().landmark_relations {
                    if !rel.enabled || !rel.show_on_map {
                        continue;
                    }
                    let radii = match rel.kind {
                        LandmarkRelationKind::SweetSpotBand { low_km, high_km, .. } => vec![low_km, high_km],
                        LandmarkRelationKind::Proximity { ideal_km, .. } => vec![ideal_km],
                        LandmarkRelationKind::AvoidanceBuffer { min_km, .. } => vec![min_km],
                        LandmarkRelationKind::BearingSector { center_deg, half_width_deg } => {
                            let pts = project(&sector_ring(rel.landmark_coord, 6.0, center_deg, half_width_deg));
                            draw_dashed_path(painter, map_rect, &pts, true, stroke, 4.0, 4.0);
                            if let Some(&pos) = pts.get(pts.len() / 2) {
                                labels.push(3, pos, rel.label.clone(), 8.8);
                            }
                            continue;
                        }
                    };
                    for r_km in radii {
                        let pts = project(&circle_ring(rel.landmark_coord, r_km as f64, 96));
                        draw_dashed_path(painter, map_rect, &pts, true, stroke, 4.0, 4.0);
                        // First point on screen, so the tag stays visible when the east side is not.
                        if let Some(&pos) = pts.iter().find(|&&q| map_rect.shrink(24.0).contains(q)) {
                            labels.push(3, pos, format!("{r_km} km {}", rel.landmark_name), 8.8);
                        }
                    }
                }
            }
            OverlayKind::CustomGeoJson { layer_id } => {
                let col = Color32::from_rgb(0x7C, 0x3A, 0xED).gamma_multiply(alpha);
                let stroke = Stroke::new(1.8_f32, col);
                if let Some(custom) = state.custom_layers.iter().find(|c| &c.id == layer_id) {
                    for shape in &custom.shapes {
                        match shape {
                            CustomShape::Point(ll) => {
                                painter.circle(to_pos(*ll), 4.0, col, Stroke::new(1.0_f32, Color32::WHITE));
                            }
                            CustomShape::Line(l) => {
                                painter.add(egui::Shape::line(project(l), stroke));
                            }
                            CustomShape::Ring(r) => {
                                painter.add(egui::Shape::closed_line(project(r), stroke));
                            }
                        }
                    }
                }
            }
            OverlayKind::UserAnnotations => {
                draw_annotations(painter, map_rect, state, p, alpha, &project, &mut labels);
            }
        }
    }
    if state.overlays.overlays_enabled {
        for f in state.features.active().filter(|f| state.features.layers_on.contains(f.id)) {
            if let Some(layer) = &f.layer {
                (layer.draw)(painter, view, state, p);
            }
        }
    }

    if state.overlays.is_visible(&fill_kind) || by_travel_time {
        draw_selection(painter, view, state, p, &project, &mut labels);
        if view.scale == ResolvedScale::Suburb && state.overlays.show_suburb_labels {
            push_suburb_labels(state, camera.zoom, &to_pos, &mut labels);
        }
    }

    if state.overlays.overlays_enabled {
        draw_shown_line(painter, map_rect, state, camera.zoom, &project, &mut labels);
    }

    labels.draw(painter, p);
    draw_scale_bar_and_north(painter, map_rect, camera, view.scale, p);
    draw_tool_drafts(painter, map_rect, view.viewport_id, state, p, &to_pos);
    draw_hover_tooltip(painter, view, state, p, &to_pos);
}

/// Travel time as a continuous gradient.
fn draw_travel_shading(painter: &egui::Painter, state: &AppState, alpha: f32, to_pos: &dyn Fn(LatLon) -> Pos2) {
    let (Some(map), Some(grid)) = (&state.travel_map, &state.travel_grid) else { return };
    if let Some(image) = &map.image {
        let (north_west, south_east) = grid.corners();
        let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
        // Streets and place names underneath have to stay readable.
        let tint = Color32::WHITE.gamma_multiply(alpha * 0.82);
        painter.image(image.id(), Rect::from_min_max(to_pos(north_west), to_pos(south_east)), uv, tint);
    }
}

fn draw_travel_time(
    painter: &egui::Painter,
    view: &PaneView<'_>,
    state: &AppState,
    p: &SwissPalette,
    alpha: f32,
    to_pos: &dyn Fn(LatLon) -> Pos2,
    labels: &mut LabelLayout,
) {
    let Some(map) = &state.travel_map else { return };
    let shaded = state.overlays.shades_travel_time();
    let seen = view.camera.visible_bbox([view.rect.width(), view.rect.height()]);
    let count = map.contours.len();
    for (i, (minutes, lines)) in map.contours.iter().enumerate() {
        // Over livability colours the lines need colours of their own; over the gradient, ink will do.
        let color = if shaded {
            p.ink_primary
        } else {
            [
                Color32::from_rgb(15, 118, 110),
                Color32::from_rgb(29, 78, 216),
                Color32::from_rgb(71, 85, 105),
                Color32::from_rgb(100, 100, 98),
            ][i.min(3)]
        };
        let half_hour = *minutes as u32 % 30 == 0;
        let width = if half_hour || i == 0 { 1.7_f32 } else { 1.0 };
        let stroke = Stroke::new(width, color.gamma_multiply(alpha * if shaded { 0.75 } else { 1.0 }));
        let mut tags = 0;
        for line in lines {
            if !BoundingBox::from_points(line).intersects(&seen) {
                continue;
            }
            let pts: Vec<Pos2> = line.iter().map(|&ll| to_pos(ll)).collect();
            // Two tags per time are enough; stagger them so that they do not stack up.
            let inside = view.rect.shrink(30.0);
            let visible: Vec<Pos2> = pts.iter().copied().filter(|q| inside.contains(*q)).collect();
            if tags < 2 && visible.len() > 30 {
                labels.push(2, visible[visible.len() * (i + 1) / (count + 1)], format!("{minutes:.0} min"), 9.2);
                tags += 1;
            }
            painter.add(egui::Shape::line(pts, stroke));
        }
    }
}

fn chain_color(chain: &str) -> Color32 {
    match chain {
        "Coles" => Color32::from_rgb(200, 16, 46),
        "Woolworths" => Color32::from_rgb(22, 122, 62),
        "Aldi" => Color32::from_rgb(20, 60, 140),
        _ => Color32::from_rgb(190, 90, 20),
    }
}

fn draw_supermarkets(
    painter: &egui::Painter,
    map_rect: Rect,
    state: &AppState,
    zoom: f64,
    alpha: f32,
    to_pos: &dyn Fn(LatLon) -> Pos2,
    labels: &mut LabelLayout,
) {
    if zoom < 12.8 {
        return;
    }
    let half = if zoom >= 14.0 { 4.0 } else { 2.8 };
    for shop in &state.supermarkets {
        let pos = to_pos(shop.coord);
        if !map_rect.contains(pos) {
            continue;
        }
        let square = Rect::from_center_size(pos, Vec2::splat(half * 2.0));
        painter.rect_filled(square, CornerRadius::ZERO, chain_color(&shop.chain).gamma_multiply(alpha));
        painter.rect_stroke(square, CornerRadius::ZERO, Stroke::new(1.0_f32, Color32::WHITE), egui::StrokeKind::Outside);
        if zoom >= 14.6 {
            // The suburb is on the map already, so the shop's own name will do.
            let name = shop.name.split(',').next().unwrap_or(&shop.name);
            labels.push(4, pos + Vec2::new(0.0, -13.0), name.to_owned(), 9.2);
        }
    }
}

fn draw_outlines(
    painter: &egui::Painter,
    view: &PaneView<'_>,
    state: &AppState,
    project: &dyn Fn(&[LatLon]) -> Vec<Pos2>,
) {
    let zoom = view.camera.zoom as f32;
    let vis = view.camera.visible_bbox([view.rect.width(), view.rect.height()]);
    match view.scale {
        ResolvedScale::Suburb => {
            let stroke = Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(23, 23, 21, 155));
            for s in state.suburbs.suburbs.iter().filter(|s| vis.intersects(&s.bbox)) {
                painter.add(egui::Shape::closed_line(project(&s.polygon), stroke));
            }
        }
        ResolvedScale::Building if zoom >= 15.3 => {
            // Hairlines fade in with zoom; at full strength they turn dense blocks solid black.
            let t = ((zoom - 15.3) / 1.7).clamp(0.0, 1.0);
            let stroke = Stroke::new(
                0.5 + 0.5 * t,
                Color32::from_rgba_unmultiplied(20, 20, 18, (90.0 + 85.0 * t) as u8),
            );
            for (_, b) in state.buildings.visible(vis) {
                painter.add(egui::Shape::closed_line(project(&b.polygon), stroke));
            }
        }
        ResolvedScale::Building => {}
    }
}

fn draw_selection(
    painter: &egui::Painter,
    view: &PaneView<'_>,
    state: &AppState,
    p: &SwissPalette,
    project: &dyn Fn(&[LatLon]) -> Vec<Pos2>,
    labels: &mut LabelLayout,
) {
    // Cased line: readable on paper, dark canvas and aerial photography alike.
    let cased = |pts: Vec<Pos2>, core: Color32, width: f32| {
        painter.add(egui::Shape::closed_line(pts.clone(), Stroke::new(width + 2.2, p.bg_inset)));
        painter.add(egui::Shape::closed_line(pts, Stroke::new(width, core)));
    };
    if view.scale == ResolvedScale::Building
        && state.hover_pane == Some(view.viewport_id)
        && let Some(b) = state.hover_building_idx.and_then(|i| state.buildings.buildings.get(i))
    {
        cased(project(&b.polygon), p.cobalt, 1.8);
    }
    match (view.scale, state.selection) {
        (scale, Selection::Suburb(i)) if scale == ResolvedScale::Suburb || !state.has_buildings(i) => {
            if let Some(s) = state.suburbs.suburbs.get(i) {
                cased(project(&s.polygon), p.ink_primary, 2.2);
            }
        }
        (ResolvedScale::Building, Selection::Building(i)) => {
            if let Some(b) = state.buildings.buildings.get(i) {
                let pts = project(&b.polygon);
                let top = pts.iter().map(|q| q.y).fold(f32::INFINITY, f32::min);
                let mid = Rect::from_points(&pts).center().x;
                cased(pts, p.ink_primary, 2.4);
                labels.push(0, Pos2::new(mid, top - 12.0), b.address.clone(), 10.0);
            }
        }
        _ => {}
    }
}

fn push_suburb_labels(
    state: &AppState,
    zoom: f64,
    to_pos: &dyn Fn(LatLon) -> Pos2,
    labels: &mut LabelLayout,
) {
    if zoom < 10.0 {
        return;
    }
    for (idx, sub) in state.suburbs.suburbs.iter().enumerate() {
        let timed = state.travel_map.as_ref().filter(|_| state.overlays.shades_travel_time());
        let score = match timed {
            Some(map) => match map.suburb_minutes.get(idx) {
                Some(m) if m.is_finite() => format!("{m:.0} min"),
                _ => "—".into(),
            },
            None => state.shade_text(Place::Suburb(idx)),
        };
        let prio = if state.selection == Selection::Suburb(idx) { 1 } else { 5 };
        labels.push(prio, to_pos(sub.centroid), format!("{} {score}", sub.name.to_uppercase()), 9.5);
    }
}

pub fn mode_color(mode: TransitMode) -> Color32 {
    match mode {
        TransitMode::Train => Color32::from_rgb(29, 78, 216),
        TransitMode::Tram => Color32::from_rgb(13, 148, 136),
        TransitMode::Bus => Color32::from_rgb(147, 51, 234),
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_transit(
    painter: &egui::Painter,
    map_rect: Rect,
    state: &AppState,
    zoom: f64,
    alpha: f32,
    modes: &[TransitMode],
    project: &dyn Fn(&[LatLon]) -> Vec<Pos2>,
    labels: &mut LabelLayout,
) {
    let k = if zoom >= 14.0 { 1.0_f32 } else { 0.7 };
    for line in state.transit.lines.iter().filter(|l| modes.contains(&l.mode)) {
        let width = match line.mode {
            TransitMode::Train => 2.0,
            TransitMode::Tram => 1.5,
            TransitMode::Bus => 1.1,
        };
        let stroke = Stroke::new(width * k, mode_color(line.mode).gamma_multiply(alpha));
        for path in &line.shapes {
            let pts = project(path);
            if Rect::from_points(&pts).intersects(map_rect) {
                painter.add(egui::Shape::line(pts, stroke));
            }
        }
    }
    for stop in state.transit.stops.iter().filter(|s| modes.contains(&s.mode)) {
        // Buses and trams stop every few hundred metres, trains far less often.
        let (dots_from, names_from) = match stop.mode {
            TransitMode::Train => (11.5, 13.0),
            TransitMode::Tram => (13.6, 15.5),
            TransitMode::Bus => (15.0, 16.5),
        };
        if zoom < dots_from {
            continue;
        }
        let pos = project(&[stop.coord])[0];
        if !map_rect.contains(pos) {
            continue;
        }
        let r = if stop.mode == TransitMode::Train { 3.2 } else { 2.4 };
        painter.circle(pos, r, mode_color(stop.mode).gamma_multiply(alpha), Stroke::new(1.0_f32, Color32::WHITE));
        if zoom >= names_from {
            labels.push(6, pos + Vec2::new(0.0, -12.0), stop.name.clone(), 9.0);
        }
    }
}

/// The line picked in the Lines tab, Inspector or search, over everything else.
fn draw_shown_line(
    painter: &egui::Painter,
    map_rect: Rect,
    state: &AppState,
    zoom: f64,
    project: &dyn Fn(&[LatLon]) -> Vec<Pos2>,
    labels: &mut LabelLayout,
) {
    let Some((index, line)) = state.shown_line.and_then(|i| Some((i, state.transit.lines.get(i)?))) else {
        return;
    };
    let color = mode_color(line.mode);
    let paths: Vec<Vec<Pos2>> = line.shapes.iter().map(|s| project(s)).collect();
    for (width, color) in [(6.5_f32, Color32::WHITE), (3.8, color)] {
        for path in &paths {
            painter.add(egui::Shape::line(path.clone(), Stroke::new(width, color)));
        }
    }
    if zoom >= 12.5 {
        for stop in state.transit.stops.iter().filter(|s| s.lines.contains(&(index as u32))) {
            let pos = project(&[stop.coord])[0];
            if map_rect.contains(pos) {
                painter.circle(pos, 3.2, Color32::WHITE, Stroke::new(1.6_f32, color));
                if zoom >= 14.5 {
                    labels.push(2, pos + Vec2::new(0.0, -13.0), stop.name.clone(), 9.2);
                }
            }
        }
    }
    let on_screen: Vec<Pos2> = paths.iter().flatten().copied().filter(|q| map_rect.contains(*q)).collect();
    if let Some(&at) = on_screen.get(on_screen.len() / 2) {
        labels.push(0, at, line.label(), 11.0);
    }
}

fn draw_annotations(
    painter: &egui::Painter,
    map_rect: Rect,
    state: &AppState,
    p: &SwissPalette,
    alpha: f32,
    project: &dyn Fn(&[LatLon]) -> Vec<Pos2>,
    labels: &mut LabelLayout,
) {
    for zone in &state.user_polygons {
        let pts = project(&zone.polygon);
        let col = zone_color(zone.role, p).gamma_multiply(alpha);
        draw_dashed_path(painter, map_rect, &pts, true, Stroke::new(2.0_f32, col), 6.0, 3.0);
        if !pts.is_empty() {
            labels.push(2, Rect::from_points(&pts).center(), zone.name.clone(), 9.2);
        }
    }
    for anchor in state.active_profile().anchors.iter().filter(|a| a.enabled) {
        let pos = project(&[anchor.coord])[0];
        if !map_rect.contains(pos) {
            continue;
        }
        let d = 6.5;
        painter.add(egui::Shape::convex_polygon(
            vec![
                pos + Vec2::new(0.0, -d),
                pos + Vec2::new(d, 0.0),
                pos + Vec2::new(0.0, d),
                pos + Vec2::new(-d, 0.0),
            ],
            INK.gamma_multiply(alpha),
            Stroke::new(1.5_f32, Color32::WHITE),
        ));
        labels.push(0, pos + Vec2::new(0.0, -16.0), anchor.name.clone(), 9.4);
    }
    for pin in &state.user_pins {
        let pos = project(&[pin.coord])[0];
        if !map_rect.contains(pos) {
            continue;
        }
        let orange = Color32::from_rgb(0xEA, 0x58, 0x0C).gamma_multiply(alpha);
        painter.circle(pos, 5.0, orange, Stroke::new(1.2_f32, Color32::WHITE));
        let stars = pin.rating.map(|r| format!(" ★{r}")).unwrap_or_default();
        labels.push(1, pos + Vec2::new(0.0, -14.0), format!("{}{stars}", pin.title), 9.2);
    }
}

pub fn zone_color(role: UserPolygonRole, p: &SwissPalette) -> Color32 {
    match role {
        UserPolygonRole::PreferredBonus => p.ok_green,
        UserPolygonRole::AvoidExclude => p.err_red,
        UserPolygonRole::Bookmark => p.cobalt,
    }
}

/// Measure ruler and in-progress zone, including the rubber band to the pointer.
fn draw_tool_drafts(
    painter: &egui::Painter,
    map_rect: Rect,
    viewport_id: u8,
    state: &AppState,
    p: &SwissPalette,
    to_pos: &dyn Fn(LatLon) -> Pos2,
) {
    let pointer = state.hover_lat_lon.filter(|_| state.hover_pane == Some(viewport_id));
    let line = |a: LatLon, b: LatLon, col: Color32| {
        painter.line_segment([to_pos(a), to_pos(b)], Stroke::new(4.0_f32, p.bg_inset));
        painter.line_segment([to_pos(a), to_pos(b)], Stroke::new(2.0_f32, col));
    };
    let dot = |ll: LatLon, col: Color32| {
        painter.circle(to_pos(ll), 3.5, col, Stroke::new(1.0_f32, p.bg_inset));
    };

    if let Some(&start) = state.measure_points.first() {
        let end = state
            .measure_points
            .get(1)
            .copied()
            .or(pointer.filter(|_| state.active_tool == MapTool::Measure));
        if let Some(end) = end {
            line(start, end, p.ink_primary);
            dot(end, p.ink_primary);
            let km = haversine_km(start, end);
            let walk_min = (km * 1000.0 * 1.2 / 78.0).round();
            let text = if km < 1.0 {
                format!("{:.0} m (~{walk_min:.0} min walk)", km * 1000.0)
            } else {
                format!("{km:.2} km (~{walk_min:.0} min walk)")
            };
            draw_tag(painter, map_rect, to_pos(end) + Vec2::new(0.0, -16.0), &text, 10.0, p);
        }
        dot(start, p.ink_primary);
    }

    let draft = &state.draft_zone_points;
    if !draft.is_empty() {
        for w in draft.windows(2) {
            line(w[0], w[1], p.cobalt);
        }
        let tip = pointer.or(draft.last().copied());
        if let (Some(&first), Some(&last), Some(tip)) = (draft.first(), draft.last(), tip) {
            line(last, tip, p.cobalt);
            let closing = [to_pos(tip), to_pos(first)];
            draw_dashed_path(painter, map_rect, &closing, false, Stroke::new(1.4_f32, p.cobalt), 5.0, 4.0);
        }
        draft.iter().for_each(|&ll| dot(ll, p.cobalt));
    }
}

fn draw_hover_tooltip(
    painter: &egui::Painter,
    view: &PaneView<'_>,
    state: &AppState,
    p: &SwissPalette,
    to_pos: &dyn Fn(LatLon) -> Pos2,
) {
    // Map Only means no scores. While a drawing tool is active the pointer area belongs to its
    // ruler or rubber band.
    if state.hover_pane != Some(view.viewport_id)
        || !state.overlays.overlays_enabled
        || !matches!(state.active_tool, MapTool::Select | MapTool::Pan)
    {
        return;
    }
    let Some(ll) = state.hover_lat_lon else {
        return;
    };
    let tip = match view.scale {
        _ if state.overlays.shades_travel_time() => state.travel_trip(ll).map(|t| {
            if t.total_minutes.is_finite() {
                format!("{:.0} min · {}", t.total_minutes, t.summary)
            } else {
                t.summary
            }
        }),
        ResolvedScale::Building if state.hover_building_idx.is_some() => state.hover_building_idx.and_then(|bi| {
            let b = state.buildings.buildings.get(bi)?;
            let v = *state.building_scores.get(bi)?;
            if let Some(c) = state.shaded_metric() {
                return Some(format!("{} · {}: {}", b.address, c.spec.name, state.shade_text(Place::Building(bi))));
            }
            Some(format!(
                "{} · {} · {:.0} dB · {:.0} m to stop{}",
                b.address,
                state.score_phrase(v),
                b.arterial_noise_db,
                b.nearest_stop_walk_m,
                b.supermarket_walk_m.map_or(String::new(), |m| format!(" · {m:.0} m to supermarket"))
            ))
        }),
        ResolvedScale::Building if state.hover_suburb_idx.is_none_or(|si| state.has_buildings(si)) => None,
        _ => state.hover_suburb_idx.and_then(|si| {
            let s = state.suburbs.suburbs.get(si)?;
            let v = *state.suburb_scores.get(si)?;
            if let Some(c) = state.shaded_metric() {
                return Some(format!("{} · {}: {}", s.name, c.spec.name, state.shade_text(Place::Suburb(si))));
            }
            let measured = state.metrics.for_factor(FactorMetric::MedianRent2Br);
            let rent = if let Some(c) = measured {
                let from = c.remark(Some(si)).map_or(String::new(), |r| format!(" ({r})"));
                c.at_suburb(si).map_or("no rent figures".into(), |v| format!("2BR median ${v:.0}/wk{from}"))
            } else if s.has_figures() {
                format!("2BR about ${:.0}/wk", s.median_rent_2br)
            } else {
                "no rent or crime figures".into()
            };
            let postcode = if s.postcode.is_empty() { String::new() } else { format!(" ({})", s.postcode) };
            Some(format!("{}{postcode} · {} · {rent}", s.name, state.score_phrase(v)))
        }),
    };
    if let Some(mut txt) = tip {
        if state.overlays.is_visible(&OverlayKind::FreshnessDiagnostic) {
            txt = format!("{txt} · oldest data: {}", state.audit_severity(view.scale).1);
        }
        draw_tag(painter, view.rect, to_pos(ll) + Vec2::new(0.0, -20.0), &txt, 10.0, p);
    }
}

// --- Label placement -----------------------------------------------------------------------------

struct LabelRequest {
    prio: u8,
    center: Pos2,
    text: String,
    size: f32,
}

/// Collects labels from every layer, then places them by priority so none overlap.
struct LabelLayout {
    map_rect: Rect,
    taken: Vec<Rect>,
    requests: Vec<LabelRequest>,
}

impl LabelLayout {
    fn new(map_rect: Rect) -> Self {
        Self {
            map_rect,
            taken: Vec::new(),
            requests: Vec::new(),
        }
    }

    /// Lower `prio` wins a contested spot.
    fn push(&mut self, prio: u8, center: Pos2, text: String, size: f32) {
        if self.map_rect.contains(center) {
            self.requests.push(LabelRequest {
                prio,
                center,
                text,
                size,
            });
        }
    }

    fn draw(mut self, painter: &egui::Painter, p: &SwissPalette) {
        self.requests.sort_by_key(|r| r.prio);
        for r in &self.requests {
            let galley = layout_label(painter, &r.text, r.size, p);
            let spot = [0.0, -15.0, 15.0].into_iter().find_map(|dy| {
                let c = r.center + Vec2::new(0.0, dy);
                let rect = tag_rect(self.map_rect, c, galley.size());
                let free = !self.taken.iter().any(|t| t.expand(1.0).intersects(rect));
                free.then_some(rect)
            });
            if let Some(rect) = spot {
                paint_tag(painter, rect, galley, p);
                self.taken.push(rect);
            }
        }
    }
}

const TAG_PAD: Vec2 = Vec2::new(4.0, 1.5);

fn layout_label(
    painter: &egui::Painter,
    text: &str,
    size: f32,
    p: &SwissPalette,
) -> std::sync::Arc<egui::Galley> {
    painter.layout_no_wrap(text.to_owned(), FontId::proportional(size), p.ink_primary)
}

/// Rect for a tag centred on `center`, nudged to stay inside the map.
fn tag_rect(map_rect: Rect, center: Pos2, text_size: Vec2) -> Rect {
    let rect = Rect::from_center_size(center, text_size + TAG_PAD * 2.0);
    let area = map_rect.shrink(3.0);
    let dx = (area.min.x - rect.min.x).max(0.0) - (rect.max.x - area.max.x).max(0.0);
    let dy = (area.min.y - rect.min.y).max(0.0) - (rect.max.y - area.max.y).max(0.0);
    rect.translate(Vec2::new(dx, dy))
}

fn paint_tag(painter: &egui::Painter, rect: Rect, galley: std::sync::Arc<egui::Galley>, p: &SwissPalette) {
    painter.rect(
        rect,
        CornerRadius::same(1),
        p.bg_inset.gamma_multiply(0.92),
        Stroke::new(1.0_f32, p.border_strong),
        egui::StrokeKind::Inside,
    );
    painter.galley(rect.min + TAG_PAD, galley, p.ink_primary);
}

fn draw_tag(painter: &egui::Painter, map_rect: Rect, center: Pos2, text: &str, size: f32, p: &SwissPalette) {
    let galley = layout_label(painter, text, size, p);
    let rect = tag_rect(map_rect, center, galley.size());
    paint_tag(painter, rect, galley, p);
}

/// One-line banner centred at the top of a pane (active tool instructions, empty-state notes).
pub fn draw_banner(painter: &egui::Painter, map_rect: Rect, text: &str, p: &SwissPalette) -> Rect {
    let galley = painter.layout_no_wrap(text.to_owned(), FontId::proportional(11.0), p.accent_fg);
    let size = galley.size() + Vec2::new(16.0, 7.0);
    let rect = Rect::from_min_size(
        Pos2::new(map_rect.center().x - size.x * 0.5, map_rect.min.y + 34.0),
        size,
    );
    painter.rect_filled(rect, CornerRadius::same(1), p.accent_bg);
    painter.galley(rect.min + Vec2::new(8.0, 3.5), galley, p.accent_fg);
    rect
}

// --- Geometry helpers ----------------------------------------------------------------------------

/// Dashed polyline. Segments outside `clip` are skipped, so a ring hundreds of screens wide at
/// street zoom costs nothing.
fn draw_dashed_path(
    painter: &egui::Painter,
    clip: Rect,
    pts: &[Pos2],
    closed: bool,
    stroke: Stroke,
    dash_px: f32,
    gap_px: f32,
) {
    let n = pts.len();
    if n < 2 {
        return;
    }
    let period = dash_px + gap_px;
    let mut carry = 0.0f32;
    for i in 0..if closed { n } else { n - 1 } {
        let (a, b) = (pts[i], pts[(i + 1) % n]);
        let len = (b - a).length();
        if len < 0.01 {
            continue;
        }
        let dir = (b - a) / len;
        if let Some((t0, t1)) = clip_segment(clip.expand(4.0), a, b) {
            let (from, to) = (t0 * len, t1 * len);
            // Start of the dash containing `from`, measured along this segment.
            let mut t = from - (carry + from).rem_euclid(period);
            while t < to {
                let (s, e) = (t.max(from), (t + dash_px).min(to));
                if e > s {
                    painter.line_segment([a + dir * s, a + dir * e], stroke);
                }
                t += period;
            }
        }
        carry = (carry + len).rem_euclid(period);
    }
}

/// Liang–Barsky: the `[t0, t1]` part of `a → b` inside `r`, if any.
fn clip_segment(r: Rect, a: Pos2, b: Pos2) -> Option<(f32, f32)> {
    let d = b - a;
    let (mut t0, mut t1) = (0.0f32, 1.0f32);
    for (p, q) in [
        (-d.x, a.x - r.min.x),
        (d.x, r.max.x - a.x),
        (-d.y, a.y - r.min.y),
        (d.y, r.max.y - a.y),
    ] {
        if p.abs() < 1e-6 {
            if q < 0.0 {
                return None;
            }
        } else if p < 0.0 {
            t0 = t0.max(q / p);
        } else {
            t1 = t1.min(q / p);
        }
    }
    (t0 < t1).then_some((t0, t1))
}

/// Diagonal hatch clipped to the polygon itself (concave shapes included).
/// The rings of an area that can be seen, on screen. Its parts may lie far apart, so each counts for
/// itself. A hole is left out only when it is too small to see or off the screen, like its area there.
fn visible_rings(area: &livability_engine::metrics::Outline, seen: &BoundingBox, project: &dyn Fn(&[LatLon]) -> Vec<Pos2>) -> Vec<Vec<Pos2>> {
    let rings = area.iter().filter(|r| BoundingBox::from_points(r).intersects(seen));
    let mut out: Vec<Vec<Pos2>> = rings.map(|r| project(r)).collect();
    for ring in &mut out {
        // Corners closer together than a pixel only cost time.
        let mut last = Pos2::new(f32::NAN, 0.0);
        ring.retain(|q| {
            let keep = !((*q - last).length() < 1.5);
            if keep {
                last = *q;
            }
            keep
        });
    }
    // Specks would only blur the picture.
    out.retain(|r| r.len() >= 3 && Rect::from_points(r).size().max_elem() >= 3.0);
    out
}

/// Hatch an area, leaving out its holes.
fn draw_hatch(painter: &egui::Painter, clip: Rect, rings: &[Vec<Pos2>], step: f32, stroke: Stroke) {
    for seg in hatch_segments(clip, rings, step) {
        painter.line_segment(seg, stroke);
    }
}

fn hatch_segments(clip: Rect, rings: &[Vec<Pos2>], step: f32) -> Vec<[Pos2; 2]> {
    let key = |q: &Pos2| q.x + q.y;
    let lo = rings.iter().flatten().map(key).fold(f32::INFINITY, f32::min).max(clip.min.x + clip.min.y);
    let hi = rings.iter().flatten().map(key).fold(f32::NEG_INFINITY, f32::max).min(clip.max.x + clip.max.y);
    let mut out = Vec::new();
    let mut c = (lo / step).ceil() * step;
    while c < hi {
        let mut hits: Vec<Pos2> = Vec::new();
        for (a, b) in rings.iter().flat_map(|r| r.iter().zip(r.iter().cycle().skip(1))) {
            let (a, b) = (*a, *b);
            let (fa, fb) = (key(&a) - c, key(&b) - c);
            if (fa < 0.0) != (fb < 0.0) {
                hits.push(a + (b - a) * (fa / (fa - fb)));
            }
        }
        hits.sort_by(|a, b| a.x.total_cmp(&b.x));
        out.extend(hits.chunks_exact(2).map(|h| [h[0], h[1]]));
        c += step;
    }
    out
}

/// Pie-slice outline for a compass sector (0° = north, clockwise).
fn sector_ring(center: LatLon, radius_km: f64, center_deg: f32, half_width_deg: f32) -> Vec<LatLon> {
    let lat_deg = radius_km / 111.132;
    let lon_deg = radius_km / (111.320 * center.lat.to_radians().cos().max(0.1));
    let steps = 32;
    let arc = (0..=steps).map(|i| {
        let t = i as f64 / steps as f64 * 2.0 - 1.0;
        let th = (center_deg as f64 + t * half_width_deg as f64).to_radians();
        LatLon::new(center.lat + lat_deg * th.cos(), center.lon + lon_deg * th.sin())
    });
    std::iter::once(center).chain(arc).collect()
}

fn draw_scale_bar_and_north(
    painter: &egui::Painter,
    map_rect: Rect,
    camera: &MapCamera,
    active_scale: ResolvedScale,
    p: &SwissPalette,
) {
    let m_per_px = camera.meters_per_pixel();
    // Largest 1-2-5 step that fits in 120px, drawn at its true length.
    let max_m = m_per_px * 120.0;
    let decade = 10f64.powf(max_m.log10().floor());
    let chosen_m = [5.0, 2.0, 1.0]
        .into_iter()
        .map(|k| k * decade)
        .find(|&m| m <= max_m)
        .unwrap_or(decade);
    let bar_px = (chosen_m / m_per_px) as f32;

    let dist_lbl = if chosen_m >= 1000.0 {
        format!("{:.0} km", chosen_m / 1000.0)
    } else {
        format!("{chosen_m:.0} m")
    };
    let kind = match active_scale {
        ResolvedScale::Suburb => "SUBURB",
        ResolvedScale::Building => "BUILDING",
    };
    let text = format!("{dist_lbl}   1:{} · {kind}", format_thousands(camera.scale_denominator()));
    let galley = painter.layout_no_wrap(text, FontId::monospace(9.2), p.ink_primary);

    let width = galley.size().x.max(bar_px) + 34.0;
    let rect = Rect::from_min_size(
        Pos2::new(map_rect.min.x + 8.0, map_rect.max.y - 38.0),
        Vec2::new(width, 30.0),
    );
    painter.rect(
        rect,
        CornerRadius::same(1),
        p.bg_panel.gamma_multiply(0.92),
        Stroke::new(1.0_f32, p.border_strong),
        egui::StrokeKind::Inside,
    );
    painter.galley(rect.min + Vec2::new(6.0, 4.0), galley, p.ink_primary);

    let bar = Rect::from_min_size(rect.min + Vec2::new(6.0, 19.0), Vec2::new(bar_px, 5.0));
    painter.rect_filled(bar, CornerRadius::ZERO, p.bg_inset);
    painter.rect_filled(
        bar.with_max_x(bar.min.x + bar_px * 0.5),
        CornerRadius::ZERO,
        p.ink_primary,
    );
    painter.rect_stroke(bar, CornerRadius::ZERO, Stroke::new(1.0_f32, p.ink_primary), egui::StrokeKind::Inside);

    let n = Pos2::new(rect.max.x - 11.0, rect.center().y);
    let ink = Stroke::new(1.2_f32, p.ink_primary);
    painter.text(n + Vec2::new(0.0, 7.0), Align2::CENTER_CENTER, "N", FontId::monospace(8.5), p.ink_primary);
    painter.line_segment([n + Vec2::new(0.0, 2.0), n + Vec2::new(0.0, -10.0)], ink);
    painter.line_segment([n + Vec2::new(-3.0, -6.0), n + Vec2::new(0.0, -10.0)], ink);
    painter.line_segment([n + Vec2::new(3.0, -6.0), n + Vec2::new(0.0, -10.0)], ink);
}

pub fn format_thousands(n: u32) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, ch) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hatch_stays_inside_concave_polygons() {
        // "U" shape: the notch between x=40..60 above y=60 must stay clear.
        let u = [(0., 0.), (40., 0.), (40., 60.), (60., 60.), (60., 0.), (100., 0.), (100., 100.), (0., 100.)]
            .map(|(x, y)| Pos2::new(x, y));
        let clip = Rect::from_min_max(Pos2::ZERO, Pos2::new(200.0, 200.0));
        let segs = hatch_segments(clip, &[u.to_vec()], 8.0);
        assert!(!segs.is_empty());
        for [a, b] in segs {
            let mid = a + (b - a) * 0.5;
            assert!(!(mid.x > 40.5 && mid.x < 59.5 && mid.y < 59.5), "hatch in notch at {mid:?}");
        }
        // Parts of one area far apart: the second is in view, the first is not.
        let part = |lat: f64| [(0.0, 0.0), (0.0, 0.01), (0.01, 0.01), (0.01, 0.0)].map(|(y, x)| LatLon::new(lat + y, 145.0 + x)).to_vec();
        let seen = BoundingBox::from_points(&part(-37.8));
        let flat = |r: &[LatLon]| r.iter().map(|p| Pos2::new((p.lon * 1e4) as f32, (p.lat * 1e4) as f32)).collect();
        assert_eq!(visible_rings(&vec![part(-37.6), part(-37.8)], &seen, &flat).len(), 1);
        // A square with a square hole.
        let square = |lo: f32, hi: f32| [(lo, lo), (hi, lo), (hi, hi), (lo, hi)].map(|(x, y)| Pos2::new(x, y)).to_vec();
        for [a, b] in hatch_segments(clip, &[square(0.0, 100.0), square(30.0, 70.0)], 8.0) {
            let mid = a + (b - a) * 0.5;
            assert!(![mid.x, mid.y].iter().all(|v| (30.5..69.5).contains(v)), "hatch in the hole at {mid:?}");
        }
    }

    #[test]
    fn clip_segment_handles_inside_crossing_and_outside() {
        let r = Rect::from_min_max(Pos2::ZERO, Pos2::new(10.0, 10.0));
        assert_eq!(clip_segment(r, Pos2::new(1.0, 1.0), Pos2::new(9.0, 9.0)), Some((0.0, 1.0)));
        assert_eq!(clip_segment(r, Pos2::new(-10.0, 5.0), Pos2::new(10.0, 5.0)), Some((0.5, 1.0)));
        assert_eq!(clip_segment(r, Pos2::new(-10.0, 20.0), Pos2::new(10.0, 20.0)), None);
    }
}
