use crate::state::AppState;
use crate::theme::{SwissPalette, fit_label, section_header, swiss_toggle_button};
use crate::ui::map_overlays::mode_color;
use eframe::egui::{self, CornerRadius};
use livability_engine::routing::TransitMode;

const ROW_HEIGHT: f32 = 32.0;

/// Every line of one mode, searchable; clicking one draws it on the map.
pub fn draw_lines_tab(ui: &mut egui::Ui, state: &mut AppState, p: &SwissPalette, below: f32) {
    let source = if state.transit.has_timetable() { "PTV timetable" } else { "Simplified" };
    section_header(ui, p, "PUBLIC TRANSPORT LINES", Some(source));
    ui.horizontal(|ui| {
        for (mode, label) in
            [(TransitMode::Bus, "Bus"), (TransitMode::Tram, "Tram"), (TransitMode::Train, "Train")]
        {
            let n = state.transit.lines.iter().filter(|l| l.mode == mode).count();
            if swiss_toggle_button(ui, p, &format!("{label} {n}"), state.line_mode == mode).clicked() {
                state.line_mode = mode;
            }
        }
        if state.shown_line.is_some() && ui.small_button("Hide line").clicked() {
            state.shown_line = None;
        }
    });
    ui.add(
        egui::TextEdit::singleline(&mut state.line_filter)
            .hint_text("Number, suburb or street…")
            .desired_width(f32::INFINITY),
    );
    let words: Vec<String> = state.line_filter.to_lowercase().split_whitespace().map(String::from).collect();
    let rows: Vec<usize> = state
        .transit
        .lines
        .iter()
        .enumerate()
        .filter(|(_, l)| {
            let text = format!("{} {}", l.label(), l.description).to_lowercase();
            l.mode == state.line_mode && words.iter().all(|w| text.contains(w))
        })
        .map(|(i, _)| i)
        .collect();
    if rows.is_empty() {
        let text = if state.line_mode == TransitMode::Bus && !state.transit.has_timetable() {
            "Buses come with the PTV timetable. Open the Data Manager and choose Sync Online to download it."
        } else {
            "No line matches."
        };
        ui.label(egui::RichText::new(text).size(10.0).color(p.ink_muted));
    }
    let mut clicked = None;
    egui::ScrollArea::vertical()
        .id_salt(("lines_tab", state.line_mode.label()))
        .auto_shrink([false, false])
        .max_height(ui.available_height() - below)
        .show_rows(ui, ROW_HEIGHT, rows.len(), |ui, range| {
            for &i in &rows[range] {
                if line_row(ui, state, p, i, None) {
                    clicked = Some(i);
                }
            }
        });
    if let Some(i) = clicked {
        state.toggle_line(i, true);
    }
}

/// Two-line entry: number and where it runs, then how often, and `walk` if given. True if clicked.
fn line_row(ui: &mut egui::Ui, state: &AppState, p: &SwissPalette, line: usize, walk: Option<String>) -> bool {
    let l = &state.transit.lines[line];
    let shown = state.shown_line == Some(line);
    let (rect, resp) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), ROW_HEIGHT), egui::Sense::click());
    if shown || resp.hovered() {
        ui.painter().rect_filled(rect, CornerRadius::ZERO, if shown { p.bar_track } else { p.bg_inset });
    }
    let mark = egui::Rect::from_min_size(rect.min + egui::vec2(0.0, 3.0), egui::vec2(3.0, ROW_HEIGHT - 6.0));
    ui.painter().rect_filled(mark, CornerRadius::ZERO, mode_color(l.mode));
    let text = rect.with_min_x(rect.min.x + 8.0).with_max_x(rect.max.x - 4.0);
    ui.scope_builder(egui::UiBuilder::new().max_rect(text), |ui| {
        ui.spacing_mut().item_spacing = egui::vec2(5.0, 0.0);
        ui.spacing_mut().interact_size.y = 14.0;
        ui.style_mut().interaction.selectable_labels = false;
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(&l.short).size(10.8).strong().color(p.ink_primary));
            fit_label(ui, egui::RichText::new(&l.description).size(10.2).color(p.ink_primary));
        });
        let mut detail = l.frequency_text();
        if let Some(walk) = walk {
            detail = format!("{walk} · {detail}");
        }
        fit_label(ui, egui::RichText::new(detail).size(9.2).color(p.ink_muted));
    });
    let resp = resp.on_hover_text(format!(
        "{} {}\n{}\nClick to {} the map",
        l.label(),
        l.description,
        l.frequency_text(),
        if shown { "remove it from" } else { "show it on" }
    ));
    resp.clicked()
}

/// Inspector section: `found` is `(line, stop, metres)`, with walks shown for a single building.
pub fn draw_lines_nearby(
    ui: &mut egui::Ui,
    state: &mut AppState,
    p: &SwissPalette,
    found: &[(usize, usize, f32)],
    walks: bool,
) {
    let mut clicked = None;
    for (mode, title) in
        [(TransitMode::Bus, "BUS LINES"), (TransitMode::Tram, "TRAM LINES"), (TransitMode::Train, "TRAIN LINES")]
    {
        let mut of_mode: Vec<_> = found.iter().filter(|f| state.transit.lines[f.0].mode == mode).collect();
        if of_mode.is_empty() && (mode != TransitMode::Bus || !state.transit.has_timetable()) {
            continue;
        }
        if !walks {
            of_mode.sort_by_key(|f| f.0);
        }
        let place = if walks { "within 600 m" } else { "in this suburb" };
        section_header(ui, p, title, Some(&format!("{} {place}", of_mode.len())));
        if of_mode.is_empty() {
            ui.label(egui::RichText::new("None.").size(10.0).color(p.ink_muted));
        }
        // Long lists start folded so the figures below stay in reach.
        const FOLDED: usize = 5;
        let id = egui::Id::new(("all_lines", title));
        let mut all = ui.data(|d| d.get_temp(id).unwrap_or(false));
        let count = if all { of_mode.len() } else { of_mode.len().min(FOLDED) };
        for &&(line, _, m) in &of_mode[..count] {
            if line_row(ui, state, p, line, walks.then(|| format!("{m:.0} m"))) {
                clicked = Some(line);
            }
        }
        if of_mode.len() > FOLDED {
            let label = if all { "Show fewer".into() } else { format!("Show all {}", of_mode.len()) };
            if ui.small_button(label).clicked() {
                all = !all;
                ui.data_mut(|d| d.insert_temp(id, all));
            }
        }
    }
    if let Some(line) = clicked {
        state.toggle_line(line, false);
    }
}
