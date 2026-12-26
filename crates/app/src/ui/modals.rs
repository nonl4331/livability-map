use crate::state::AppState;
use livability_engine::user_store::UserPolygonRole;
use livability_ingest::staleness::freshness_map;

use crate::state::MapTool;
use crate::theme::{SwissPalette, fit_label, section_header, swiss_toggle_button};
use crate::ui::inspector::{draw_score_chip, lookup_pinned_score};
use eframe::egui::{self, Align2, CornerRadius, Frame, Margin, Stroke};
use livability_engine::freshness::{FreshnessStatus, StaleMitigationPolicy};
use livability_engine::scoring::{Place, suburb_minutes};
use livability_engine::user_store::{CompareItemKind, PinnedCompareItem, export_profile_json, import_profile_json};

/// Render all floating modal windows (Data Manager, Compare Matrix, Profile JSON, Pin Editor).
pub fn draw_modals(ctx: &egui::Context, state: &mut AppState, p: &SwissPalette) {
    draw_data_manager_modal(ctx, state, p);
    draw_compare_matrix_modal(ctx, state, p);
    draw_profile_json_modal(ctx, state, p);
    draw_pin_editor_modal(ctx, state, p);
    draw_zone_window(ctx, state, p);
    super::feature_manager::draw_windows(ctx, state, p);
}

/// Shared window chrome: centred, fixed (no collapse arrow), never wider than the app.
pub fn modal<'a>(title: &str, ctx: &egui::Context) -> egui::Window<'a> {
    egui::Window::new(egui::RichText::new(title).size(11.5))
        .id(egui::Id::new(title))
        .anchor(Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
        .collapsible(false)
        .resizable(false)
        .max_width(ctx.screen_rect().width() - 40.0)
}

fn draw_data_manager_modal(ctx: &egui::Context, state: &mut AppState, p: &SwissPalette) {
    if !state.show_data_manager {
        return;
    }
    let mut open = state.show_data_manager;
    modal("DATA MANAGER & FRESHNESS AUDIT — GREATER MELBOURNE", ctx)
        .open(&mut open)
        .default_width(680.0)
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Stale Data Policy:").size(10.5).strong());
                let cur = state.active_profile().stale_mitigation;
                egui::ComboBox::from_id_salt("stale_policy_combo")
                    .selected_text(cur.label())
                    .width(220.0)
                    .show_ui(ui, |ui| {
                        for pol in [
                            StaleMitigationPolicy::WarnOnly,
                            StaleMitigationPolicy::ConfidenceDownWeight,
                            StaleMitigationPolicy::AutoExclude,
                        ] {
                            if ui
                                .selectable_value(&mut state.active_profile_mut().stale_mitigation, pol, pol.label())
                                .changed()
                            {
                                state.recompute_scores();
                            }
                        }
                    });

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if state.sync_job.is_some() {
                        ui.label(egui::RichText::new("Syncing… you can keep using the map").color(p.cobalt));
                        ui.add(egui::Spinner::new().size(13.0).color(p.cobalt));
                        return;
                    }
                    let online = !state.is_offline();
                    if ui
                        .add_enabled(online, egui::Button::new("Sync Online"))
                        .on_hover_text("Download buildings, addresses, timetable and the stored map (some 800 MB the first time)")
                        .on_disabled_hover_text("Offline mode is on")
                        .clicked()
                    {
                        state.start_region_sync(true);
                    }
                    if ui
                        .button("Rebuild From Cache")
                        .on_hover_text("Rebuild melbourne.db from downloaded data, without network access")
                        .clicked()
                    {
                        state.start_region_sync(false);
                    }
                });
            });

            section_header(ui, p, "MELBOURNE REGION PACK DATASETS", Some("melbourne.db"));

            // Leaves room for the sections around it, so the window always fits the screen.
            let room = (ctx.screen_rect().height() - 330.0).max(120.0);
            egui::ScrollArea::vertical().id_salt("freshness_scroll").max_height(room).show(ui, |ui| egui::Grid::new("freshness_grid")
                .num_columns(5)
                .striped(true)
                .spacing([12.0, 4.0])
                .show(ui, |ui| {
                    for hdr in ["DATASET", "NAME", "STATUS", "RECORDS", "DETAIL"] {
                        ui.label(egui::RichText::new(hdr).size(9.5).strong().color(p.ink_muted));
                    }
                    ui.end_row();

                    for rec in &state.freshness_records {
                        let status_col = match rec.status.severity() {
                            _ if rec.status == FreshnessStatus::Estimate => p.ink_muted,
                            0 => p.ok_green,
                            1 => p.warn_amber,
                            _ => p.err_red,
                        };
                        ui.label(egui::RichText::new(&rec.dataset_id).size(10.0).monospace());
                        ui.label(egui::RichText::new(&rec.name).size(10.2));
                        ui.label(
                            egui::RichText::new(rec.status.short_tag())
                                .size(9.5)
                                .strong()
                                .monospace()
                                .color(status_col),
                        );
                        ui.label(
                            egui::RichText::new(format!("{}", rec.record_count))
                                .size(10.0)
                                .monospace(),
                        );
                        ui.label(egui::RichText::new(rec.status.label()).size(10.0).color(p.ink_muted));
                        ui.end_row();
                    }
                }));

            if !state.sync_notes.is_empty() {
                section_header(ui, p, "LAST SYNC", None);
                egui::ScrollArea::vertical().max_height(80.0).show(ui, |ui| {
                    for note in &state.sync_notes {
                        ui.label(egui::RichText::new(note).size(9.8).color(p.ink_muted));
                    }
                });
            }

            section_header(ui, p, "LOCAL STORAGE", None);
            for (what, path) in [
                ("Region", state.paths.region_db("melbourne")),
                ("Map", state.paths.region_offline_map("melbourne")),
                ("User", state.paths.user_db.clone()),
                ("Cache", state.paths.cache_dir.clone()),
            ] {
                let line = format!("{what:<7} {}", path.display());
                fit_label(ui, egui::RichText::new(&line).size(9.5).monospace().color(p.ink_muted)).on_hover_text(line);
            }
        });
    state.show_data_manager = open;
}

fn draw_compare_matrix_modal(ctx: &egui::Context, state: &mut AppState, p: &SwissPalette) {
    if !state.show_compare_modal {
        return;
    }
    let mut open = true;
    modal("SIDE-BY-SIDE COMPARISON MATRIX", ctx).default_width(780.0).open(&mut open).show(ctx, |ui| {
        if state.pinned_compare.is_empty() {
            ui.label("Pin suburbs or buildings from the Inspector to compare them side-by-side.");
            return;
        }
        let anchor = state
            .active_profile()
            .anchors
            .iter()
            .zip(&state.routing_cache.raptors)
            .find(|(a, _)| a.enabled);
        let commute_hdr = anchor.map_or("COMMUTE".to_owned(), |(a, _)| {
            let short: String = a.name.split('(').next().unwrap_or("").trim().chars().take(18).collect();
            format!("TO {}", short.to_uppercase())
        });
        let mono = |t: String| egui::RichText::new(t).monospace();
        let dash = || "—".to_owned();

        let inputs = state.inputs();
        let factors: Vec<_> = state
            .active_profile()
            .factors
            .iter()
            .filter(|f| f.enabled && f.weight > 0.0 && inputs.has_data(f))
            .collect();
        let find = |item: &PinnedCompareItem| match item.kind {
            CompareItemKind::Suburb => state.suburbs.find_by_id(&item.ref_id).map(Place::Suburb),
            CompareItemKind::Building => {
                item.ref_id.parse().ok().and_then(|id| state.buildings.find_by_id(id)).map(Place::Building)
            }
        };

        // One column per place, so that any number of factors stays readable.
        egui::ScrollArea::both().max_height(ctx.screen_rect().height() - 200.0).show(ui, |ui| {
            egui::Grid::new("compare_matrix_grid").striped(true).spacing([16.0, 4.0]).show(ui, |ui| {
                let head = |ui: &mut egui::Ui, t: &str| ui.label(egui::RichText::new(t).size(9.5).color(p.ink_muted));
                head(ui, "");
                for item in &state.pinned_compare {
                    ui.scope(|ui| {
                        ui.set_max_width(150.0);
                        fit_label(ui, egui::RichText::new(&item.label).strong()).on_hover_text(&item.label);
                    });
                }
                ui.end_row();
                head(ui, if state.is_diff() { "A − B" } else { "SCORE" });
                for item in &state.pinned_compare {
                    ui.horizontal(|ui| draw_score_chip(ui, state, lookup_pinned_score(state, item), p));
                }
                ui.end_row();
                if let Some((a, r)) = anchor {
                    head(ui, &commute_hdr);
                    for item in &state.pinned_compare {
                        let minutes = match find(item) {
                            Some(Place::Suburb(i)) => suburb_minutes(&state.suburbs.suburbs[i], a.mode, r, &state.transit),
                            _ => state.transit.minutes_for_mode(r, a.mode, item.coord),
                        };
                        ui.label(mono(if minutes.is_finite() { format!("{minutes:.0} min") } else { dash() }));
                    }
                    ui.end_row();
                }
                for f in factors {
                    let name = inputs.metrics.for_factor(f.metric).map_or(f.name.as_str(), |c| c.spec.name);
                    head(ui, name);
                    let cells: Vec<Option<(f32, f32)>> = state
                        .pinned_compare
                        .iter()
                        .map(|item| {
                            let place = find(item)?;
                            Some((inputs.factor_value(f, place)?, inputs.factor_mark(f, place)?))
                        })
                        .collect();
                    let best = cells.iter().flatten().map(|c| c.1).fold(f32::NEG_INFINITY, f32::max);
                    let differ = cells.iter().flatten().any(|c| c.1 < best - 0.01);
                    for c in cells {
                        let text = mono(c.map_or_else(dash, |c| inputs.factor_text(f, c.0)));
                        ui.label(if differ && c.is_some_and(|c| c.1 >= best - 0.01) { text.strong().underline() } else { text });
                    }
                    ui.end_row();
                }
            });
        });
        ui.label(
            egui::RichText::new("Factors of the active profile. Underlined: best of these places. Red scores fail a dealbreaker. — means no figure there.")
                .size(9.5)
                .color(p.ink_muted),
        );
    });
    state.show_compare_modal = open;
}

fn draw_profile_json_modal(ctx: &egui::Context, state: &mut AppState, _p: &SwissPalette) {
    if !state.show_profile_json_modal {
        return;
    }
    let mut open = state.show_profile_json_modal;
    let mut imported_ok = false;
    modal("SHARE / IMPORT PROFILE (.livability.json)", ctx)
        .open(&mut open)
        .default_width(540.0)
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                if ui
                    .checkbox(
                        &mut state.profile_export_anonymize,
                        "Anonymize Personal Anchors (strip coordinates)",
                    )
                    .changed()
                {
                    state.profile_json_buffer = export_profile_json(
                        state.active_profile(),
                        state.profile_export_anonymize,
                    )
                    .unwrap_or_default();
                }
                if ui.button("Copy JSON").clicked() {
                    ui.ctx().copy_text(state.profile_json_buffer.clone());
                    state.status_message = Some("Copied profile JSON to clipboard".into());
                }
            });

            egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
                ui.add_sized(
                    egui::vec2(ui.available_width(), 240.0),
                    egui::TextEdit::multiline(&mut state.profile_json_buffer).code_editor(),
                );
            });

            ui.horizontal(|ui| {
                if ui.button("Import JSON as New Profile").clicked() {
                    match import_profile_json(&state.profile_json_buffer) {
                        Ok(mut imported) => {
                            imported.id = format!("imported_{}", chrono::Utc::now().timestamp_millis());
                            imported.apply_dataset_freshness(&freshness_map(&state.freshness_records), &state.metrics);
                            state.profiles.push(imported);
                            state.active_profile_idx = state.profiles.len() - 1;
                            state.save_active_profile();
                            state.recompute_routing_and_scores();
                            state.status_message = Some("Imported profile JSON successfully".into());
                            imported_ok = true;
                        }
                        Err(e) => {
                            state.status_message = Some(format!("Invalid profile JSON: {e}"));
                        }
                    }
                }
            });
        });
    state.show_profile_json_modal = open && !imported_ok;
}

/// Zone settings while drawing a new zone or editing a saved one. A movable window rather than a
/// panel section, so it is reachable with the left panel scrolled or hidden.
fn draw_zone_window(ctx: &egui::Context, state: &mut AppState, p: &SwissPalette) {
    let window = |title: &str| {
        egui::Window::new(egui::RichText::new(title).size(11.5))
            .id(egui::Id::new("zone_window"))
            .default_pos(egui::pos2(290.0, 84.0))
            .collapsible(false)
            .resizable(false)
            .default_width(230.0)
    };
    if state.active_tool == MapTool::DrawZone {
        let mut open = true;
        window("NEW ZONE").open(&mut open).show(ctx, |ui| {
            zone_fields(
                ui,
                p,
                &mut state.draft_zone_name,
                &mut state.draft_zone_role,
                &mut state.draft_zone_delta,
            );
            let n = state.draft_zone_points.len();
            ui.horizontal(|ui| {
                if ui.add_enabled(n >= 3, egui::Button::new("Save Zone")).clicked() {
                    state.commit_draft_zone();
                }
                if ui.add_enabled(n > 0, egui::Button::new("Undo Point")).clicked() {
                    state.draft_zone_points.pop();
                }
                ui.label(egui::RichText::new(format!("{n} points")).size(9.8).color(p.ink_muted));
            });
        });
        if !open {
            state.set_tool(MapTool::Select);
        }
    } else if let Some(mut zone) = state.editing_zone.take() {
        let mut open = true;
        let mut save = false;
        window("EDIT ZONE").open(&mut open).show(ctx, |ui| {
            zone_fields(ui, p, &mut zone.name, &mut zone.role, &mut zone.score_delta);
            let named = !zone.name.trim().is_empty();
            save = ui.add_enabled(named, egui::Button::new("Save Zone")).clicked();
        });
        if save {
            state.save_zone(zone);
        } else if open {
            state.editing_zone = Some(zone);
        }
    }
}

fn zone_fields(
    ui: &mut egui::Ui,
    p: &SwissPalette,
    name: &mut String,
    role: &mut UserPolygonRole,
    delta: &mut f32,
) {
    ui.add(egui::TextEdit::singleline(name).desired_width(210.0));
    ui.horizontal(|ui| {
        for (r, label) in [
            (UserPolygonRole::PreferredBonus, "+Bonus"),
            (UserPolygonRole::AvoidExclude, "Avoid"),
            (UserPolygonRole::Bookmark, "Mark"),
        ] {
            if swiss_toggle_button(ui, p, label, *role == r).clicked() {
                *role = r;
            }
        }
        if *role == UserPolygonRole::PreferredBonus {
            ui.add(egui::DragValue::new(delta).range(1.0..=30.0).prefix("+").suffix(" pts"));
        }
    });
}

fn draw_pin_editor_modal(ctx: &egui::Context, state: &mut AppState, p: &SwissPalette) {
    if !state.show_pin_modal {
        return;
    }
    let mut open = state.show_pin_modal;
    let mut should_save = false;
    modal("ADD / EDIT LOCATION PIN & RATING", ctx)
        .open(&mut open)
        .default_width(360.0)
        .show(ctx, |ui| {
            if let Some(pin) = &mut state.editing_pin {
                ui.horizontal(|ui| {
                    ui.label("Title:");
                    ui.text_edit_singleline(&mut pin.title);
                });
                ui.horizontal(|ui| {
                    ui.label("Rating:");
                    let cur = pin.rating.unwrap_or(0);
                    for s in 1..=5u8 {
                        let lbl = if s <= cur { "★" } else { "☆" };
                        if ui.small_button(lbl).clicked() {
                            pin.rating = Some(s);
                        }
                    }
                });
                ui.label("Notes:");
                Frame::new()
                    .stroke(Stroke::new(1.0_f32, p.border))
                    .corner_radius(CornerRadius::same(2))
                    .inner_margin(Margin::same(2))
                    .show(ui, |ui| {
                        ui.add_sized(
                            egui::vec2(330.0, 80.0),
                            egui::TextEdit::multiline(&mut pin.notes),
                        );
                    });
                ui.horizontal(|ui| {
                    if ui.button("Save Pin to user.db").clicked() {
                        should_save = true;
                    }
                });
            }
        });

    if should_save
        && let Some(pin) = state.editing_pin.take()
    {
        if let Some(store) = &state.user_store {
            let _ = store.upsert_pin(&pin);
        }
        match state.user_pins.iter_mut().find(|x| x.id == pin.id) {
            Some(slot) => *slot = pin,
            None => state.user_pins.push(pin),
        }
        state.status_message = Some("Saved personal pin to user.db".into());
        open = false;
    }
    if !open {
        state.editing_pin = None;
    }
    state.show_pin_modal = open;
}
