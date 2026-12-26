//! Tools menu, feature windows, and the window where modules and features are switched on and off.

use crate::features::{FEATURES, FeatureState};
use crate::state::AppState;
use crate::theme::{SwissPalette, section_header};
use crate::ui::modals::modal;
use eframe::egui;
use livability_modules::MODULES;

pub fn draw_tools_menu(ui: &mut egui::Ui, state: &mut AppState) {
    let title = egui::RichText::new("Tools").size(10.5);
    ui.menu_button(title, |ui| {
        ui.set_min_width(190.0);
        for (id, label) in state.features.active().filter_map(|f| Some((f.id, f.window?.0))) {
            if ui.button(format!("{label}…")).clicked() {
                state.features.open = Some(id);
                ui.close_menu();
            }
        }
        ui.separator();
        if ui.button("Features & modules…").clicked() {
            state.features.show_manager = true;
            ui.close_menu();
        }
    });
}

pub fn draw_windows(ctx: &egui::Context, state: &mut AppState, p: &SwissPalette) {
    let current = state.features.open.and_then(|id| state.features.active().find(|f| f.id == id));
    if let Some((title, draw)) = current.and_then(|f| f.window) {
        let mut open = true;
        modal(title, ctx).default_width(640.0).open(&mut open).show(ctx, |ui| draw(ui, state, p));
        if !open {
            state.features.open = None;
        }
    }
    draw_manager(ctx, state, p);
}

fn draw_manager(ctx: &egui::Context, state: &mut AppState, p: &SwissPalette) {
    if !state.features.show_manager {
        return;
    }
    let mut open = true;
    let mut change: Option<(Vec<&'static str>, bool)> = None;
    modal("FEATURES & MODULES", ctx).default_width(560.0).open(&mut open).show(ctx, |ui| {
        let small = |t: &str| egui::RichText::new(t).size(9.8).color(p.ink_muted);
        ui.label(small(
            "Untick what you do not want. It disappears at once and comes back when ticked again.",
        ));
        egui::ScrollArea::vertical().max_height((ctx.screen_rect().height() - 180.0).min(520.0)).show(ui, |ui| {
            let mut row = |ui: &mut egui::Ui, id: &'static str, name: &str, about: &str, note: String, features: &FeatureState| {
                let mut on = features.is_on(id);
                ui.horizontal(|ui| {
                    if ui.checkbox(&mut on, egui::RichText::new(name).size(11.0).strong()).changed() {
                        change = Some((vec![id], on));
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| ui.label(small(&note)));
                });
                ui.horizontal_top(|ui| {
                    ui.add_space(20.0);
                    ui.add(egui::Label::new(small(about)).wrap());
                });
                ui.add_space(4.0);
            };
            ui.spacing_mut().item_spacing.y = 1.0;
            section_header(ui, p, "FEATURES", Some(&format!("{}", FEATURES.len())));
            for f in FEATURES {
                row(ui, f.id, f.name, f.about, String::new(), &state.features);
            }
            section_header(ui, p, "MEASUREMENTS", Some(&format!("{} modules", MODULES.len())));
            for m in MODULES {
                let have = m.metrics.iter().filter(|s| state.metrics_loaded().get(s.id).is_some()).count();
                let note = match have {
                    0 => "no data yet: sync in Data Manager".into(),
                    n if n < m.metrics.len() => format!("{n} of {} figures", m.metrics.len()),
                    _ => String::new(),
                };
                row(ui, m.id, m.name, m.about, note, &state.features);
            }
        });
        ui.horizontal(|ui| {
            let all = || FEATURES.iter().map(|f| f.id).chain(MODULES.iter().map(|m| m.id)).collect();
            if ui.button("Everything on").clicked() {
                change = Some((all(), true));
            }
            if ui.button("Everything off").on_hover_text("Back to the plain map and the built-in factors").clicked() {
                change = Some((all(), false));
            }
        });
    });
    state.features.show_manager = open;
    if let Some((ids, on)) = change {
        state.set_enabled(&ids, on);
    }
}
