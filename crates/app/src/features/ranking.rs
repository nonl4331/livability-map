//! All suburbs in one table: best score, best value for the rent, or best on any one figure.

use super::{Feature, export};
use crate::state::AppState;
use crate::theme::{SwissPalette, swiss_toggle_button};
use crate::ui::inspector::draw_score_chip;
use eframe::egui;
use livability_engine::metrics::MetricColumn;
use livability_engine::scoring::Place;

const ID: &str = "ranking";
const RENT: &str = "rent_2br_flat";

pub static FEATURE: Feature = Feature {
    id: ID,
    name: "Suburb ranking",
    about: "Lists every suburb by score, rent, value for money or any measurement, with filters and CSV export.",
    window: Some(("Suburb ranking", draw)),
    ..Feature::NONE
};

#[derive(Clone, Copy, PartialEq)]
enum Sort {
    Name,
    Council,
    Score,
    Rent,
    Value,
    Figure,
}

struct Memory {
    sort: Sort,
    descending: bool,
    find: String,
    passes_only: bool,
    figure: String,
}

struct Row {
    suburb: usize,
    score: f32,
    rent: Option<f32>,
    /// Points above what suburbs at this rent usually score.
    value: Option<f32>,
    figure: Option<f32>,
}

/// Score minus the straight-line trend of score against rent.
fn values(points: &[(f32, Option<f32>)]) -> Vec<Option<f32>> {
    let known: Vec<(f32, f32)> = points.iter().filter_map(|&(s, r)| Some((r?, s))).collect();
    if known.len() < 10 {
        return vec![None; points.len()];
    }
    let n = known.len() as f32;
    let (mx, my) = (known.iter().map(|k| k.0).sum::<f32>() / n, known.iter().map(|k| k.1).sum::<f32>() / n);
    let var: f32 = known.iter().map(|k| (k.0 - mx).powi(2)).sum();
    let slope = known.iter().map(|k| (k.0 - mx) * (k.1 - my)).sum::<f32>() / var.max(1e-6);
    points.iter().map(|&(s, r)| r.map(|r| s - (my + slope * (r - mx)))).collect()
}

/// A CSV cell.
fn quoted(s: &str) -> String {
    if s.contains([',', '"', '\n']) { format!("\"{}\"", s.replace('"', "\"\"")) } else { s.into() }
}

fn draw(ui: &mut egui::Ui, state: &mut AppState, p: &SwissPalette) {
    let mut m: Memory = state.features.recall(ID).unwrap_or(Memory {
        sort: Sort::Score,
        descending: true,
        find: String::new(),
        passes_only: false,
        figure: state.metrics.columns().iter().map(|c| c.spec.id).find(|id| *id != RENT).unwrap_or("").into(),
    });
    let small = |t: &str| egui::RichText::new(t).size(10.0).color(p.ink_muted);
    let mut save = false;
    ui.horizontal(|ui| {
        ui.add_sized(egui::vec2(150.0, 20.0), egui::TextEdit::singleline(&mut m.find).hint_text("Suburb or council…"));
        ui.checkbox(&mut m.passes_only, "Hide dealbreakers");
        ui.label(small("Show"));
        let current = state.metrics.get(&m.figure).map_or("nothing else", |c| c.spec.name);
        egui::ComboBox::from_id_salt("ranking_figure").selected_text(current).width(190.0).show_ui(ui, |ui| {
            for c in state.metrics.columns() {
                ui.selectable_value(&mut m.figure, c.spec.id.to_owned(), c.spec.name).on_hover_text(c.spec.about);
            }
        });
        save = ui.button("Save as CSV").clicked();
    });

    let rent = state.metrics.get(RENT);
    let figure = state.metrics.get(&m.figure);
    let scores: Vec<(f32, Option<f32>)> = state
        .own_suburb_scores
        .iter()
        .enumerate()
        .map(|(i, v)| (v.score * 100.0, rent.and_then(|c| c.at_suburb(i))))
        .collect();
    let value = values(&scores);
    let find = m.find.trim().to_lowercase();
    let mut rows: Vec<Row> = (0..scores.len().min(state.suburbs.len()))
        .filter(|&i| {
            let (s, v) = (&state.suburbs.suburbs[i], state.own_suburb_scores[i]);
            !v.is_no_data()
                && !(m.passes_only && v.is_failed())
                && (find.is_empty() || s.name.to_lowercase().contains(&find) || s.lga.to_lowercase().contains(&find))
        })
        .map(|i| Row {
            suburb: i,
            score: scores[i].0,
            rent: scores[i].1,
            value: value[i],
            figure: figure.and_then(|c| c.at_suburb(i)),
        })
        .collect();
    // Places without the value go last whichever way round.
    let list = &state.suburbs.suburbs;
    let by = |a: Option<f32>, b: Option<f32>| match (a, b) {
        (Some(a), Some(b)) if m.descending => b.total_cmp(&a),
        (Some(a), Some(b)) => a.total_cmp(&b),
        (a, b) => b.is_some().cmp(&a.is_some()),
    };
    let text = |a: &str, b: &str| if m.descending { b.cmp(a) } else { a.cmp(b) };
    rows.sort_by(|a, b| match m.sort {
        Sort::Name => text(&list[a.suburb].name, &list[b.suburb].name),
        Sort::Council => text(&list[a.suburb].lga, &list[b.suburb].lga),
        Sort::Score => by(Some(a.score), Some(b.score)),
        Sort::Rent => by(a.rent, b.rent),
        Sort::Value => by(a.value, b.value),
        Sort::Figure => by(a.figure, b.figure),
    });

    let unit = figure.map_or("FIGURE", |c| c.spec.name);
    let columns = [
        ("SUBURB", Sort::Name, 150.0, ""),
        ("COUNCIL", Sort::Council, 100.0, ""),
        ("SCORE", Sort::Score, 60.0, "Out of 100 under the active profile"),
        ("2BR RENT", Sort::Rent, 70.0, "Median of new leases"),
        ("VALUE", Sort::Value, 60.0, "Points above or below what suburbs at this rent usually score"),
        (unit, Sort::Figure, 150.0, "The figure chosen above"),
    ];
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.add_sized(egui::vec2(24.0, 18.0), egui::Label::new(small("#")));
        for (name, sort, width, hint) in columns {
            let on = m.sort == sort;
            let arrow = if !on { "" } else if m.descending { " ↓" } else { " ↑" };
            let button = egui::Button::new(egui::RichText::new(format!("{name}{arrow}")).size(9.5).color(if on { p.ink_primary } else { p.ink_muted }))
                .frame(false)
                .truncate();
            if ui.add_sized(egui::vec2(width, 18.0), button).on_hover_text(if hint.is_empty() { "Sort" } else { hint }).clicked() {
                if on {
                    m.descending = !m.descending;
                } else {
                    // Text from A, cheap rents first, everything else best first.
                    let up = matches!(sort, Sort::Name | Sort::Council | Sort::Rent);
                    let lower_is_better = figure.is_some_and(|c| c.spec.utility(0.0) > 0.5);
                    (m.sort, m.descending) = (sort, !(up || sort == Sort::Figure && lower_is_better));
                }
            }
        }
    });
    let mut go = None;
    let height = 18.0;
    egui::ScrollArea::vertical().max_height(380.0).auto_shrink([false, true]).show_rows(ui, height, rows.len(), |ui, range| {
        for k in range {
            let r = &rows[k];
            let s = &list[r.suburb];
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let remark = |c: Option<&MetricColumn>| c.and_then(|c| c.remark(Some(r.suburb)));
                let cell = |ui: &mut egui::Ui, width: f32, text: String, remark: Option<String>| {
                    let text = if remark.is_some() && text != "—" { format!("{text}*") } else { text };
                    let label = egui::Label::new(egui::RichText::new(text).size(10.5).monospace()).truncate().halign(egui::Align::Center);
                    let shown = ui.add_sized(egui::vec2(width, height), label);
                    if let Some(remark) = remark {
                        shown.on_hover_text(remark);
                    }
                };
                cell(ui, 24.0, format!("{}", k + 1), None);
                let name = egui::Button::new(egui::RichText::new(&s.name).size(10.8)).frame(false).truncate();
                if ui.add_sized(egui::vec2(150.0, height), name).on_hover_text("Show on map").clicked() {
                    go = Some(r.suburb);
                }
                ui.add_sized(egui::vec2(100.0, height), egui::Label::new(small(&s.lga)).truncate());
                ui.allocate_ui_with_layout(egui::vec2(60.0, height), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.set_min_width(60.0);
                    ui.add_space(12.0);
                    draw_score_chip(ui, state, Some(state.own_suburb_scores[r.suburb]), p);
                });
                cell(ui, 70.0, r.rent.map_or("—".into(), |v| format!("${v:.0}")), remark(rent));
                cell(ui, 60.0, r.value.map_or("—".into(), |v| format!("{v:+.0}")), None);
                cell(ui, 150.0, r.figure.zip(figure).map_or("—".into(), |(v, c)| c.spec.show(v)), remark(figure));
            });
        }
    });
    ui.horizontal(|ui| {
        ui.label(small(&format!("{} suburbs · red scores fail a dealbreaker · * point at it for where it is from", rows.len())));
        if figure.is_some() && swiss_toggle_button(ui, p, "Shade the map by this figure", state.overlays.metric.as_deref() == Some(&m.figure)).clicked() {
            state.overlays.toggle_metric(&m.figure);
        }
    });

    if save {
        let mut csv = format!("rank,suburb,council,score,rent_2br,value,{},notes\n", if m.figure.is_empty() { "figure" } else { &m.figure });
        let number = |v: Option<f32>| v.map_or(String::new(), |v| format!("{v:.1}"));
        for (k, r) in rows.iter().enumerate() {
            let s = &state.suburbs.suburbs[r.suburb];
            let note = |name: &str, c: Option<&MetricColumn>| {
                c.and_then(|c| c.remark(Some(r.suburb))).map(|t| format!("{name}: {t}"))
            };
            let notes: Vec<String> = note("rent", rent).into_iter().chain(note(&m.figure, figure)).collect();
            csv += &format!("{},{},{},{:.1},{},{},{},{}\n", k + 1, quoted(&s.name), quoted(&s.lga), r.score, number(r.rent), number(r.value), number(r.figure), quoted(&notes.join("; ")));
        }
        export(state, "suburb-ranking.csv", &csv);
    }
    state.features.keep(ID, m);
    if let Some(i) = go {
        state.show_place(Place::Suburb(i), state.suburbs.suburbs[i].centroid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn value_is_the_score_above_the_going_rate() {
        // Score falls 1 point per $10; one suburb scores 20 more than that.
        let mut points: Vec<(f32, Option<f32>)> = (0..40).map(|i| (80.0 - i as f32, Some(400.0 + 10.0 * i as f32))).collect();
        points[20].0 += 20.0;
        points.push((50.0, None));
        let v = values(&points);
        assert!(v[20].unwrap() > 18.0 && v[5].unwrap().abs() < 2.0, "{v:?}");
        assert_eq!(v[40], None);
        assert!(values(&points[..5]).iter().all(Option::is_none), "too few to see a trend");
    }
}
