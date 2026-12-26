//! What people who live there say, next to what the model says.
//!
//! Reads `resident_reports.json` from the region's data folder if there is one. The app ships
//! without it, because reviews belong to the site they were written on.

use super::Feature;
use crate::state::AppState;
use crate::theme::{SwissPalette, section_header};
use eframe::egui;
use livability_engine::scoring::Place;
use serde::Deserialize;
use std::collections::HashMap;
use std::rc::Rc;

const ID: &str = "residents";

pub static FEATURE: Feature = Feature {
    id: ID,
    name: "Residents say",
    about: "Shows residents' star ratings and what they praise or miss, and whether the measurements agree. Needs a local file of ratings.",
    inspector: Some(draw),
    ..Feature::NONE
};

#[derive(Debug, Deserialize)]
struct Reports {
    source: String,
    suburbs: HashMap<String, Report>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Report {
    rating: Option<f32>,
    n: u32,
    great: Vec<String>,
    not: Vec<String>,
}

/// The measurement that a phrase on the review site is about.
const ABOUT: [(&str, &str); 11] = [
    ("Peace and quiet", "noise_all"),
    ("Lack of traffic", "noise_all"),
    ("Public transport", "ptal"),
    ("Safe and sound", "crime_all"),
    ("Clean & green", "tree_canopy"),
    ("Parks and recreation", "park_walk"),
    ("Eating out", "eating_out"),
    ("Nightlife", "eating_out"),
    ("Shopping options", "daily_needs"),
    ("Schools", "primary_walk"),
    ("Cost of living", "rent_2br_flat"),
];

/// The file is read once; `None` inside means there is none.
type Loaded = Option<Rc<Reports>>;

fn draw(ui: &mut egui::Ui, state: &mut AppState, p: &SwissPalette, place: Place) {
    let reports: Loaded = state.features.recall(ID).unwrap_or_else(|| {
        let path = state.paths.region_dir(&state.manifest.region.id).join("resident_reports.json");
        std::fs::read(path).ok().and_then(|raw| serde_json::from_slice(&raw).ok()).map(Rc::new)
    });
    state.features.keep(ID, reports.clone());
    let Some(reports) = reports else { return };
    let suburb = match place {
        Place::Suburb(i) => Some(i),
        Place::Building(i) => state.buildings.parent_suburb_indices.get(i).copied().flatten(),
    };
    let Some(si) = suburb else { return };
    let name = &state.suburbs.suburbs[si].name;
    let Some(r) = reports.suburbs.get(name).filter(|r| r.n > 0) else { return };

    let stars = r.rating.map_or(String::new(), |s| format!("{s:.1} / 5"));
    section_header(ui, p, "RESIDENTS SAY", Some(&stars));
    let small = |t: String| egui::RichText::new(t).size(9.5).color(p.ink_muted);
    let few = if r.n < 5 { ", too few to rely on" } else { "" };
    ui.label(small(format!("{}, {} reviews of {name}{few}", reports.source, r.n)));
    for (list, praised) in [(&r.great, true), (&r.not, false)] {
        for tag in list {
            let mark = ABOUT.iter().find(|a| a.0 == tag).and_then(|a| {
                let c = state.metrics.get(a.1)?;
                c.at_suburb(si).map(|v| (c.spec.utility(v), c.spec.show(v), c.spec.name))
            });
            ui.horizontal(|ui| {
                let (sign, colour) = if praised { ("+", p.ok_green) } else { ("−", p.err_red) };
                ui.label(egui::RichText::new(sign).size(11.0).strong().color(colour));
                ui.label(egui::RichText::new(tag).size(10.0));
                if let Some((u, shown, name)) = mark {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let word = match (u >= 0.5) == praised {
                            true => "agrees",
                            false => "differs",
                        };
                        ui.label(small(format!("{shown}, {word}"))).on_hover_text(format!("Measured: {name}"));
                    });
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_with_missing_parts_still_load() {
        let r: Reports = serde_json::from_str(r#"{"source":"X","suburbs":{"A":{"n":3},"B":{"error":404}}}"#).unwrap();
        assert_eq!((r.suburbs["A"].n, r.suburbs["B"].n, r.source.as_str()), (3, 0, "X"));
    }
}
