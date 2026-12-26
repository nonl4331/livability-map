//! How much of a score rests on real, local data.

use super::Feature;
use crate::state::AppState;
use crate::theme::{SwissPalette, section_header};
use eframe::egui::{self, CornerRadius, Stroke};
use livability_engine::scoring::{FactorMetric, Place, ScoreInputs, ScoringProfile};

pub static FEATURE: Feature = Feature {
    id: "confidence",
    name: "How sure is this?",
    about: "Shows how much of a score comes from data about the address, about the suburb, from built-in guesses, or is missing.",
    summary: Some(draw),
    ..Feature::NONE
};

/// Shares of the factors' weight, adding up to 1.
#[derive(Debug, Default, PartialEq)]
pub struct Basis {
    pub address: f32,
    pub suburb: f32,
    pub guess: f32,
    pub missing: f32,
}

pub fn basis(inputs: &ScoreInputs, profile: &ScoringProfile, place: Place) -> Basis {
    let mut b = Basis::default();
    for f in profile.factors.iter().filter(|f| f.enabled && f.weight > 0.0) {
        let column = inputs.metrics.for_factor(f.metric);
        let known = inputs.factor_value(f, place).is_some();
        let local = match place {
            Place::Building(i) => match column {
                Some(c) => c.at_building(i).is_some(),
                None => matches!(
                    f.metric,
                    FactorMetric::QuietnessNoise | FactorMetric::TransitStopWalk | FactorMetric::SupermarketWalk
                ),
            },
            // Only buildings have a distance to a stop, so its absence is no gap in a suburb.
            Place::Suburb(_) if f.metric == FactorMetric::TransitStopWalk => continue,
            Place::Suburb(_) => false,
        };
        let slot = if !known {
            &mut b.missing
        } else if column.is_none() && f.metric.is_estimate() {
            &mut b.guess
        } else if local {
            &mut b.address
        } else {
            &mut b.suburb
        };
        *slot += f.weight;
    }
    let total = b.address + b.suburb + b.guess + b.missing;
    if total > 0.0 {
        for v in [&mut b.address, &mut b.suburb, &mut b.guess, &mut b.missing] {
            *v /= total;
        }
    }
    b
}

fn draw(ui: &mut egui::Ui, state: &mut AppState, p: &SwissPalette, place: Place) {
    let b = basis(&state.inputs(), state.active_profile(), place);
    let real = b.address + b.suburb;
    if real + b.guess + b.missing <= 0.0 {
        return;
    }
    let verdict = match real {
        r if r >= 0.85 => "Well supported",
        r if r >= 0.5 => "Partly supported",
        _ => "Weakly supported",
    };
    section_header(ui, p, "HOW SURE IS THIS?", Some(verdict));
    let (bar, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 6.0), egui::Sense::hover());
    let parts = [
        (b.address, p.bar_fill, "this address"),
        (b.suburb, p.border_strong, "whole suburb"),
        (b.guess, p.warn_amber, "built-in guess"),
        (b.missing, p.bar_track, "missing"),
    ];
    let mut x = bar.min.x;
    for (share, colour, _) in parts {
        let w = bar.width() * share;
        ui.painter().rect_filled(egui::Rect::from_min_size(egui::pos2(x, bar.min.y), egui::vec2(w, 6.0)), CornerRadius::ZERO, colour);
        x += w;
    }
    ui.painter().rect_stroke(bar, CornerRadius::ZERO, Stroke::new(1.0_f32, p.border_strong), egui::StrokeKind::Inside);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 3.0;
        for (share, colour, name) in parts.into_iter().filter(|s| s.0 > 0.005) {
            let (dot, _) = ui.allocate_exact_size(egui::vec2(7.0, 7.0), egui::Sense::hover());
            ui.painter().rect_filled(dot, CornerRadius::ZERO, colour);
            ui.painter().rect_stroke(dot, CornerRadius::ZERO, Stroke::new(1.0_f32, p.border_strong), egui::StrokeKind::Inside);
            ui.label(egui::RichText::new(format!("{name} {:.0}%  ", share * 100.0)).size(9.5).color(p.ink_muted));
        }
    });
}
