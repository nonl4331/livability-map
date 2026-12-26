use crate::state::{AppState, MapTool, Selection};
use crate::theme::{SwissPalette, ink_on, swiss_toggle_button};
use eframe::egui::{self, CornerRadius, Frame, Margin, Stroke};
use livability_engine::overlays::ScaleMode;
use livability_engine::search::SearchResultKind;
use livability_engine::tiles::{BasemapStyle, MapTheme};

/// 32px ultra-compact top Swiss-GIS toolbar designed to stay collision-free down to 960px width.
pub fn draw_toolbar(ctx: &egui::Context, state: &mut AppState, p: &SwissPalette) {
    let mut jump_target: Option<(livability_engine::geo::LatLon, f64, SearchResultKind, String)> =
        None;

    egui::TopBottomPanel::top("swiss_toolbar")
        .exact_height(32.0)
        .frame(
            Frame::new()
                .fill(p.bg_chrome)
                .inner_margin(Margin::symmetric(6, 4))
                .stroke(Stroke::new(1.0_f32, p.border)),
        )
        .show(ctx, |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.horizontal_centered(|ui| {
                // Left panel collapse toggle
                if swiss_toggle_button(
                    ui,
                    p,
                    if state.left_panel_open { "◧" } else { "▢" },
                    state.left_panel_open,
                )
                .on_hover_text("Toggle left panel")
                .clicked()
                {
                    state.left_panel_open = !state.left_panel_open;
                }

                // Compact tool strip
                for (tool, lbl) in [
                    (MapTool::Pan, "Pan"),
                    (MapTool::Select, "Select"),
                    (MapTool::Measure, "Dist"),
                    (MapTool::AddPin, "+Pin"),
                    (MapTool::DrawZone, "+Zone"),
                ] {
                    if swiss_toggle_button(ui, p, lbl, state.active_tool == tool)
                        .on_hover_text(tool.label())
                        .clicked()
                    {
                        state.set_tool(tool);
                    }
                }

                ui.separator();

                // [Map Only | Overlays] toggle
                if swiss_toggle_button(ui, p, "Map Only", !state.overlays.overlays_enabled)
                    .clicked()
                {
                    state.overlays.overlays_enabled = false;
                }
                if swiss_toggle_button(ui, p, "Overlays", state.overlays.overlays_enabled).clicked()
                {
                    state.overlays.overlays_enabled = true;
                }

                ui.separator();

                // Offline Search Box
                let search_resp = ui.add_sized(
                    egui::vec2(142.0, 21.0),
                    egui::TextEdit::singleline(&mut state.search_query)
                        .hint_text("Search suburb, bus…")
                        .vertical_align(egui::Align::Center),
                );
                let submit = search_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if search_resp.changed() {
                    state.update_search();
                }

                // Autocomplete dropdown anchored directly below search box
                if submit && let Some(hit) = state.search_hits.first() {
                    jump_target = Some((hit.coord, hit.kind.recommended_zoom(), hit.kind, hit.ref_id.clone()));
                }
                // Results close when focus moves elsewhere and reopen when the box is clicked again.
                let open_id = egui::Id::new("search_open");
                let mut open = ctx.data(|d| d.get_temp(open_id).unwrap_or(false)) || search_resp.has_focus();
                if open && !state.search_query.trim().is_empty() {
                    let drop_pos = search_resp.rect.left_bottom() + egui::vec2(0.0, 2.0);
                    let dropdown = egui::Area::new(egui::Id::new("search_dropdown"))
                        .fixed_pos(drop_pos)
                        .order(egui::Order::Foreground)
                        .show(ctx, |ui| {
                            Frame::new()
                                .fill(p.bg_inset)
                                .stroke(Stroke::new(1.0_f32, p.border_strong))
                                .inner_margin(Margin::same(4))
                                .corner_radius(CornerRadius::same(2))
                                .show(ui, |ui| {
                                    ui.set_width(400.0);
                                    if state.search_hits.is_empty() {
                                        ui.label(
                                            egui::RichText::new("No matching suburb, address, line, stop or pin")
                                                .size(10.5)
                                                .color(p.ink_muted),
                                        );
                                    }
                                    for hit in &state.search_hits {
                                        let row_resp = ui.horizontal(|ui| {
                                            ui.label(
                                                egui::RichText::new(hit.kind.tag())
                                                    .size(9.0)
                                                    .monospace()
                                                    .color(p.cobalt),
                                            );
                                            let btn = ui.add(
                                                egui::Button::new(
                                                    egui::RichText::new(format!(
                                                        "{}  ({})",
                                                        hit.title, hit.subtitle
                                                    ))
                                                    .size(10.5)
                                                    .color(p.ink_primary),
                                                )
                                                .frame(false)
                                                .truncate(),
                                            );
                                            btn.clicked()
                                        });
                                        if row_resp.inner {
                                            jump_target = Some((
                                                hit.coord,
                                                hit.kind.recommended_zoom(),
                                                hit.kind,
                                                hit.ref_id.clone(),
                                            ));
                                        }
                                    }
                                });
                        });
                    if search_resp.clicked_elsewhere() && dropdown.response.clicked_elsewhere() {
                        open = false;
                    }
                }
                ctx.data_mut(|d| d.insert_temp(open_id, open));

                ui.separator();

                // Compact Scale dropdown
                let short_scale = match state.overlays.scale_mode {
                    ScaleMode::Auto => "Scale: Auto",
                    ScaleMode::Suburb => "Scale: Suburb",
                    ScaleMode::Building => "Scale: Bldg",
                };
                egui::ComboBox::from_id_salt("scale_mode_combo")
                    .selected_text(short_scale)
                    .width(92.0)
                    .show_ui(ui, |ui| {
                        for m in [ScaleMode::Auto, ScaleMode::Suburb, ScaleMode::Building] {
                            ui.selectable_value(&mut state.overlays.scale_mode, m, m.label());
                        }
                    });

                // Compact Basemap dropdown (prevents horizontal label crowding!)
                egui::ComboBox::from_id_salt("basemap_style_combo")
                    .selected_text(format!("Map: {}", state.basemap_style.label()))
                    .width(86.0)
                    .show_ui(ui, |ui| {
                        for bs in BasemapStyle::all() {
                            ui.selectable_value(&mut state.basemap_style, bs, bs.label());
                        }
                    });

                // Dual-Scale Split View toggle
                if swiss_toggle_button(ui, p, "Split", state.split_view)
                    .on_hover_text("Dual-Scale Split View: Metro Suburbs + Building Drilldown")
                    .clicked()
                {
                    state.toggle_split();
                }

                super::feature_manager::draw_tools_menu(ui, state);

                // Right-aligned status & toggles
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if swiss_toggle_button(
                        ui,
                        p,
                        if state.right_panel_open { "◨" } else { "▢" },
                        state.right_panel_open,
                    )
                    .on_hover_text("Toggle Inspector panel")
                    .clicked()
                    {
                        state.right_panel_open = !state.right_panel_open;
                    }

                    let theme_lbl = match state.theme {
                        MapTheme::Light => "Dark",
                        MapTheme::Dark => "Paper",
                    };
                    if ui
                        .add(
                            egui::Button::new(egui::RichText::new(theme_lbl).size(10.2))
                                .corner_radius(CornerRadius::same(2)),
                        )
                        .on_hover_text("Toggle Swiss Paper Light / Matte Dark theme")
                        .clicked()
                    {
                        state.theme = match state.theme {
                            MapTheme::Light => MapTheme::Dark,
                            MapTheme::Dark => MapTheme::Light,
                        };
                    }

                    let offline = state.is_offline();
                    let off_lbl = if offline { "OFFLINE" } else { "Online" };
                    let (off_fill, off_fg) = if offline {
                        (p.warn_amber, ink_on(p.warn_amber))
                    } else {
                        (p.bg_inset, p.ink_primary)
                    };
                    if ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new(off_lbl)
                                    .size(10.0)
                                    .strong()
                                    .color(off_fg),
                            )
                            .fill(off_fill)
                            .stroke(Stroke::new(1.0_f32, p.border))
                            .corner_radius(CornerRadius::same(2)),
                        )
                        .on_hover_text("Hard Offline Mode: blocks all outbound network requests")
                        .clicked()
                    {
                        state.toggle_offline();
                    }

                    // Clickable Staleness badge -> Data Manager modal
                    let flagged = state.flagged_dataset_count();
                    let (badge_txt, badge_color) = if state.outdated_metrics() > 0 {
                        ("Sync needed".to_string(), p.warn_amber)
                    } else if flagged == 0 {
                        ("Fresh".to_string(), p.ok_green)
                    } else {
                        (format!("▲ {flagged}"), p.warn_amber)
                    };
                    if ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new(badge_txt)
                                    .size(10.0)
                                    .strong()
                                    .color(badge_color),
                            )
                            .fill(p.bg_inset)
                            .stroke(Stroke::new(1.0_f32, badge_color))
                            .corner_radius(CornerRadius::same(2)),
                        )
                        .on_hover_text(match state.outdated_metrics() {
                            0 => "Open Data Manager & Freshness Audit".to_owned(),
                            n => format!("{n} measurements were made by an earlier version and are not in use. Sync in Data Manager to work them out again."),
                        })
                        .clicked()
                    {
                        state.show_data_manager = true;
                    }
                });
            });
        });

    if let Some((coord, zoom, kind, ref_id)) = jump_target {
        if kind == SearchResultKind::TransitLine {
            if let Ok(line) = ref_id.parse::<usize>() {
                state.shown_line = None;
                state.toggle_line(line, true);
            }
        } else {
            state.fly_to(coord, zoom, kind == SearchResultKind::Building);
        }
        if kind == SearchResultKind::Building {
            if let Ok(bid) = ref_id.parse::<u64>()
                && let Some(pos) = state.buildings.find_by_id(bid)
            {
                state.selection = Selection::Building(pos);
            }
        } else if kind == SearchResultKind::Suburb
            && let Some(pos) = state.suburbs.find_by_id(&ref_id)
        {
            state.selection = Selection::Suburb(pos);
        }
        state.search_query.clear();
        state.search_hits.clear();
    }
}
