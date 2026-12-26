use crate::features::Layer;
use crate::state::{AppState, LeftTab, MapTool};
use crate::theme::{
    SwissPalette, fit_label, rgb32, section_header, swiss_slider, swiss_toggle_button,
};
use crate::ui::map_overlays::{mode_color, zone_color};
use eframe::egui::{self, Color32, CornerRadius, Frame, Margin, Stroke};
use livability_engine::anchors::TravelMode;
use livability_engine::freshness::FreshnessStatus;
use livability_engine::metrics::{LimitHint, MetricSpec, Pillar};
use livability_engine::isochrone::travel_time_rgb;
use livability_engine::overlays::{ColorPalette, DIVERGING_HALF_SPAN, OverlayKind, SEQUENTIAL_RANGE, semantic_5band_rgb};
use livability_engine::routing::{ModeSet, TransitMode};
use livability_engine::tiles::MapTheme;
use livability_engine::scoring::{AggregationMode, FactorMetric, ProfileCompareMode, shade_to_mark};
use livability_engine::user_store::export_profile_json;

/// 272px left panel. `Scoring` decides what is a good place, `Map` how the map looks, and `Lines`
/// lists public transport; nothing on one tab belongs to another.
pub fn draw_left_panel(ctx: &egui::Context, state: &mut AppState, p: &SwissPalette) {
    if !state.left_panel_open {
        return;
    }

    egui::SidePanel::left("overlay_stack_panel")
        .exact_width(272.0)
        .resizable(false)
        .frame(
            Frame::new()
                .fill(p.bg_panel)
                .inner_margin(Margin::symmetric(8, 6))
                .stroke(Stroke::new(1.0_f32, p.border)),
        )
        .show(ctx, |ui| {
            draw_tabs(ui, state, p);
            // The legend stays pinned below, whichever tab is open.
            const LEGEND_HEIGHT: f32 = 56.0;
            match state.left_tab {
                LeftTab::Scoring => draw_scoring_tab(ui, state, p, LEGEND_HEIGHT),
                LeftTab::Map => scroll_body(ui, "map_tab", LEGEND_HEIGHT, |ui| draw_map_tab(ui, state, p)),
                LeftTab::Lines => super::lines::draw_lines_tab(ui, state, p, LEGEND_HEIGHT),
            }
            draw_legend(ui, state, p);
        });
}

fn draw_tabs(ui: &mut egui::Ui, state: &mut AppState, p: &SwissPalette) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        let width = ui.available_width() / 3.0;
        for (tab, label, hint) in [
            (LeftTab::Scoring, "Scoring", "What makes a place good: factors, commutes, limits"),
            (LeftTab::Map, "Map", "How the map looks: layers, colours, labels"),
            (LeftTab::Lines, "Lines", "Bus, tram and train lines"),
        ] {
            let on = state.left_tab == tab;
            let (fill, ink) = if on { (p.accent_bg, p.accent_fg) } else { (p.bg_inset, p.ink_primary) };
            let button = egui::Button::new(egui::RichText::new(label).size(11.0).strong().color(ink))
                .fill(fill)
                .stroke(Stroke::new(1.0_f32, if on { p.accent_bg } else { p.border }))
                .corner_radius(CornerRadius::ZERO);
            if ui.add_sized(egui::vec2(width, 22.0), button).on_hover_text(hint).clicked() {
                state.left_tab = tab;
            }
        }
    });
}

fn scroll_body(ui: &mut egui::Ui, id: &str, below: f32, body: impl FnOnce(&mut egui::Ui)) {
    egui::ScrollArea::vertical()
        .id_salt(id)
        .auto_shrink([false, false])
        .max_height(ui.available_height() - below)
        .show(ui, body);
}

fn draw_scoring_tab(ui: &mut egui::Ui, state: &mut AppState, p: &SwissPalette, below: f32) {
    let mut need_recompute = false;
    let mut need_reroute = false;
    // --- Profile Switcher & Compare Header ---
    section_header(ui, p, "SCORING PROFILE", Some("user.db"));
    ui.horizontal(|ui| {
        let dirty = state.profile_is_dirty(state.active_profile_idx);
        let star = if dirty { " *" } else { "" };
        let cur_name = format!("{}{star}", state.active_profile().name);
        egui::ComboBox::from_id_salt("profile_select")
            .selected_text(cur_name)
            .height(320.0)
            .width(124.0)
            .truncate()
            .show_ui(ui, |ui| {
                for idx in 0..state.profiles.len() {
                    let lbl = state.profiles[idx].name.clone();
                    if ui
                        .selectable_value(&mut state.active_profile_idx, idx, lbl)
                        .changed()
                    {
                        need_reroute = true;
                    }
                }
            });
        if ui
            .add_enabled(dirty, egui::Button::new("Save").small())
            .on_hover_text("Save changes to this profile")
            .clicked()
        {
            state.save_active_profile();
        }
        if ui.small_button("As…").on_hover_text("Save as a new profile").clicked() {
            state.save_as_name = match state.save_as_name {
                Some(_) => None,
                None => Some(format!("{} copy", state.active_profile().name)),
            };
        }
        if ui.small_button("JSON").on_hover_text("Export / Import .livability.json").clicked() {
            state.profile_json_buffer = export_profile_json(
                state.active_profile(),
                state.profile_export_anonymize,
            )
            .unwrap_or_default();
            state.show_profile_json_modal = true;
        }
    });
    if let Some(mut name) = state.save_as_name.take() {
        let mut keep_open = true;
        ui.horizontal(|ui| {
            let edit = ui.add(egui::TextEdit::singleline(&mut name).desired_width(148.0));
            let entered = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let ok = !name.trim().is_empty();
            if (ui.add_enabled(ok, egui::Button::new("Create").small()).clicked() || entered) && ok {
                state.save_profile_as(&name);
                keep_open = false;
            }
            if ui.small_button("Cancel").clicked() {
                keep_open = false;
            }
        });
        if keep_open {
            state.save_as_name = Some(name);
        }
    }
    let active_id = state.active_profile().id.clone();
    if !AppState::is_builtin_profile(&active_id)
        && confirm_button(ui, p, &mut state.confirm_delete, &active_id, "Delete this profile")
    {
        state.delete_active_profile();
    }

    // Profile Diff / Compromise selector
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Compare").size(10.0).color(p.ink_muted));
        egui::ComboBox::from_id_salt("compare_mode_combo")
            .selected_text(state.compare_mode.label())
            .width(if state.compare_mode == ProfileCompareMode::Single { 182.0 } else { 100.0 })
            .truncate()
            .show_ui(ui, |ui| {
                for m in [
                    ProfileCompareMode::Single,
                    ProfileCompareMode::CompromiseMin,
                    ProfileCompareMode::CompromiseGeometric,
                    ProfileCompareMode::DeltaAB,
                ] {
                    if ui.selectable_value(&mut state.compare_mode, m, m.label()).changed() {
                        need_recompute = true;
                    }
                }
            });
        if state.compare_mode != ProfileCompareMode::Single {
            let b_name = state.profiles[state.compare_profile_idx.min(state.profiles.len() - 1)]
                .name
                .clone();
            egui::ComboBox::from_id_salt("profile_b_combo")
                .selected_text(b_name)
                .width(ui.available_width() - 8.0)
                .truncate()
                .show_ui(ui, |ui| {
                    for idx in 0..state.profiles.len() {
                        let lbl = state.profiles[idx].name.clone();
                        if ui
                            .selectable_value(&mut state.compare_profile_idx, idx, lbl)
                            .changed()
                        {
                            need_recompute = true;
                        }
                    }
                });
        }
    });

    scroll_body(ui, "scoring_tab", below, |ui| {
        // --- Factor weights & dealbreakers ---
        section_header(ui, p, "FACTORS & DEALBREAKERS", Some("S = Solo"));
        {
            need_recompute |= draw_aggregation(ui, state, p);
            let metrics = state.metrics.clone();
            let mut remove = None;
            let prof = state.active_profile_mut();
            if ui
                .checkbox(&mut prof.exclude_flood_overlay, "Exclude Flood Overlays (Hard)")
                .changed()
            {
                need_recompute = true;
            }
            for i in 0..prof.factors.len() {
                let is_solo = prof.solo_factor == Some(i);
                let f = &mut prof.factors[i];
                ui.horizontal(|ui| {
                    if ui.checkbox(&mut f.enabled, "").changed() {
                        if is_solo {
                            prof.solo_factor = None;
                        }
                        need_recompute = true;
                    }
                    let dot_col = match f.freshness.severity() {
                        _ if f.freshness == FreshnessStatus::Estimate => p.ink_muted,
                        0 => p.ok_green,
                        1 => p.warn_amber,
                        _ => p.err_red,
                    };
                    let column = metrics.for_factor(f.metric);
                    let is_extra = matches!(f.metric, FactorMetric::Extra(_));
                    let missing = is_extra && column.is_none();
                    let about = match column {
                        Some(c) => format!("{}\n{}", c.spec.about, c.provenance()),
                        None if missing => "Its module is switched off or has no data, so it does not count.".into(),
                        None => f.freshness.label(),
                    };
                    ui.label(egui::RichText::new("●").size(8.5).color(if missing { p.border } else { dot_col }))
                        .on_hover_text(&about);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if is_extra && ui.small_button("×").on_hover_text("Take this factor off the list").clicked() {
                            remove = Some(i);
                        }
                        let solo = ui
                            .add_enabled_ui(f.enabled && !missing, |ui| swiss_toggle_button(ui, p, "S", is_solo))
                            .inner;
                        if solo.on_hover_text("Show only this factor on the map").clicked() {
                            prof.solo_factor = if is_solo { None } else { Some(i) };
                            need_recompute = true;
                        }
                        ui.label(
                            egui::RichText::new(format!("{:.0}%", f.weight * 100.0))
                                .size(9.5)
                                .monospace()
                                .color(p.ink_muted),
                        );
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            // The same name as in the Inspector.
                            let name = column.map_or(f.name.as_str(), |c| c.spec.name);
                            let name = egui::RichText::new(name).size(10.2);
                            fit_label(ui, if missing { name.color(p.ink_muted) } else { name }).on_hover_text(about);
                        });
                    });
                });
                if f.enabled {
                    ui.horizontal(|ui| {
                        ui.add_space(18.0);
                        if swiss_slider(ui, p, &mut f.weight, 0.0..=0.50, 112.0).changed() {
                            need_recompute = true;
                        }
                        let column = metrics.for_factor(f.metric);
                        let (unit, mut limits) = (f.scale(column).unit, f.limits(column));
                        let before = limits;
                        for (limit, sign) in [(&mut limits.0, "≥ "), (&mut limits.1, "≤ ")] {
                            if let Some(v) = limit {
                                let edit = egui::DragValue::new(v)
                                    .range(0.0..=99_999.0)
                                    .max_decimals(1)
                                    .prefix(sign)
                                    .suffix(format!(" {unit}"));
                                ui.add(edit).on_hover_text("Dealbreaker limit (drag or click to edit)");
                            }
                        }
                        // Built-in factors with one limit for suburbs and buildings alike, then whatever
                        // the measurement itself suggests.
                        let limit = match f.metric {
                            FactorMetric::QuietnessNoise => Some(LimitHint { start: 72.0, is_max: true }),
                            FactorMetric::SupermarketWalk => Some(LimitHint { start: 1200.0, is_max: true }),
                            _ => column.and_then(|c| c.spec.limit),
                        };
                        if let Some(l) = limit {
                            let slot = if l.is_max { &mut limits.1 } else { &mut limits.0 };
                            let (label, hint, next) = match slot {
                                Some(_) => ("×", "Remove the limit", None),
                                None => ("+ Limit", "Rule out places beyond a limit you set", Some(l.start)),
                            };
                            if ui.small_button(label).on_hover_text(hint).clicked() {
                                *slot = next;
                            }
                        }
                        if limits != before {
                            f.set_limits(column, limits);
                            need_recompute = true;
                        }
                    });
                }
            }
            if let Some(i) = remove {
                prof.factors.remove(i);
                prof.solo_factor = match prof.solo_factor {
                    Some(s) if s == i => None,
                    Some(s) if s > i => Some(s - 1),
                    s => s,
                };
                need_recompute = true;
            }
        }

        need_recompute |= draw_add_factor(ui, state, p);

        // --- Personal anchors ---
        section_header(ui, p, "PERSONAL ANCHORS", Some("Arrive 8-9 am"));
        let mut remove_anchor: Option<usize> = None;
        {
            let prof = state.active_profile_mut();
            for (idx, a) in prof.anchors.iter_mut().enumerate() {
                ui.horizontal(|ui| {
                    if ui.checkbox(&mut a.enabled, "").changed() {
                        need_reroute = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("×").on_hover_text("Remove anchor").clicked() {
                            remove_anchor = Some(idx);
                        }
                        egui::ComboBox::from_id_salt(format!("anc_mode_{idx}"))
                            .selected_text(a.mode.label())
                            .width(62.0)
                            .show_ui(ui, |ui| {
                                for m in TravelMode::all() {
                                    if ui.selectable_value(&mut a.mode, m, m.label()).changed() {
                                        need_reroute = true;
                                    }
                                }
                            });
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            fit_label(ui, egui::RichText::new(&a.name).size(10.4).strong());
                        });
                    });
                });
                ui.horizontal(|ui| {
                    ui.add_space(18.0);
                    ui.label(egui::RichText::new("Wt").size(9.5).color(p.ink_muted));
                    if swiss_slider(ui, p, &mut a.weight, 0.0..=0.50, 104.0).changed() {
                        need_recompute = true;
                    }
                    let mut max_m = a.max_minutes.unwrap_or(45.0);
                    if ui
                        .add(egui::DragValue::new(&mut max_m).range(10.0..=90.0).prefix("≤ ").suffix(" min"))
                        .changed()
                    {
                        a.max_minutes = Some(max_m);
                        need_recompute = true;
                    }
                });
            }
        }
        if let Some(idx) = remove_anchor {
            state.active_profile_mut().anchors.remove(idx);
            need_reroute = true;
        }
        ui.horizontal(|ui| {
            ui.add_sized(
                egui::vec2(138.0, 20.0),
                egui::TextEdit::singleline(&mut state.new_anchor_name)
                    .hint_text("Anchor label…"),
            );
            let placing = state.active_tool == MapTool::PlaceAnchor;
            if swiss_toggle_button(ui, p, if placing { "Click Map…" } else { "+ Place" }, placing)
                .clicked()
            {
                state.set_tool(if placing { MapTool::Select } else { MapTool::PlaceAnchor });
            }
        });

        // --- Landmark relations ---
        section_header(ui, p, "LANDMARK RELATIONS", Some("Bands"));
        let mut remove_rel: Option<usize> = None;
        {
            let prof = state.active_profile_mut();
            for (idx, rel) in prof.landmark_relations.iter_mut().enumerate() {
                ui.horizontal(|ui| {
                    if ui.checkbox(&mut rel.enabled, "").changed() {
                        need_recompute = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("×").clicked() {
                            remove_rel = Some(idx);
                        }
                        if ui
                            .checkbox(&mut rel.hard_dealbreaker, "Hard")
                            .on_hover_text("Enforce as hard dealbreaker")
                            .changed()
                        {
                            need_recompute = true;
                        }
                        ui.checkbox(&mut rel.show_on_map, "Map")
                            .on_hover_text("Draw this rule's rings on the map");
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            fit_label(ui, egui::RichText::new(&rel.label).size(10.0));
                        });
                    });
                });
            }
        }
        if let Some(idx) = remove_rel {
            state.active_profile_mut().landmark_relations.remove(idx);
            need_recompute = true;
        }
        if ui.small_button("+ Add Landmark Relation…").clicked() {
            state.show_add_landmark_rule = !state.show_add_landmark_rule;
        }
        if state.show_add_landmark_rule {
            Frame::new()
                .fill(p.bg_inset)
                .stroke(Stroke::new(1.0_f32, p.border))
                .inner_margin(Margin::same(4))
                .show(ui, |ui| {
                    let lm_name = state
                        .manifest
                        .landmarks
                        .get(state.new_lm_idx)
                        .map(|l| l.name.clone())
                        .unwrap_or_default();
                    egui::ComboBox::from_id_salt("new_lm_combo")
                        .selected_text(lm_name)
                        .width(225.0)
                        .show_ui(ui, |ui| {
                            for (i, lm) in state.manifest.landmarks.iter().enumerate() {
                                ui.selectable_value(&mut state.new_lm_idx, i, &lm.name);
                            }
                        });
                    let kinds = [
                        "Proximity (Closer is better)",
                        "Avoidance Buffer (Farther >4 km)",
                        "Sweet-Spot Band (2–8 km)",
                        "Bearing Sector (NE–E)",
                    ];
                    egui::ComboBox::from_id_salt("new_lm_kind_combo")
                        .selected_text(kinds[state.new_lm_kind_idx])
                        .width(225.0)
                        .show_ui(ui, |ui| {
                            for (i, k) in kinds.iter().enumerate() {
                                ui.selectable_value(&mut state.new_lm_kind_idx, i, *k);
                            }
                        });
                    if ui.small_button("Add Relation").clicked() {
                        state.add_landmark_relation();
                    }
                });
        }

        draw_zones(ui, state, p);
    });

    if need_reroute {
        state.recompute_routing_and_scores();
    } else if need_recompute {
        state.recompute_scores();
    }
}

/// Menu of measurements that the profile does not use yet. Returns true when one was added.
fn draw_add_factor(ui: &mut egui::Ui, state: &mut AppState, p: &SwissPalette) -> bool {
    let used: Vec<FactorMetric> = state.active_profile().factors.iter().map(|f| f.metric).collect();
    let free: Vec<&'static MetricSpec> =
        state.metrics.columns().iter().map(|c| c.spec).filter(|s| !used.contains(&s.metric())).collect();
    if free.is_empty() {
        return false;
    }
    let mut added = None;
    ui.menu_button(egui::RichText::new("+ Add a factor").size(10.5), |ui| {
        egui::ScrollArea::vertical().max_height(420.0).show(ui, |ui| {
            for pillar in Pillar::ALL {
                let mut list = free.iter().filter(|s| s.pillar == pillar).peekable();
                if list.peek().is_none() {
                    continue;
                }
                ui.label(egui::RichText::new(pillar.label()).size(9.5).strong().color(p.ink_muted));
                for spec in list {
                    if ui.button(spec.name).on_hover_text(format!("{}\n{}", spec.about, spec.source)).clicked() {
                        added = Some(*spec);
                        ui.close_menu();
                    }
                }
            }
        });
    });
    let Some(spec) = added else { return false };
    let freshness = state.freshness_of(spec.id);
    let mut factor = spec.factor();
    (factor.enabled, factor.freshness) = (true, freshness);
    state.active_profile_mut().factors.push(factor);
    true
}

/// What the map is shaded by: the score, travel time, or one measurement.
fn draw_shading_choice(ui: &mut egui::Ui, state: &mut AppState, p: &SwissPalette) {
    section_header(ui, p, "SHADE THE MAP BY", None);
    let by_time = state.overlays.shades_travel_time();
    let has_metrics = !state.metrics.columns().is_empty();
    let current = state.shaded_metric().map(|c| c.spec);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        let choices = [
            ("Livability", "Scores from the Scoring tab", !by_time && current.is_none()),
            ("Travel time", "Minutes to one of your anchors", by_time),
            ("One figure", "A single measurement, such as noise or rent", current.is_some()),
        ];
        let shown = if has_metrics { 3 } else { 2 };
        let width = ui.available_width() / shown as f32;
        for (i, (label, hint, on)) in choices.into_iter().take(shown).enumerate() {
            let (fill, ink) = if on { (p.accent_bg, p.accent_fg) } else { (p.bg_inset, p.ink_primary) };
            let button = egui::Button::new(egui::RichText::new(label).size(11.0).color(ink))
                .fill(fill)
                .stroke(Stroke::new(1.0_f32, if on { p.accent_bg } else { p.border }))
                .corner_radius(CornerRadius::ZERO);
            if ui.add_sized(egui::vec2(width, 21.0), button).on_hover_text(hint).clicked() && !on {
                state.overlays.metric = None;
                state.overlays.set_shade_travel_time(i == 1);
                if i == 2 {
                    let first = state.metrics.for_factor(FactorMetric::QuietnessNoise).or(state.metrics.columns().first().map(|c| &**c));
                    state.overlays.metric = first.map(|c| c.spec.id.to_owned());
                }
            }
        }
    });
    if by_time {
        draw_travel_settings(ui, state, p);
    } else if let Some(spec) = current {
        let mut chosen = spec.id;
        egui::ComboBox::from_id_salt("shade_metric")
            .selected_text(spec.name)
            .width(ui.available_width() - 8.0)
            .height(420.0)
            .truncate()
            .show_ui(ui, |ui| {
                for pillar in Pillar::ALL {
                    let list: Vec<_> = state.metrics.columns().iter().filter(|c| c.spec.pillar == pillar).collect();
                    if !list.is_empty() {
                        ui.label(egui::RichText::new(pillar.label()).size(9.5).strong().color(p.ink_muted));
                    }
                    for c in list {
                        ui.selectable_value(&mut chosen, c.spec.id, c.spec.name).on_hover_text(c.spec.about);
                    }
                }
            });
        if chosen != spec.id {
            state.overlays.metric = Some(chosen.to_owned());
        }
        ui.add(egui::Label::new(egui::RichText::new(spec.about).size(9.5).color(p.ink_muted)).wrap());
    }
}

/// Where to, how, and up to how long. Shown with the shading and in the Travel Time layer's row.
fn draw_travel_settings(ui: &mut egui::Ui, state: &mut AppState, p: &SwissPalette) {
    let muted = |t: &str| egui::RichText::new(t).size(10.0).color(p.ink_muted);
    let Some(current) = state.travel_anchor() else {
        ui.label(muted("Add an anchor on the Scoring tab to travel to."));
        return;
    };
    let anchors: Vec<(String, String)> =
        state.active_profile().anchors.iter().map(|a| (a.id.clone(), a.name.clone())).collect();
    let view = &mut state.overlays.travel;
    ui.horizontal(|ui| {
        ui.add_sized(egui::vec2(48.0, 16.0), egui::Label::new(muted("To")).halign(egui::Align::Min));
        egui::ComboBox::from_id_salt(ui.id().with("travel_to"))
            .selected_text(&anchors[current].1)
            .width(ui.available_width() - 8.0)
            .truncate()
            .show_ui(ui, |ui| {
                for (i, (id, name)) in anchors.iter().enumerate() {
                    if ui.selectable_label(i == current, name).clicked() {
                        view.anchor_id = Some(id.clone());
                    }
                }
            });
    });
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 3.0;
        ui.add_sized(egui::vec2(48.0, 16.0), egui::Label::new(muted("By")).halign(egui::Align::Min));
        for mode in TravelMode::all() {
            if swiss_toggle_button(ui, p, mode.label(), view.by == mode).clicked() {
                view.by = mode;
            }
        }
    });
    if view.by == TravelMode::Transit {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 3.0;
            ui.add_sized(egui::vec2(48.0, 16.0), egui::Label::new(muted("Using")).halign(egui::Align::Min));
            for (on, mode) in [
                (&mut view.using.train, TransitMode::Train),
                (&mut view.using.tram, TransitMode::Tram),
                (&mut view.using.bus, TransitMode::Bus),
            ] {
                let button = swiss_toggle_button(ui, p, mode.label(), *on);
                if button.on_hover_text(format!("{} on or off", mode.label())).clicked() {
                    *on = !*on;
                }
            }
            if view.using == (ModeSet { train: false, tram: false, bus: false }) {
                ui.label(muted("walking only"));
            }
        });
    }
    let shown = format!("{:.0} min", view.limit_min);
    slider_row(ui, p, "Up to", &mut view.limit_min, 15.0..=120.0, &shown);
    view.limit_min = (view.limit_min / 5.0).round() * 5.0;
}

fn draw_map_tab(ui: &mut egui::Ui, state: &mut AppState, p: &SwissPalette) {
    draw_shading_choice(ui, state, p);
    draw_colour_settings(ui, state, p);

    section_header(ui, p, "LAYERS", Some("Top to bottom"));
    let mut move_up_idx: Option<usize> = None;
    let mut move_down_idx: Option<usize> = None;
    let layer_count = state.overlays.layers.len();

    for idx in 0..layer_count {
        let kind = state.overlays.layers[idx].kind.clone();

        ui.horizontal(|ui| {
            let layer = &mut state.overlays.layers[idx];
            ui.checkbox(&mut layer.visible, "");
            draw_layer_swatch(ui, &kind, p);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(idx + 1 < layer_count, egui::Button::new("↓").small())
                    .on_hover_text("Move below the next layer")
                    .clicked()
                {
                    move_down_idx = Some(idx);
                }
                if ui
                    .add_enabled(idx > 0, egui::Button::new("↑").small())
                    .on_hover_text("Move above the previous layer")
                    .clicked()
                {
                    move_up_idx = Some(idx);
                }
                let exp_lbl = if layer.expanded { "▾" } else { "▸" };
                if ui.small_button(exp_lbl).on_hover_text("Layer settings").clicked() {
                    layer.expanded = !layer.expanded;
                }
                ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    fit_label(ui, egui::RichText::new(&layer.name).size(10.8).strong());
                    fit_label(ui, egui::RichText::new(&layer.subtitle).size(9.2).color(p.ink_muted));
                });
            });
        });

        if state.overlays.layers[idx].expanded {
            Frame::new()
                .fill(p.bg_inset)
                .stroke(Stroke::new(1.0_f32, p.border))
                .inner_margin(Margin::same(5))
                .corner_radius(CornerRadius::same(2))
                .show(ui, |ui| {
                    let op = &mut state.overlays.layers[idx].opacity;
                    let shown = format!("{:.0}%", *op * 100.0);
                    slider_row(ui, p, "Opacity", op, 0.15..=1.0, &shown);
                    if kind == OverlayKind::TransitIsochrone && !state.overlays.shades_travel_time() {
                        draw_travel_settings(ui, state, p);
                    }
                });
        }
    }

    let extra: Vec<(&'static str, &'static Layer)> =
        state.features.active().filter_map(|f| Some((f.id, f.layer.as_ref()?))).collect();
    if !extra.is_empty() {
        section_header(ui, p, "EXTRA LAYERS", None);
        for (id, layer) in extra {
            let mut on = state.features.layers_on.contains(id);
            if ui.checkbox(&mut on, egui::RichText::new(layer.label).size(10.8)).changed() {
                if on {
                    state.features.layers_on.insert(id.to_owned());
                } else {
                    state.features.layers_on.remove(id);
                }
            }
            for (colour, meaning) in layer.key.iter().filter(|_| on) {
                ui.horizontal(|ui| {
                    ui.add_space(22.0);
                    let (mark, _) = ui.allocate_exact_size(egui::vec2(16.0, 3.0), egui::Sense::hover());
                    ui.painter().rect_filled(mark, CornerRadius::ZERO, *colour);
                    ui.label(egui::RichText::new(*meaning).size(9.8).color(p.ink_muted));
                });
            }
        }
    }

    if let Some(i) = move_up_idx {
        state.overlays.move_up(i);
    }
    if let Some(i) = move_down_idx {
        state.overlays.move_down(i);
    }

    draw_pins(ui, state, p);
}

fn slider_row(
    ui: &mut egui::Ui,
    p: &SwissPalette,
    label: &str,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    shown: &str,
) {
    ui.horizontal(|ui| {
        ui.add_sized(
            egui::vec2(48.0, 16.0),
            egui::Label::new(egui::RichText::new(label).size(10.0).color(p.ink_muted)).halign(egui::Align::Min),
        );
        swiss_slider(ui, p, value, range, 126.0);
        ui.label(egui::RichText::new(shown).size(9.5).monospace());
    });
}

/// How the scores and the base map are drawn. None of this changes a score.
fn draw_colour_settings(ui: &mut egui::Ui, state: &mut AppState, p: &SwissPalette) {
    section_header(ui, p, "COLOURS & LABELS", None);
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Palette").size(10.0).color(p.ink_muted));
        egui::ComboBox::from_id_salt("palette_combo")
            .selected_text(state.overlays.palette.label())
            .width(ui.available_width() - 8.0)
            .truncate()
            .show_ui(ui, |ui| {
                for pal in ColorPalette::all() {
                    ui.selectable_value(&mut state.overlays.palette, pal, pal.label());
                }
            });
    });
    let shown = format!("{:.0}", state.overlays.pass_bar);
    slider_row(ui, p, "Pass bar", &mut state.overlays.pass_bar, 40.0..=90.0, &shown);
    ui.horizontal(|ui| {
        ui.checkbox(&mut state.overlays.show_polygon_outlines, "1px Borders");
        ui.checkbox(&mut state.overlays.show_suburb_labels, "Labels");
    });
}

/// How factor scores combine into one. Returns true when scores must be recomputed.
fn draw_aggregation(ui: &mut egui::Ui, state: &mut AppState, p: &SwissPalette) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 3.0;
        ui.label(egui::RichText::new("Average").size(10.0).color(p.ink_muted));
        let now = state.active_profile().aggregation;
        for (mode, label, hint) in [
            (AggregationMode::PowerMean { p: 0.0 }, "Strict", "Geometric mean: one bad factor drags the whole score down"),
            (
                AggregationMode::MazziottaPareto,
                "Balanced",
                "Mazziotta-Pareto: the plain average, less a penalty for being uneven",
            ),
            (AggregationMode::ArithmeticMean, "Plain", "Arithmetic mean: good factors can make up for bad ones"),
        ] {
            let on = std::mem::discriminant(&now) == std::mem::discriminant(&mode);
            if swiss_toggle_button(ui, p, label, on).on_hover_text(hint).clicked() && !on {
                state.active_profile_mut().aggregation = mode;
                changed = true;
            }
        }
    });
    changed
}

/// What was clicked on a saved pin's or zone's row.
enum RowAction {
    Show,
    Edit,
    Delete,
}

fn saved_row(
    ui: &mut egui::Ui,
    state: &mut AppState,
    p: &SwissPalette,
    mark: egui::RichText,
    id: &str,
    name: &str,
    hint: &str,
) -> Option<RowAction> {
    let mut action = None;
    ui.horizontal(|ui| {
        ui.label(mark).on_hover_text(hint);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if confirm_button(ui, p, &mut state.confirm_delete, id, "×") {
                action = Some(RowAction::Delete);
            }
            if ui.small_button("Edit").clicked() {
                action = Some(RowAction::Edit);
            }
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                let text = egui::RichText::new(name).size(10.2);
                let button = ui.add(egui::Button::new(text).frame(false).truncate());
                if button.on_hover_text("Show on map").clicked() {
                    action = Some(RowAction::Show);
                }
            });
        });
    });
    action
}

fn draw_pins(ui: &mut egui::Ui, state: &mut AppState, p: &SwissPalette) {
    if state.user_pins.is_empty() {
        return;
    }
    section_header(ui, p, "PINS", Some(&format!("{} saved", state.user_pins.len())));
    for pin in state.user_pins.clone() {
        let mark = egui::RichText::new("●").size(9.0).color(Color32::from_rgb(0xEA, 0x58, 0x0C));
        match saved_row(ui, state, p, mark, &pin.id, &pin.title, "Pin") {
            Some(RowAction::Show) => state.fly_to(pin.coord, 15.8, true),
            Some(RowAction::Edit) => {
                state.editing_pin = Some(pin);
                state.show_pin_modal = true;
            }
            Some(RowAction::Delete) => state.delete_pin(&pin.id),
            None => {}
        }
    }
}

/// Zones sit with scoring because they add to, or rule out, the places inside them.
fn draw_zones(ui: &mut egui::Ui, state: &mut AppState, p: &SwissPalette) {
    if state.user_polygons.is_empty() {
        return;
    }
    section_header(ui, p, "ZONES", Some(&format!("{} saved", state.user_polygons.len())));
    for zone in state.user_polygons.clone() {
        let mark = egui::RichText::new("▢").size(10.0).color(zone_color(zone.role, p));
        match saved_row(ui, state, p, mark, &zone.id, &zone.name, zone.role.label()) {
            Some(RowAction::Show) => {
                state.fly_to(livability_engine::geo::polygon_centroid(&zone.polygon), 14.0, false);
            }
            Some(RowAction::Edit) => state.editing_zone = Some(zone),
            Some(RowAction::Delete) => state.delete_zone(&zone.id),
            None => {}
        }
    }
}

/// Delete button that needs a second click. `pending` holds the id waiting for confirmation.
fn confirm_button(
    ui: &mut egui::Ui,
    p: &SwissPalette,
    pending: &mut Option<String>,
    id: &str,
    label: &str,
) -> bool {
    let armed = pending.as_deref() == Some(id);
    let text = if armed {
        egui::RichText::new("Confirm delete").color(p.err_red)
    } else {
        egui::RichText::new(label)
    };
    let resp = ui.small_button(text);
    if resp.clicked() {
        *pending = (!armed).then(|| id.to_owned());
        return armed;
    }
    if armed && resp.clicked_elsewhere() {
        *pending = None;
    }
    false
}

/// Legend pinned to the panel bottom; always describes the ramp currently on the map.
fn draw_legend(ui: &mut egui::Ui, state: &AppState, p: &SwissPalette) {
    ui.add_space(4.0);
    let (sep, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 2.0), egui::Sense::hover());
    ui.painter().hline(sep.x_range(), sep.center().y, Stroke::new(1.0_f32, p.border));

    let travel = state.overlays.shades_travel_time();
    let audit = !travel && state.overlays.is_visible(&OverlayKind::FreshnessDiagnostic);
    let pass = state.overlays.pass_bar;
    let palette = state.overlays.palette;
    let (lo, hi) = SEQUENTIAL_RANGE;
    let metric_title: String;
    let (title, steps, ticks): (&str, Vec<Color32>, Vec<String>) = if travel {
        let limit = state.overlays.travel.limit_min;
        let dark = state.theme == MapTheme::Dark;
        (
            match state.overlays.travel.by {
                TravelMode::Transit => "MINUTES, ARRIVING 8-9 AM",
                TravelMode::Drive => "MINUTES, WITHOUT TRAFFIC",
                _ => "MINUTES, DOOR TO DOOR",
            },
            (0..48).map(|i| rgb32(travel_time_rgb(limit * (i as f32 + 0.5) / 48.0, limit, dark))).collect(),
            vec!["0".into(), format!("{:.0}", limit / 2.0), format!("{limit:.0} min")],
        )
    } else if audit {
        // Same stops as `freshness_ramp` in poly_overlay.wgsl at severity 0, 1, 2 and 3.
        (
            "DATA FRESHNESS",
            [(23, 163, 74), (164, 173, 30), (230, 132, 18), (219, 38, 38)]
                .map(|(r, g, b)| Color32::from_rgb(r, g, b))
                .to_vec(),
            ["FRESH", "AGING", "STALE", "EXPIRED"].map(String::from).to_vec(),
        )
    } else if let Some(c) = state.shaded_metric() {
        // The value at each point of the ramp; bands have no single one, so they get words.
        let at = |shade: f32| match c.spec.curve.value_at(shade_to_mark(shade)) {
            Some(v) => c.spec.show(v),
            None if shade < 0.45 => "worse".into(),
            None if shade < 0.75 => String::new(),
            None => "better".into(),
        };
        metric_title = c.spec.name.to_uppercase();
        let steps = if palette == ColorPalette::Semantic5Band {
            [0.35, 0.56, 0.68, 0.78, 0.90].map(|v| rgb32(semantic_5band_rgb(v))).to_vec()
        } else {
            (0..10).map(|i| state.overlays.palette.rgb(lo + (hi - lo) * (i as f32 + 0.5) / 10.0, pass / 100.0)).map(rgb32).collect()
        };
        let ticks = if palette == ColorPalette::Semantic5Band {
            // Where the five bands meet.
            [0.50, 0.64, 0.74, 0.84].map(at).to_vec()
        } else {
            [lo, (lo + hi) / 2.0, hi].map(at).to_vec()
        };
        (&metric_title, steps, ticks)
    } else if state.is_diff() {
        (
            "PROFILE DIFF (A − B)",
            (0..10).map(|i| state.score_color(0.3 + 0.4 * (i as f32 + 0.5) / 10.0)).collect(),
            vec!["B +20".into(), "equal".into(), "A +20".into()],
        )
    } else {
        match palette {
            ColorPalette::Semantic5Band => (
                "LIVABILITY SCALE",
                [0.35, 0.56, 0.68, 0.78, 0.90].map(|v| rgb32(semantic_5band_rgb(v))).to_vec(),
                ["<50", "50–64", "64–74", "74–84", "84+"].map(String::from).to_vec(),
            ),
            ColorPalette::DivergingPassFail => (
                "SCORE VS PASS BAR",
                (0..10)
                    .map(|i| state.score_color(pass / 100.0 + DIVERGING_HALF_SPAN * ((i as f32 + 0.5) / 5.0 - 1.0)))
                    .collect(),
                vec![
                    format!("≤{:.0}", pass - DIVERGING_HALF_SPAN * 100.0),
                    format!("pass {pass:.0}"),
                    format!("≥{:.0}", (pass + DIVERGING_HALF_SPAN * 100.0).min(100.0)),
                ],
            ),
            ColorPalette::SingleHueCobalt | ColorPalette::Viridis => (
                "LIVABILITY SCALE",
                (0..10).map(|i| state.score_color(lo + (hi - lo) * (i as f32 + 0.5) / 10.0)).collect(),
                vec!["≤30".into(), "60".into(), "≥90".into()],
            ),
        }
    };

    ui.horizontal(|ui| {
        ui.label(egui::RichText::new(title).size(9.5).strong().color(p.ink_muted));
        if !state.is_diff() && !audit && !travel && state.metric_fill.is_none() {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(egui::RichText::new("/// = Dealbreaker").size(9.0).monospace().color(p.ink_muted));
            });
        }
    });
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 24.0), egui::Sense::hover());
    let bar = rect.with_max_y(rect.min.y + 9.0);
    let w = bar.width() / steps.len() as f32;
    for (i, col) in steps.iter().enumerate() {
        let cell = egui::Rect::from_min_size(bar.min + egui::vec2(w * i as f32, 0.0), egui::vec2(w, 9.0));
        ui.painter().rect_filled(cell, CornerRadius::ZERO, *col);
    }
    ui.painter().rect_stroke(bar, CornerRadius::ZERO, Stroke::new(1.0_f32, p.border_strong), egui::StrokeKind::Inside);
    let banded = ticks.len() == steps.len();
    let at_edges = ticks.len() + 1 == steps.len();
    let n = ticks.len();
    for (i, t) in ticks.iter().enumerate() {
        let (x, align) = if banded {
            (bar.min.x + w * (i as f32 + 0.5), egui::Align2::CENTER_TOP)
        } else if at_edges {
            (bar.min.x + w * (i as f32 + 1.0), egui::Align2::CENTER_TOP)
        } else if i == 0 {
            (bar.min.x, egui::Align2::LEFT_TOP)
        } else if i + 1 == n {
            (bar.max.x, egui::Align2::RIGHT_TOP)
        } else {
            (bar.center().x, egui::Align2::CENTER_TOP)
        };
        ui.painter().text(
            egui::pos2(x, bar.max.y + 2.0),
            align,
            t,
            egui::FontId::monospace(8.8),
            p.ink_muted,
        );
    }
}

fn draw_layer_swatch(ui: &mut egui::Ui, kind: &OverlayKind, p: &SwissPalette) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(14.0, 14.0), egui::Sense::hover());
    let painter = ui.painter();
    match kind {
        OverlayKind::LivabilityFill => {
            let half = rect.width() * 0.5;
            painter.rect_filled(
                egui::Rect::from_min_size(rect.min, egui::vec2(half, rect.height())),
                CornerRadius::ZERO,
                Color32::from_rgb(0xEA, 0xB3, 0x08),
            );
            painter.rect_filled(
                egui::Rect::from_min_size(rect.min + egui::vec2(half, 0.0), egui::vec2(half, rect.height())),
                CornerRadius::ZERO,
                Color32::from_rgb(0x16, 0xA3, 0x4A),
            );
            painter.rect_stroke(rect, CornerRadius::ZERO, Stroke::new(1.0_f32, p.ink_primary), egui::StrokeKind::Inside);
        }
        OverlayKind::TransitIsochrone => {
            painter.circle_stroke(rect.center(), 5.5, Stroke::new(1.5_f32, Color32::from_rgb(0x0F, 0x76, 0x6E)));
            painter.circle_stroke(rect.center(), 2.5, Stroke::new(1.0_f32, Color32::from_rgb(0x0F, 0x76, 0x6E)));
        }
        OverlayKind::Supermarkets => {
            painter.rect_filled(rect.shrink(3.0), CornerRadius::ZERO, Color32::from_rgb(200, 16, 46));
        }
        OverlayKind::LandmarkDistanceBand => {
            painter.circle_stroke(rect.center(), 5.5, Stroke::new(1.2_f32, p.cobalt));
        }
        OverlayKind::NoiseCorridor => {
            painter.line_segment(
                [rect.left_bottom() + egui::vec2(2.0, -2.0), rect.right_top() + egui::vec2(-2.0, 2.0)],
                Stroke::new(2.2_f32, Color32::from_rgb(0xDC, 0x26, 0x26)),
            );
        }
        OverlayKind::FloodOverlay => {
            painter.rect_stroke(rect, CornerRadius::ZERO, Stroke::new(1.0_f32, p.ink_primary), egui::StrokeKind::Inside);
            painter.line_segment([rect.left_center(), rect.center_top()], Stroke::new(1.0_f32, p.ink_primary));
            painter.line_segment([rect.left_bottom(), rect.right_top()], Stroke::new(1.0_f32, p.ink_primary));
            painter.line_segment([rect.center_bottom(), rect.right_center()], Stroke::new(1.0_f32, p.ink_primary));
        }
        OverlayKind::TransitNetwork => {
            painter.line_segment([rect.left_center(), rect.right_center()], Stroke::new(1.8_f32, p.cobalt));
            painter.circle_filled(rect.center(), 2.4, p.ink_primary);
        }
        OverlayKind::BusNetwork => {
            painter.line_segment([rect.left_center(), rect.right_center()], Stroke::new(1.8_f32, mode_color(TransitMode::Bus)));
        }
        OverlayKind::UserAnnotations => {
            painter.circle_filled(rect.center(), 4.2, Color32::from_rgb(0xEA, 0x58, 0x0C));
        }
        OverlayKind::FreshnessDiagnostic => {
            painter.rect_filled(rect, CornerRadius::same(1), p.warn_amber);
        }
        OverlayKind::CustomGeoJson { .. } => {
            painter.rect_stroke(rect, CornerRadius::ZERO, Stroke::new(1.5_f32, p.cobalt), egui::StrokeKind::Inside);
        }
    }
}
