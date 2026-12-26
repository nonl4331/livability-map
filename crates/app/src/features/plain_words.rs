//! The selected place described in sentences.

use super::{Feature, highlights};
use crate::state::AppState;
use crate::theme::{SwissPalette, section_header};
use eframe::egui;
use livability_engine::scoring::{InspectorRow, Place};

pub static FEATURE: Feature = Feature {
    id: "plain_words",
    name: "In plain words",
    about: "Says in the Inspector what helps and hurts a place, without numbers out of 100.",
    summary: Some(draw),
    ..Feature::NONE
};

fn draw(ui: &mut egui::Ui, state: &mut AppState, p: &SwissPalette, place: Place) {
    let Some(e) = state.explain(place) else { return };
    let rows: Vec<InspectorRow> = e.building_rows.into_iter().chain(e.context_rows).collect();
    let (good, bad) = highlights(&rows);
    if good.is_empty() && bad.is_empty() {
        return;
    }
    section_header(ui, p, "IN PLAIN WORDS", None);
    for (list, mark, colour) in [(good, "+", p.ok_green), (bad, "−", p.err_red)] {
        for line in list {
            ui.horizontal_top(|ui| {
                ui.label(egui::RichText::new(mark).size(11.0).strong().color(colour));
                ui.add(egui::Label::new(egui::RichText::new(line).size(10.0)).wrap());
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use livability_engine::freshness::FreshnessStatus;

    fn row(label: &str, score: f32, share: f32, lost: f32) -> InspectorRow {
        InspectorRow {
            label: label.into(),
            raw_display: "5 m".into(),
            score_100: score,
            scale_tag: "Suburb",
            provenance: String::new(),
            freshness: FreshnessStatus::Fresh,
            failed: false,
            share,
            points_lost: lost,
            plain: (label == "Quiet").then(|| "birds".into()),
        }
    }

    #[test]
    fn strongest_reasons_come_first_and_uncounted_rows_never() {
        let rows = [row("Quiet", 90.0, 0.3, 1.0), row("Park", 95.0, 0.1, 0.0), row("Rent", 10.0, 0.4, 20.0), row("Flood", 0.0, 0.0, 0.0)];
        let (good, bad) = highlights(&rows);
        assert_eq!(good, ["Quiet: birds", "Park: 5 m"]);
        assert_eq!(bad, ["Rent: 5 m"]);
    }
}
