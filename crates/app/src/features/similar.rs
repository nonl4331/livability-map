//! Suburbs that measure up like this one, perhaps for less.

use super::Feature;
use crate::state::AppState;
use crate::theme::{SwissPalette, section_header};
use eframe::egui;
use livability_engine::metrics::{MetricStore, Pillar};
use livability_engine::scoring::Place;

const ID: &str = "similar";
const RENT: &str = "rent_2br_flat";

pub static FEATURE: Feature = Feature {
    id: ID,
    name: "Similar suburbs",
    about: "Finds suburbs with the most similar measurements to the selected one, and says whether they are cheaper.",
    inspector: Some(draw),
    ..Feature::NONE
};

/// Suburbs by how much their marks differ from those of suburb `of`, closest first. Cost is left
/// out: the point is to find the same thing at another price.
fn closest(metrics: &MetricStore, of: usize, suburbs: usize) -> Vec<(usize, f32)> {
    let columns: Vec<_> = metrics.columns().iter().filter(|c| c.spec.pillar != Pillar::Housing).collect();
    let mark = |i: usize| -> Vec<Option<f32>> { columns.iter().map(|c| c.at_suburb(i).map(|v| c.spec.utility(v))).collect() };
    let own = mark(of);
    let mut out: Vec<(usize, f32)> = (0..suburbs)
        .filter(|&i| i != of)
        .filter_map(|i| {
            let pairs: Vec<f32> = own.iter().zip(mark(i)).filter_map(|(a, b)| Some((*a)? - b?)).collect();
            let enough = pairs.len() * 3 >= columns.len() * 2 && !pairs.is_empty();
            enough.then(|| (i, (pairs.iter().map(|d| d * d).sum::<f32>() / pairs.len() as f32).sqrt()))
        })
        .collect();
    out.sort_by(|a, b| a.1.total_cmp(&b.1));
    out
}

fn draw(ui: &mut egui::Ui, state: &mut AppState, p: &SwissPalette, place: Place) {
    let Place::Suburb(si) = place else { return };
    if state.metrics.columns().len() < 4 {
        return;
    }
    let mut cheaper: bool = state.features.recall(ID).unwrap_or(false);
    let rent = |i: usize| state.metrics.get(RENT).and_then(|c| c.at_suburb(i));
    let own = rent(si);
    let list: Vec<(usize, f32)> = closest(&state.metrics, si, state.suburbs.len())
        .into_iter()
        .filter(|(i, _)| !cheaper || own.zip(rent(*i)).is_some_and(|(a, b)| b < a))
        .take(5)
        .collect();
    section_header(ui, p, "SIMILAR SUBURBS", None);
    if own.is_some() {
        ui.checkbox(&mut cheaper, egui::RichText::new("Cheaper only").size(10.0));
    }
    let mut go = None;
    for (i, _) in &list {
        ui.horizontal(|ui| {
            let name = egui::RichText::new(&state.suburbs.suburbs[*i].name).size(10.3);
            if ui.add(egui::Button::new(name).frame(false)).on_hover_text("Show on map").clicked() {
                go = Some(*i);
            }
            if let (Some(a), Some(b)) = (own, rent(*i)) {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (text, colour) = match b - a {
                        d if d.abs() < 1.0 => ("same rent".into(), p.ink_muted),
                        d if d < 0.0 => (format!("${:.0}/wk less", -d), p.ok_green),
                        d => (format!("${d:.0}/wk more"), p.ink_muted),
                    };
                    let marks = [si, *i].map(|k| {
                        let c = state.metrics.get(RENT)?;
                        Some(format!("{}: {}", state.suburbs.suburbs[k].name, c.remark(Some(k))?))
                    });
                    let marks: Vec<String> = marks.into_iter().flatten().collect();
                    let text = if marks.is_empty() { text } else { format!("{text}*") };
                    let shown = ui.label(egui::RichText::new(text).size(9.8).color(colour));
                    if !marks.is_empty() {
                        shown.on_hover_text(marks.join("\n"));
                    }
                });
            }
        });
    }
    if list.is_empty() {
        ui.label(egui::RichText::new("None found.").size(10.0).color(p.ink_muted));
    }
    state.features.keep(ID, cheaper);
    if let Some(i) = go {
        state.show_place(Place::Suburb(i), state.suburbs.suburbs[i].centroid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use livability_engine::metrics::MetricColumn;

    #[test]
    fn closest_marks_come_first_and_gaps_are_not_guessed() {
        let column = |spec: &'static livability_engine::metrics::MetricSpec, suburbs: Vec<f32>| MetricColumn {
            spec, vintage: String::new(), remarks: Vec::new(), suburbs, buildings: Vec::new(),
        };
        let Some(spec) = livability_modules::specs().find(|s| s.pillar != Pillar::Housing && s.unit == "%") else { return };
        let store = MetricStore::new(vec![column(spec, vec![20.0, 38.0, 22.0, f32::NAN])]);
        let order: Vec<usize> = closest(&store, 0, 4).iter().map(|x| x.0).collect();
        assert_eq!(order, [2, 1]);
    }
}
