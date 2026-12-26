use crate::features::Feature;
use crate::state::{AppState, Selection};
use crate::theme::{SwissPalette, fit_label, ink_on, section_header};
use crate::ui::lines::draw_lines_nearby;
use chrono::Utc;
use eframe::egui::{self, CornerRadius, Frame, Margin, Stroke};
use livability_engine::scoring::{
    CellScoreVisual, FactorMetric, InspectorRow, Place, ProfileCompareMode, figures_parent,
};
use livability_engine::user_store::{CompareItemKind, UserPin};

/// 268px right docked `INSPECTOR` + `PINNED COMPARE` matching both View 1 & View 2 in `poc_swiss_gis_iteration.md`.
pub fn draw_inspector_panel(ctx: &egui::Context, state: &mut AppState, p: &SwissPalette) {
    if !state.right_panel_open {
        return;
    }

    egui::SidePanel::right("inspector_panel")
        .exact_width(272.0)
        .resizable(false)
        .frame(
            Frame::new()
                .fill(p.bg_panel)
                .inner_margin(Margin::symmetric(8, 6))
                .stroke(Stroke::new(1.0_f32, p.border)),
        )
        .show(ctx, |ui| {
            // --- Top Inspector Breakdown ---
            let pinned_area_height = 148.0;
            egui::ScrollArea::vertical()
                .id_salt("inspector_scroll")
                .auto_shrink([false, false])
                .max_height((ui.available_height() - pinned_area_height).max(160.0))
                .show(ui, |ui| {
                    match state.selection {
                        Selection::None => {
                            section_header(ui, p, "INSPECTOR", Some("Click map"));
                            ui.label(
                                egui::RichText::new(
                                    "Click any Melbourne suburb (z < 14.5) or zoom into individual buildings (z ≥ 14.5) to inspect its full factor breakdown.",
                                )
                                .size(10.8)
                                .color(p.ink_muted),
                            );
                        }
                        Selection::Suburb(idx) => {
                            if let (Some(sub), Some(&vis)) = (
                                state.suburbs.suburbs.get(idx).cloned(),
                                state.own_suburb_scores.get(idx),
                            ) {
                                let Some(breakdown) = state.explain(Place::Suburb(idx)) else { return };

                                section_header(ui, p, "SUBURB INSPECTOR", Some(&sub.postcode));
                                draw_title_row(ui, state, vis, p, |ui| {
                                        ui.label(egui::RichText::new(&sub.name).size(14.5).strong());
                                        ui.label(
                                            egui::RichText::new(if sub.lga.is_empty() {
                                                format!("{:.4}, {:.4}", sub.centroid.lat, sub.centroid.lon)
                                            } else {
                                                format!("{} LGA · {:.4}, {:.4}", sub.lga, sub.centroid.lat, sub.centroid.lon)
                                            })
                                            .size(9.5)
                                            .color(p.ink_muted),
                                        );
                                });
                                draw_compare_note(ui, state, p);

                                if let Some(comm) = &breakdown.commute_summary {
                                    ui.label(egui::RichText::new(comm).size(10.2).color(p.cobalt));
                                }
                                if let Some(zn) = &breakdown.user_zone_note {
                                    ui.label(egui::RichText::new(zn).size(10.0).strong().color(if zn.starts_with("Excluded") { p.err_red } else { p.ok_green }));
                                }

                                draw_failed_box(ui, &breakdown.failed_reasons, p);

                                ui.horizontal(|ui| {
                                    let zoom = if state.has_buildings(idx) { "Zoom to Buildings →" } else { "Zoom to Suburb →" };
                                    if ui.small_button(zoom).clicked() {
                                        let near = state.has_buildings(idx);
                                        state.fly_to(sub.centroid, if near { 16.3 } else { 14.0 }, near);
                                    }
                                    if ui.small_button("Pin Compare").clicked() {
                                        state.pin_selection_to_compare();
                                    }
                                    if ui.small_button("+ Pin").clicked() {
                                        state.editing_pin = Some(UserPin {
                                            id: format!("pin_{}", Utc::now().timestamp_millis()),
                                            region_id: state.manifest.region.id.clone(),
                                            title: sub.name.clone(),
                                            coord: sub.centroid,
                                            rating: Some(4),
                                            tags: vec!["suburb".into()],
                                            notes: String::new(),
                                            created_at: Utc::now().timestamp(),
                                        });
                                        state.show_pin_modal = true;
                                    }
                                });

                                draw_features(ui, state, p, Place::Suburb(idx), |f| f.summary);

                                section_header(ui, p, "SUBURB FIGURES", Some("Score /100"));
                                if uses_estimates(state) {
                                    draw_note(ui, p, &estimate_note(&sub.name, sub.figures_from.as_deref()));
                                }
                                draw_inspector_table(ui, &breakdown.context_rows, p);

                                draw_features(ui, state, p, Place::Suburb(idx), |f| f.inspector);

                                let lines = state.transit.lines_within(&sub.polygon, sub.centroid);
                                draw_lines_nearby(ui, state, p, &lines, false);
                            }
                        }
                        Selection::Building(idx) => {
                            if let (Some(b), Some(&vis)) = (
                                state.buildings.buildings.get(idx).cloned(),
                                state.own_building_scores.get(idx),
                            ) {
                                let parent_sub = figures_parent(&state.buildings, &state.suburbs, idx)
                                    .map(|si| &state.suburbs.suburbs[si]);

                                let Some(breakdown) = state.explain(Place::Building(idx)) else { return };
                                let parent_name = parent_sub.and_then(|s| s.figures_from.clone());

                                section_header(ui, p, "BUILDING INSPECTOR", Some(&b.suburb));
                                draw_title_row(ui, state, vis, p, |ui| {
                                        ui.label(egui::RichText::new(&b.address).size(13.5).strong());
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "{} · {}F · {:.0} m² · {}",
                                                b.building_type.label(),
                                                b.levels,
                                                b.area_sqm,
                                                b.source
                                            ))
                                            .size(9.5)
                                            .color(p.ink_muted),
                                        );
                                });
                                draw_compare_note(ui, state, p);

                                if let Some(comm) = &breakdown.commute_summary {
                                    ui.label(egui::RichText::new(comm).size(10.2).color(p.cobalt));
                                }
                                if let Some(zn) = &breakdown.user_zone_note {
                                    ui.label(egui::RichText::new(zn).size(10.0).strong().color(if zn.starts_with("Excluded") { p.err_red } else { p.ok_green }));
                                }

                                draw_failed_box(ui, &breakdown.failed_reasons, p);

                                ui.horizontal(|ui| {
                                    if let Some(sub_idx) = state
                                        .buildings
                                        .parent_suburb_indices
                                        .get(idx)
                                        .copied()
                                        .flatten()
                                        && ui.small_button("← Suburb").clicked()
                                    {
                                        state.selection = Selection::Suburb(sub_idx);
                                        state.fly_to(state.suburbs.suburbs[sub_idx].centroid, 12.6, false);
                                    }
                                    if ui.small_button("Pin Compare").clicked() {
                                        state.pin_selection_to_compare();
                                    }
                                    if ui.small_button("+ Note").clicked() {
                                        state.editing_pin = Some(UserPin {
                                            id: format!("pin_{}", Utc::now().timestamp_millis()),
                                            region_id: state.manifest.region.id.clone(),
                                            title: b.address.clone(),
                                            coord: b.centroid,
                                            rating: Some(4),
                                            tags: vec!["inspection".into()],
                                            notes: String::new(),
                                            created_at: Utc::now().timestamp(),
                                        });
                                        state.show_pin_modal = true;
                                    }
                                });

                                section_header(ui, p, "BUILDING-SCALE METRICS", Some("Hyper-local"));
                                draw_inspector_table(ui, &breakdown.building_rows, p);

                                draw_features(ui, state, p, Place::Building(idx), |f| f.summary);

                                section_header(ui, p, "SUBURB FIGURES", Some(&b.suburb));
                                if uses_estimates(state) {
                                    draw_note(ui, p, &estimate_note(&b.suburb, parent_name.as_deref()));
                                }
                                draw_inspector_table(ui, &breakdown.context_rows, p);

                                draw_features(ui, state, p, Place::Building(idx), |f| f.inspector);

                                let lines = state.transit.lines_near(b.centroid, 600.0);
                                draw_lines_nearby(ui, state, p, &lines, true);
                            }
                        }
                    }
                });

            // --- Bottom Pinned Compare Table ---
            section_header(ui, p, "PINNED COMPARE", Some(&format!("{} items", state.pinned_compare.len())));
            let mut fly_to: Option<(livability_engine::geo::LatLon, CompareItemKind, String)> = None;
            let mut remove_key: Option<String> = None;

            egui::ScrollArea::vertical()
                .id_salt("pinned_compare_scroll")
                .max_height(88.0)
                .show(ui, |ui| {
                    for item in &state.pinned_compare {
                        let score_opt = lookup_pinned_score(state, item);
                        ui.horizontal(|ui| {
                            let tag = if item.kind == CompareItemKind::Building { "BLD" } else { "SUB" };
                            ui.label(egui::RichText::new(tag).size(8.8).monospace().color(p.ink_muted));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.small_button("×").on_hover_text("Unpin").clicked() {
                                    remove_key = Some(item.key.clone());
                                }
                                draw_score_chip(ui, state, score_opt, p);
                                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                    let name = egui::RichText::new(&item.label).size(10.3).color(p.ink_primary);
                                    if ui.add(egui::Button::new(name).frame(false).truncate()).clicked() {
                                        fly_to = Some((item.coord, item.kind, item.ref_id.clone()));
                                    }
                                });
                            });
                        });
                    }
                    if state.pinned_compare.is_empty() {
                        ui.label(
                            egui::RichText::new("Use Pin Compare on a suburb or building to list it here.")
                                .size(10.0)
                                .color(p.ink_muted),
                        );
                    }
                });

            ui.add_space(2.0);
            if ui
                .add_sized(
                    egui::vec2(ui.available_width(), 22.0),
                    egui::Button::new(egui::RichText::new("Open Side-by-Side Compare Table…").size(10.5)),
                )
                .clicked()
            {
                state.show_compare_modal = true;
            }

            if let Some(k) = remove_key {
                state.remove_pinned_compare(&k);
            }
            if let Some((coord, kind, ref_id)) = fly_to {
                let building = kind == CompareItemKind::Building;
                state.fly_to(coord, if building { 16.6 } else { 13.4 }, building);
                let found = if building {
                    ref_id
                        .parse::<u64>()
                        .ok()
                        .and_then(|id| state.buildings.find_by_id(id))
                        .map(Selection::Building)
                } else {
                    state.suburbs.find_by_id(&ref_id).map(Selection::Suburb)
                };
                if let Some(sel) = found {
                    state.selection = sel;
                }
            }
        });
}

/// Colour swatch plus score in ink: ramp colours alone are unreadable as text on paper.
pub fn draw_score_chip(
    ui: &mut egui::Ui,
    state: &AppState,
    score: Option<CellScoreVisual>,
    p: &SwissPalette,
) {
    let Some(v) = score else {
        ui.label(egui::RichText::new("—").size(10.5).monospace().color(p.ink_muted));
        return;
    };
    let failed = v.is_failed();
    let text = egui::RichText::new(format!("{:>3}", state.score_text(v))).size(10.5).monospace();
    ui.label(if failed { text.color(p.err_red) } else { text.strong() })
        .on_hover_text(if failed { "Fails a dealbreaker" } else { "Passes all dealbreakers" });
    let (rect, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, CornerRadius::ZERO, state.score_color(v.score));
    ui.painter().rect_stroke(rect, CornerRadius::ZERO, Stroke::new(1.0_f32, p.border_strong), egui::StrokeKind::Inside);
}

/// Name and address on the left (wrapping), score badge pinned right.
fn draw_title_row(
    ui: &mut egui::Ui,
    state: &AppState,
    v: CellScoreVisual,
    p: &SwissPalette,
    title: impl FnOnce(&mut egui::Ui),
) {
    ui.horizontal(|ui| {
        let text_width = ui.available_width() - 56.0;
        ui.vertical(|ui| {
            ui.set_width(text_width);
            title(ui);
        });
        draw_score_badge(ui, state, v, p);
    });
}

fn draw_score_badge(ui: &mut egui::Ui, state: &AppState, v: CellScoreVisual, p: &SwissPalette) {
    let failed = v.is_failed();
    let bg = if failed { p.err_red } else { state.score_color(v.score) };
    let tag = if state.is_diff() {
        "A − B"
    } else if failed {
        "FAIL"
    } else if v.score * 100.0 >= state.overlays.pass_bar {
        "PASS"
    } else {
        "LOW"
    };
    let (rect, _) = ui.allocate_exact_size(egui::vec2(46.0, 36.0), egui::Sense::hover());
    let ink = ink_on(bg);
    ui.painter().rect_filled(rect, CornerRadius::same(2), bg);
    ui.painter().text(
        rect.center() - egui::vec2(0.0, 5.0),
        egui::Align2::CENTER_CENTER,
        state.score_text(v),
        egui::FontId::monospace(16.0),
        ink,
    );
    ui.painter().text(
        rect.center() + egui::vec2(0.0, 11.0),
        egui::Align2::CENTER_CENTER,
        tag,
        egui::FontId::monospace(8.5),
        ink,
    );
}

/// The badge combines two profiles in compare views while the factor rows explain only the active one.
fn draw_compare_note(ui: &mut egui::Ui, state: &AppState, p: &SwissPalette) {
    let small = |t: String| egui::RichText::new(t).size(9.5).color(p.ink_muted);
    let visual = match state.selection {
        Selection::Suburb(i) => state.suburb_scores.get(i),
        Selection::Building(i) => state.building_scores.get(i),
        _ => None,
    };
    let here = visual.filter(|v| !v.is_no_data()).map_or(String::new(), |v| format!(" ({:.0} here)", v.score * 100.0));
    let active = state.active_profile();
    if let Some(f) = active.solo_factor.and_then(|i| active.factors.get(i)) {
        let name = state.metrics.for_factor(f.metric).map_or(f.name.as_str(), |c| c.spec.name);
        ui.label(small(format!("The map shows {name} alone{here}. The score and rows here are for the whole profile.")));
    }
    if state.compare_mode == ProfileCompareMode::Single {
        return;
    }
    let b = &state.profiles[state.compare_profile_idx.min(state.profiles.len() - 1)].name;
    ui.label(
        egui::RichText::new(format!(
            "The map shows {}{here}, A = {}, B = {b}. The score and rows here are for A.",
            state.compare_mode.label(),
            state.active_profile().name
        ))
        .size(9.5)
        .color(p.ink_muted),
    );
}

/// Whether any factor that counts still rests on built-in figures.
fn uses_estimates(state: &AppState) -> bool {
    let counts = |m: FactorMetric| m.is_estimate() && state.metrics.for_factor(m).is_none();
    state.active_profile().factors.iter().any(|f| f.enabled && counts(f.metric))
}

fn estimate_note(name: &str, figures_from: Option<&str>) -> String {
    match figures_from {
        None => format!("Some figures are missing for {name}. The score leaves them out, so compare it carefully."),
        Some(from) if from != name => {
            format!("Rows marked \"built-in estimate\" are approximate, here the ones for neighbouring {from}.")
        }
        Some(_) => "Rows marked \"built-in estimate\" are approximate, not downloaded data.".into(),
    }
}

/// Sections added by optional features.
fn draw_features(
    ui: &mut egui::Ui,
    state: &mut AppState,
    p: &SwissPalette,
    place: Place,
    part: fn(&Feature) -> Option<fn(&mut egui::Ui, &mut AppState, &SwissPalette, Place)>,
) {
    for draw in state.features.active().filter_map(part) {
        draw(ui, state, p, place);
    }
}

fn draw_note(ui: &mut egui::Ui, p: &SwissPalette, text: &str) {
    ui.label(egui::RichText::new(text).size(9.5).color(p.ink_muted));
}

fn draw_failed_box(ui: &mut egui::Ui, reasons: &[String], p: &SwissPalette) {
    if reasons.is_empty() {
        return;
    }
    Frame::new()
        .fill(p.bg_inset)
        .stroke(Stroke::new(1.0_f32, p.err_red))
        .inner_margin(Margin::same(4))
        .corner_radius(CornerRadius::same(2))
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new("DEALBREAKER FAILED")
                    .size(9.5)
                    .strong()
                    .color(p.err_red),
            );
            for r in reasons {
                ui.label(egui::RichText::new(format!("• {r}")).size(9.8).color(p.ink_primary));
            }
        });
}

fn draw_inspector_table(ui: &mut egui::Ui, rows: &[InspectorRow], p: &SwissPalette) {
    for r in rows {
        ui.horizontal(|ui| {
            let lbl_col = if r.failed { p.err_red } else { p.ink_primary };
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // Fixed-width score column keeps the raw values aligned.
                ui.label(
                    egui::RichText::new(format!("{:>3.0}", r.score_100.round()))
                        .size(10.0)
                        .strong()
                        .monospace()
                        .color(lbl_col),
                );
                ui.label(egui::RichText::new(&r.raw_display).size(9.8).monospace().color(p.ink_muted));
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    fit_label(ui, egui::RichText::new(&r.label).size(10.2).color(lbl_col));
                });
            });
        });
        if let Some(plain) = &r.plain {
            ui.add(egui::Label::new(egui::RichText::new(plain).size(9.4).color(p.ink_muted)).wrap());
        }
        // Crisp 2px monochrome Swiss progress bar (no gradients/glows)
        let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 3.0), egui::Sense::hover());
        let frac = (r.score_100 / 100.0).clamp(0.0, 1.0);
        ui.painter().rect_filled(rect, CornerRadius::ZERO, p.bar_track);
        let fill_rect = egui::Rect::from_min_size(rect.min, egui::vec2(rect.width() * frac, rect.height()));
        let bar_col = if r.failed { p.err_red } else { p.bar_fill };
        ui.painter().rect_filled(fill_rect, CornerRadius::ZERO, bar_col);

        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if r.freshness.is_flagged() {
                    ui.label(
                        egui::RichText::new(r.freshness.short_tag())
                            .size(8.6)
                            .monospace()
                            .color(p.warn_amber),
                    );
                }
                if r.points_lost >= 0.5 {
                    ui.label(egui::RichText::new(format!("−{:.0} pts", r.points_lost)).size(8.8).monospace().color(p.ink_muted))
                        .on_hover_text(format!(
                            "Counts for {:.0}% of the score and costs {:.1} of 100 points",
                            r.share * 100.0,
                            r.points_lost
                        ));
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    let source = format!("{} · {}", r.scale_tag, r.provenance);
                    fit_label(ui, egui::RichText::new(source).size(8.8).monospace().color(p.ink_muted));
                });
            });
        });
        ui.add_space(2.0);
    }
}

pub fn lookup_pinned_score(
    state: &AppState,
    item: &livability_engine::user_store::PinnedCompareItem,
) -> Option<CellScoreVisual> {
    match item.kind {
        CompareItemKind::Suburb => {
            let idx = state.suburbs.find_by_id(&item.ref_id)?;
            state.own_suburb_scores.get(idx).copied()
        }
        CompareItemKind::Building => {
            let bid = item.ref_id.parse::<u64>().ok()?;
            let idx = state.buildings.find_by_id(bid)?;
            state.own_building_scores.get(idx).copied()
        }
    }
}
