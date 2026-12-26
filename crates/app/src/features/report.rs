//! A written report on one place, with a checklist for the inspection.

use super::{Feature, export, highlights};
use crate::state::AppState;
use crate::theme::SwissPalette;
use eframe::egui;
use livability_engine::scoring::{InspectorRow, Place};

const ID: &str = "report";

pub static FEATURE: Feature = Feature {
    id: ID,
    name: "Place report",
    about: "Writes a Markdown report on the selected place: score, every figure with its source, transport, and an inspection checklist.",
    window: Some(("Place report", draw)),
    ..Feature::NONE
};

/// What no dataset can tell, in the order to look into it.
const CHECKLIST: [(&str, &[&str]); 5] = [
    ("From the desk", &[
        "Planning permits next door and across the road",
        "Flood, bushfire and airport zones on the VicPlan property report",
        "Travel time to work at your own hours",
    ]),
    ("Outside, on a weekday morning", &[
        "Traffic and train noise at the bedroom window",
        "The walk to the stop: footpath, crossings, lighting",
        "Where the bins, loading docks and extraction fans are",
    ]),
    ("Outside, on a Friday or Saturday night", &[
        "Venues, street noise and how the walk home feels",
        "Parking when everybody is home",
    ]),
    ("Inside", &[
        "Which way the living room faces, and what stands in front of it",
        "Mould, damp smells, window seals and drafts",
        "Heating and cooling: type, age, one room or all",
        "Phone reception and which NBN connection",
        "Water pressure, with two taps on",
    ]),
    ("Before signing", &[
        "Ask a neighbour what they would change",
        "Take dated photos for the condition report",
        "Owners corporation rules, and works planned on the building",
    ]),
];

fn cell(s: &str) -> String {
    s.replace('|', "/").replace('\n', " ")
}

fn write(state: &AppState, place: Place) -> Option<(String, String)> {
    let e = state.explain(place)?;
    let at = state.inputs().position(place);
    let (title, kind, lines) = match place {
        Place::Suburb(i) => {
            let s = &state.suburbs.suburbs[i];
            (s.name.clone(), s.place_line(), state.transit.lines_within(&s.polygon, s.centroid))
        }
        Place::Building(i) => {
            let b = &state.buildings.buildings[i];
            let kind = format!("{}, {} storeys, {}", b.building_type.label(), b.levels, b.suburb);
            (b.address.clone(), kind, state.transit.lines_near(b.centroid, 800.0))
        }
    };
    let mut t = format!("# {title}\n\n{kind} · {:.5}, {:.5}\n\n", at.lat, at.lon);
    t += &format!("**{:.0} out of 100** under the profile \"{}\".\n\n", e.total_score_100, state.active_profile().name);
    if !e.failed_reasons.is_empty() {
        t += "Fails these dealbreakers:\n\n";
        e.failed_reasons.iter().for_each(|r| t += &format!("- {r}\n"));
        t += "\n";
    }
    let rows: Vec<InspectorRow> = e.building_rows.into_iter().chain(e.context_rows).collect();
    let (good, bad) = highlights(&rows);
    for (head, list) in [("What speaks for it", good), ("What speaks against it", bad)] {
        if !list.is_empty() {
            t += &format!("## {head}\n\n");
            list.iter().for_each(|l| t += &format!("- {l}\n"));
            t += "\n";
        }
    }
    t += "## Every figure\n\n| Figure | Value | Mark | Weight | Points lost | About | Source |\n|---|---|---|---|---|---|---|\n";
    for r in &rows {
        t += &format!(
            "| {} | {} | {:.0} | {:.0}% | {:.1} | {} | {} |\n",
            cell(&r.label), cell(&r.raw_display), r.score_100, r.share * 100.0, r.points_lost, r.scale_tag, cell(&r.provenance)
        );
    }
    if let Some(c) = &e.commute_summary {
        t += &format!("\n## Commute\n\n{c}\n");
    }
    if !lines.is_empty() {
        t += "\n## Public transport nearby\n\n";
        for (l, s, m) in lines.iter().take(12) {
            let line = &state.transit.lines[*l];
            let walk = if matches!(place, Place::Building(_)) { format!(", {m:.0} m") } else { String::new() };
            t += &format!("- {}: {} ({}{walk})\n", line.label(), line.frequency_text(), state.transit.stops[*s].name);
        }
    }
    t += "\n## Look for yourself\n\nNo dataset covers these.\n";
    for (when, items) in CHECKLIST {
        t += &format!("\n### {when}\n\n");
        items.iter().for_each(|i| t += &format!("- [ ] {i}\n"));
    }
    t += "\n---\n\nFigures are modelled or published for whole areas and can be wrong for one address.\n";
    Some((title, t))
}

fn file_name(title: &str) -> String {
    let words: Vec<String> = title
        .to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .take(8)
        .map(str::to_owned)
        .collect();
    format!("report-{}.md", if words.is_empty() { "place".into() } else { words.join("-") })
}

fn draw(ui: &mut egui::Ui, state: &mut AppState, p: &SwissPalette) {
    let Some((title, text)) = state.selected_place().and_then(|place| write(state, place)) else {
        ui.label(egui::RichText::new("Select a suburb or building on the map first.").color(p.ink_muted));
        return;
    };
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new(&title).strong());
        if ui.button("Save as Markdown").clicked() {
            export(state, &file_name(&title), &text);
        }
        if ui.button("Copy").clicked() {
            ui.ctx().copy_text(text.clone());
            state.status_message = Some("Copied the report".into());
        }
    });
    egui::ScrollArea::vertical().max_height(400.0).show(ui, |ui| {
        ui.add(egui::Label::new(egui::RichText::new(text).size(10.0).monospace()).wrap().selectable(true));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_are_safe() {
        assert_eq!(file_name("Unit 4/42 Napier St, Fitzroy"), "report-unit-4-42-napier-st-fitzroy.md");
        assert_eq!(file_name("../../"), "report-place.md");
        assert_eq!(cell("a|b\nc"), "a/b c");
    }
}
