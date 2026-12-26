mod features;
mod render;
mod state;
mod theme;
mod ui;
#[cfg(test)]
mod ui_tests;

use crate::render::{MapGpuResources, MapPaintCallback, TileCacheKey};
use crate::state::{AppState, MapTool, Selection};
use crate::theme::{SwissPalette, apply_swiss_gis_style, fit_label};
use crate::ui::inspector::draw_inspector_panel;
use crate::ui::map_overlays::{PaneView, draw_banner, draw_map_vector_overlays, format_thousands};
use crate::ui::modals::draw_modals;
use crate::ui::overlay_stack::draw_left_panel;
use crate::ui::toolbar::draw_toolbar;
use chrono::Utc;
use eframe::egui::{self, Frame, Margin, Rect, Sense, Stroke};
use eframe::egui_wgpu;
use livability_engine::camera::MapCamera;
use livability_engine::geo::{LatLon, TileCoord};
use livability_engine::overlays::{OverlayKind, ResolvedScale};
use livability_engine::tiles::DecodedTile;
use livability_engine::user_store::UserPin;
use std::sync::Arc;
use std::time::{Duration, Instant};

struct LivabilityApp {
    state: AppState,
    applied_theme: Option<livability_engine::tiles::MapTheme>,
    /// Status message on screen and when it appeared.
    status_shown: (Option<String>, Instant),
    last_session_save: Instant,
}

impl LivabilityApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let state = AppState::initialize(&cc.egui_ctx);
        apply_swiss_gis_style(&cc.egui_ctx, state.theme);

        if let Some(wgpu_state) = &cc.wgpu_render_state {
            let gpu_res = MapGpuResources::new(
                &wgpu_state.device,
                wgpu_state.target_format,
                &state.suburbs,
                &state.suburb_scores,
                &state.buildings,
                &state.building_scores,
            );
            wgpu_state
                .renderer
                .write()
                .callback_resources
                .insert(gpu_res);
        }

        Self::from_state(state)
    }

    fn from_state(state: AppState) -> Self {
        Self {
            applied_theme: Some(state.theme),
            state,
            status_shown: (None, Instant::now()),
            last_session_save: Instant::now(),
        }
    }

    /// Handle input for one map pane and paint it. Returns the tiles it needs, nearest first.
    fn render_map_pane(
        &mut self,
        ui: &mut egui::Ui,
        map_rect: Rect,
        viewport_id: u8,
        forced_scale: Option<ResolvedScale>,
        ready_tiles: Vec<(TileCacheKey, DecodedTile)>,
        p: &SwissPalette,
        dt: f64,
    ) -> Vec<TileCacheKey> {
        let vp_size = [map_rect.width().max(1.0), map_rect.height().max(1.0)];
        let response = ui.allocate_rect(map_rect, Sense::click_and_drag());
        let is_split_right = viewport_id == 1;
        let to_local = |ptr: egui::Pos2| [ptr.x - map_rect.min.x, ptr.y - map_rect.min.y];

        let state = &mut self.state;
        let camera = if is_split_right {
            &mut state.split_camera
        } else {
            &mut state.camera
        };

        if response.dragged_by(egui::PointerButton::Primary) {
            let delta = response.drag_delta();
            camera.pan_by_pixels([delta.x, delta.y], dt);
        } else if camera.step_inertia(dt) {
            ui.ctx().request_repaint();
        }

        let hover = response.hover_pos();
        if let Some(ptr) = hover {
            let (scroll, pinch) = ui.input(|i| (i.smooth_scroll_delta.y, i.zoom_delta()));
            let dz = scroll as f64 * 0.0045 + (pinch as f64).log2();
            if dz.abs() > 1e-4 {
                camera.zoom_around_screen_point(dz, to_local(ptr), vp_size);
            }
        }
        let camera = camera.clone();
        let active_scale =
            forced_scale.unwrap_or_else(|| state.overlays.scale_mode.resolve(camera.zoom));

        if let Some(ptr) = hover {
            let ll = camera.screen_to_lat_lon(to_local(ptr), vp_size);
            state.hover_pane = Some(viewport_id);
            state.hover_lat_lon = Some(ll);
            state.hover_suburb_idx = state.suburbs.find_at(ll);
            state.hover_building_idx = (active_scale == ResolvedScale::Building)
                .then(|| state.buildings.find_building_at(ll))
                .flatten();
            ui.ctx().set_cursor_icon(match state.active_tool {
                _ if response.dragged() => egui::CursorIcon::Grabbing,
                MapTool::Pan => egui::CursorIcon::Grab,
                MapTool::Select => egui::CursorIcon::Default,
                _ => egui::CursorIcon::Crosshair,
            });
        }

        if response.clicked()
            && let Some(ptr) = response.interact_pointer_pos()
        {
            let ll = camera.screen_to_lat_lon(to_local(ptr), vp_size);
            self.handle_map_click(ll, ptr, map_rect, &camera, active_scale, is_split_right);
        }

        let state = &mut self.state;
        let max_z = state.basemap_style.max_zoom();
        let mut visible_tiles =
            camera.visible_tiles_for_dpi(vp_size, ui.ctx().pixels_per_point(), max_z);
        visible_tiles.sort_by(|a, b| {
            let dist = |t: &TileCoord| {
                let (x0, y0, x1, y1) = t.world_bounds();
                ((x0 + x1) * 0.5 - camera.center.x).hypot((y0 + y1) * 0.5 - camera.center.y)
            };
            dist(a).total_cmp(&dist(b))
        });
        let wanted = visible_tiles
            .iter()
            .map(|&coord| TileCacheKey {
                coord,
                theme: state.theme,
                style: state.basemap_style,
            })
            .collect();

        let selected_elem_idx = match (active_scale, state.selection) {
            (ResolvedScale::Suburb, Selection::Suburb(i)) => Some(i),
            (ResolvedScale::Building, Selection::Building(i)) => Some(i),
            _ => None,
        };

        let freshness_mode = state.overlays.is_visible(&OverlayKind::FreshnessDiagnostic);
        let fill_kind = if freshness_mode {
            OverlayKind::FreshnessDiagnostic
        } else {
            OverlayKind::LivabilityFill
        };

        let cb = MapPaintCallback {
            viewport_id,
            camera: camera.clone(),
            viewport_size: vp_size,
            theme: state.theme,
            style: state.basemap_style,
            visible_tiles,
            ready_tiles,
            tile_cache_epoch: state.tile_cache_epoch,
            suburbs: Some(Arc::clone(&state.suburbs)),
            buildings: Some(Arc::clone(&state.buildings)),
            geom_revision: state.geom_revision,
            suburb_scores: Arc::clone(state.shown_fill().0),
            building_scores: Arc::clone(state.shown_fill().1),
            score_revision: state.score_revision,
            active_scale,
            overlay_opacity: state.overlays.opacity_of(&fill_kind),
            pass_bar_norm: state.overlays.pass_bar / 100.0,
            palette: state.overlays.palette,
            freshness_overlay: freshness_mode,
            worst_severity_norm: f32::from(state.audit_severity(active_scale).0) / 3.0,
            diff_mode: state.is_diff() && state.metric_fill.is_none(),
            selected_elem_idx,
        };

        let painter = ui.painter_at(map_rect);
        painter.add(egui_wgpu::Callback::new_paint_callback(map_rect, cb));

        // Pane chrome first, so map labels know to stay clear of it.
        let mut chrome: Vec<(Rect, Arc<egui::Galley>)> = Vec::new();
        if state.split_view {
            let tag = if is_split_right { "VIEW 2 · BUILDINGS" } else { "VIEW 1 · SUBURBS" };
            let galley = painter.layout_no_wrap(tag.into(), egui::FontId::monospace(9.4), p.accent_fg);
            let rect = Rect::from_min_size(
                map_rect.min + egui::vec2(8.0, 8.0),
                galley.size() + egui::vec2(12.0, 6.0),
            );
            chrome.push((rect, galley));
        }
        let banner = pane_banner(state, &camera, vp_size, active_scale, is_split_right);
        let mut reserved: Vec<Rect> = chrome.iter().map(|(r, _)| *r).collect();
        if banner.is_some() {
            reserved.push(Rect::from_center_size(
                egui::pos2(map_rect.center().x, map_rect.min.y + 44.0),
                egui::vec2(420.0, 24.0),
            ));
        }

        draw_map_vector_overlays(
            &painter,
            &PaneView {
                rect: map_rect,
                viewport_id,
                camera: &camera,
                scale: active_scale,
                reserved,
            },
            state,
            p,
        );

        for (rect, galley) in chrome {
            painter.rect_filled(rect, egui::CornerRadius::same(1), p.accent_bg);
            painter.galley(rect.min + egui::vec2(6.0, 3.0), galley, p.accent_fg);
        }
        if let Some(text) = banner {
            draw_banner(&painter, map_rect, &text, p);
        }
        painter.rect_stroke(
            map_rect,
            egui::CornerRadius::ZERO,
            Stroke::new(1.0_f32, p.border_strong),
            egui::StrokeKind::Inside,
        );
        wanted
    }

    fn handle_map_click(
        &mut self,
        ll: LatLon,
        ptr: egui::Pos2,
        map_rect: Rect,
        camera: &MapCamera,
        scale: ResolvedScale,
        is_split_right: bool,
    ) {
        let state = &mut self.state;
        match state.active_tool {
            MapTool::Pan => {}
            MapTool::Select => {
                // Pins sit on top of everything, so they get first claim on a click.
                let vp = [map_rect.width(), map_rect.height()];
                let hit_pin = state
                    .overlays
                    .is_visible(&OverlayKind::UserAnnotations)
                    .then(|| {
                        state.user_pins.iter().find(|pin| {
                            let [x, y] = camera.lat_lon_to_screen(pin.coord, vp);
                            (map_rect.min + egui::vec2(x, y)).distance(ptr) <= 8.0
                        })
                    })
                    .flatten()
                    .cloned();
                if let Some(pin) = hit_pin {
                    state.editing_pin = Some(pin);
                    state.show_pin_modal = true;
                    return;
                }
                let building = (scale == ResolvedScale::Building)
                    .then(|| state.buildings.find_building_at(ll))
                    .flatten();
                if let Some(bi) = building {
                    state.selection = Selection::Building(bi);
                } else if let Some(si) = state.suburbs.find_at(ll) {
                    state.selection = Selection::Suburb(si);
                    if state.split_view && !is_split_right {
                        let at = state.suburbs.suburbs[si].centroid;
                        state.split_camera.jump_to(at, 16.3);
                    }
                }
            }
            MapTool::Measure => {
                if state.measure_points.len() >= 2 {
                    state.measure_points.clear();
                }
                state.measure_points.push(ll);
            }
            MapTool::PlaceAnchor => state.add_anchor_at(ll),
            MapTool::AddPin => {
                state.editing_pin = Some(UserPin {
                    id: format!("pin_{}", Utc::now().timestamp_millis()),
                    region_id: state.manifest.region.id.clone(),
                    title: format!("Pin ({:.4}, {:.4})", ll.lat, ll.lon),
                    coord: ll,
                    rating: Some(4),
                    tags: Vec::new(),
                    notes: String::new(),
                    created_at: Utc::now().timestamp(),
                });
                state.show_pin_modal = true;
                state.set_tool(MapTool::Select);
            }
            MapTool::DrawZone => state.draft_zone_points.push(ll),
        }
    }

    /// Esc backs out of one thing at a time; Enter finishes a zone.
    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        let state = &mut self.state;
        let (esc, enter) =
            ctx.input(|i| (i.key_pressed(egui::Key::Escape), i.key_pressed(egui::Key::Enter)));
        if esc && !ctx.memory(|m| m.any_popup_open()) {
            if state.show_pin_modal {
                state.show_pin_modal = false;
                state.editing_pin = None;
            } else if state.show_profile_json_modal {
                state.show_profile_json_modal = false;
            } else if state.show_compare_modal {
                state.show_compare_modal = false;
            } else if state.features.show_manager {
                state.features.show_manager = false;
            } else if state.features.open.is_some() {
                state.features.open = None;
            } else if state.show_data_manager {
                state.show_data_manager = false;
            } else if !state.search_query.is_empty() {
                state.search_query.clear();
                state.search_hits.clear();
            } else if state.save_as_name.is_some() {
                state.save_as_name = None;
            } else if !matches!(state.active_tool, MapTool::Select | MapTool::Pan) {
                state.set_tool(MapTool::Select);
            }
        }
        if enter && state.active_tool == MapTool::DrawZone && !ctx.wants_keyboard_input() {
            state.commit_draft_zone();
        }
    }

    /// Clear the status message a few seconds after it last changed.
    fn expire_status(&mut self, ctx: &egui::Context, now: Instant) {
        const SHOW_FOR: Duration = Duration::from_secs(8);
        if self.state.status_message != self.status_shown.0 {
            self.status_shown = (self.state.status_message.clone(), now);
            ctx.request_repaint_after(SHOW_FOR);
        } else if self.state.status_message.is_some() && now - self.status_shown.1 >= SHOW_FOR {
            self.state.status_message = None;
        }
    }
}

/// Instructions for the active tool, or a note when the pane has no buildings to show.
fn pane_banner(
    state: &AppState,
    camera: &MapCamera,
    vp_size: [f32; 2],
    scale: ResolvedScale,
    is_split_right: bool,
) -> Option<String> {
    let tool = match state.active_tool {
        MapTool::PlaceAnchor => Some("Click the map to place the anchor · Esc to cancel".to_owned()),
        MapTool::AddPin => Some("Click the map to drop a pin · Esc to cancel".to_owned()),
        MapTool::DrawZone => Some(match state.draft_zone_points.len() {
            n @ 0..=2 => format!("Click at least 3 points to draw a zone ({n} so far) · Esc to cancel"),
            n => format!("{n} points · Enter to save zone · Esc to cancel"),
        }),
        MapTool::Measure => Some(match state.measure_points.len() {
            0 => "Click the start point · Esc to exit".to_owned(),
            1 => "Click the end point · Esc to exit".to_owned(),
            _ => "Click to measure again · Esc to exit".to_owned(),
        }),
        MapTool::Pan | MapTool::Select => None,
    };
    if tool.is_some() {
        return tool.filter(|_| !is_split_right);
    }
    let prof = state.active_profile();
    if let Some(f) = prof.solo_factor.and_then(|i| prof.factors.get(i))
        && state.overlays.is_visible(&OverlayKind::LivabilityFill)
    {
        let name = state.metrics.for_factor(f.metric).map_or(f.name.as_str(), |c| c.spec.name);
        return Some(format!("Solo: {name} only · click S again to exit"));
    }
    let vis = camera.visible_bbox(vp_size);
    let empty = scale == ResolvedScale::Building
        && state.overlays.is_visible(&OverlayKind::LivabilityFill)
        && state.buildings.visible(vis).next().is_none();
    empty.then(|| "Whole-suburb scores here · single buildings cover suburbs within 15 km of the CBD".to_owned())
}

impl eframe::App for LivabilityApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        SwissPalette::for_theme(self.state.theme)
            .bg_panel
            .to_normalized_gamma_f32()
    }

    fn on_exit(&mut self) {
        self.state.save_session_if_changed();
    }

    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        if self.applied_theme != Some(self.state.theme) {
            apply_swiss_gis_style(ctx, self.state.theme);
            self.applied_theme = Some(self.state.theme);
        }

        let now = Instant::now();
        let dt = now.duration_since(self.state.last_frame_time).as_secs_f64();
        self.state.last_frame_time = now;

        self.state.poll_sync();
        self.handle_shortcuts(ctx);
        self.expire_status(ctx, now);

        // Tiles already on the GPU plus the ones uploaded this frame need no request.
        let ready_tiles = self.state.tile_loader.drain_ready();
        let mut have = frame
            .wgpu_render_state()
            .and_then(|s| {
                s.renderer
                    .read()
                    .callback_resources
                    .get::<MapGpuResources>()
                    .map(|r| r.cached_tile_keys(self.state.tile_cache_epoch))
            })
            .unwrap_or_default();
        let cached_gpu_tiles = have.len();
        have.extend(ready_tiles.iter().map(|(k, _)| *k));
        self.draw(ctx, dt, ready_tiles, &have, cached_gpu_tiles);
        // Persist the session shortly after changes settle, not on every frame of a drag.
        if now - self.last_session_save >= Duration::from_secs(2) {
            self.state.save_session_if_changed();
            self.last_session_save = now;
        }
    }
}

impl LivabilityApp {
    /// Everything on screen. Needs no graphics card, so tests can run it too.
    fn draw(
        &mut self,
        ctx: &egui::Context,
        dt: f64,
        ready_tiles: Vec<(TileCacheKey, DecodedTile)>,
        have: &std::collections::HashSet<TileCacheKey>,
        cached_gpu_tiles: usize,
    ) {
        self.state.refresh_travel_map();
        self.state.refresh_metric_fill();
        let p = SwissPalette::for_theme(self.state.theme);

        // 1. 32px Compact Top Toolbar
        draw_toolbar(ctx, &mut self.state, &p);

        // 2. 22px Bottom Swiss-GIS Status Bar
        draw_status_bar(ctx, &self.state, &p, cached_gpu_tiles);

        // 3. Left Docked OVERLAY STACK Panel (collapsible)
        draw_left_panel(ctx, &mut self.state, &p);

        // 4. Right Docked INSPECTOR + PINNED COMPARE Panel (collapsible)
        draw_inspector_panel(ctx, &mut self.state, &p);

        // 5. Map canvas: one pane, or metro + building panes in Split View. Hover is re-derived each
        // frame so nothing lingers once the pointer leaves the map.
        self.state.hover_pane = None;
        self.state.hover_lat_lon = None;
        self.state.hover_suburb_idx = None;
        self.state.hover_building_idx = None;
        egui::CentralPanel::default()
            .frame(Frame::new().fill(p.bg_chrome).inner_margin(Margin::ZERO))
            .show(ctx, |ui| {
                let avail = ui.available_rect_before_wrap();
                let wanted = if self.state.split_view {
                    let mid_x = avail.center().x.round();
                    let left = avail.with_max_x(mid_x - 1.0);
                    let right = avail.with_min_x(mid_x + 1.0);
                    let mut w = self.render_map_pane(
                        ui, left, 0, Some(ResolvedScale::Suburb), ready_tiles, &p, dt,
                    );
                    w.extend(self.render_map_pane(
                        ui, right, 1, Some(ResolvedScale::Building), Vec::new(), &p, dt,
                    ));
                    w
                } else {
                    self.render_map_pane(ui, avail, 0, None, ready_tiles, &p, dt)
                };
                self.state.tile_loader.set_wanted(&wanted, have);
            });

        // 6. Floating Modals
        draw_modals(ctx, &mut self.state, &p);
    }
}

fn draw_status_bar(ctx: &egui::Context, state: &AppState, p: &SwissPalette, gpu_tiles: usize) {
    egui::TopBottomPanel::bottom("swiss_status_bar")
        .exact_height(22.0)
        .frame(
            Frame::new()
                .fill(p.bg_chrome)
                .inner_margin(Margin::symmetric(8, 2))
                .stroke(Stroke::new(1.0_f32, p.border)),
        )
        .show(ctx, |ui| {
            let mono = |t: String| egui::RichText::new(t).size(9.8).monospace().color(p.ink_muted);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // Messages take the right-hand slot while shown; the source name yields to them.
                if let Some(msg) = &state.status_message {
                    fit_label(ui, egui::RichText::new(msg).size(10.2).color(p.cobalt));
                } else {
                    ui.label(mono(format!("{} ({gpu_tiles} GPU tiles)", state.tile_loader.source_name())));
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    let cam = if state.hover_pane == Some(1) {
                        &state.split_camera
                    } else {
                        &state.camera
                    };
                    let ll = state.hover_lat_lon.unwrap_or_else(|| cam.center_lat_lon());
                    fit_label(
                        ui,
                        mono(format!(
                            "EPSG:4326  {:.5}, {:.5}   |   1:{} (z {:.1})   |   {} suburbs · {} buildings   |   score {:.2} ms",
                            ll.lat,
                            ll.lon,
                            format_thousands(cam.scale_denominator()),
                            cam.zoom,
                            state.suburbs.len(),
                            state.buildings.len(),
                            state.last_score_ms
                        )),
                    );
                });
            });
        });
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Livability Map — Greater Melbourne (Swiss-GIS V1)")
            .with_inner_size([1440.0, 900.0])
            .with_min_inner_size([960.0, 620.0]),
        renderer: eframe::Renderer::Wgpu,
        ..Default::default()
    };

    eframe::run_native(
        "Livability Map",
        native_options,
        Box::new(|cc| Ok(Box::new(LivabilityApp::new(cc)))),
    )
    .map_err(|e| anyhow::anyhow!("eframe failed: {e}"))?;

    Ok(())
}
