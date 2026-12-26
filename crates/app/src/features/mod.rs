//! Optional parts of the app, one file each.
//!
//! To remove one for good, delete its file and its line in [`features!`] below.
//! Nothing else mentions it.

use crate::state::AppState;
use crate::theme::SwissPalette;
use crate::ui::map_overlays::PaneView;
use eframe::egui;
use livability_engine::scoring::{InspectorRow, Place, ScoringProfile};
use std::any::Any;
use std::collections::{BTreeSet, HashMap};

/// One optional feature and the places in the app it adds something to.
pub struct Feature {
    pub id: &'static str,
    pub name: &'static str,
    pub about: &'static str,
    /// Entry in the Tools menu, and the window it opens.
    pub window: Option<(&'static str, fn(&mut egui::Ui, &mut AppState, &SwissPalette))>,
    /// Section above the figures in the Inspector, for what sums a place up.
    pub summary: Option<fn(&mut egui::Ui, &mut AppState, &SwissPalette, Place)>,
    /// Section below them, for the selected place.
    pub inspector: Option<fn(&mut egui::Ui, &mut AppState, &SwissPalette, Place)>,
    /// Map layer with its own switch on the Map tab, off at first.
    pub layer: Option<Layer>,
    /// Extra scoring profiles.
    pub presets: Option<fn() -> Vec<ScoringProfile>>,
}

pub struct Layer {
    pub label: &'static str,
    pub draw: fn(&egui::Painter, &PaneView, &AppState, &SwissPalette),
    /// Colours and what they mean, listed under the switch.
    pub key: &'static [(egui::Color32, &'static str)],
}

impl Feature {
    const NONE: Self =
        Self { id: "", name: "", about: "", window: None, summary: None, inspector: None, layer: None, presets: None };
}

/// Declares the files below as Rust modules and lists them in [`FEATURES`].
macro_rules! features {
    ($($name:ident,)*) => {
        $(mod $name;)*
        pub static FEATURES: &[&Feature] = &[$(&$name::FEATURE),*];
    };
}

// Inspector sections and Tools entries appear in this order.
features! {
    personas,
    plain_words,
    confidence,
    residents,
    similar,
    ranking,
    report,
    overlap,
    bike_map,
}

/// Which modules and features are switched off, and what features remember between frames.
pub struct FeatureState {
    /// Ids of switched-off features and measurement modules.
    pub off: BTreeSet<String>,
    pub layers_on: BTreeSet<String>,
    /// Feature whose window is open.
    pub open: Option<&'static str>,
    pub show_manager: bool,
    memory: HashMap<&'static str, Box<dyn Any>>,
}

impl FeatureState {
    pub fn new(off: BTreeSet<String>, layers_on: BTreeSet<String>) -> Self {
        Self { off, layers_on, open: None, show_manager: false, memory: HashMap::new() }
    }

    pub fn is_on(&self, id: &str) -> bool {
        !self.off.contains(id)
    }

    pub fn active(&self) -> impl Iterator<Item = &'static Feature> + use<> {
        let on: Vec<&'static Feature> = FEATURES.iter().copied().filter(|f| self.is_on(f.id)).collect();
        on.into_iter()
    }

    pub fn presets(&self) -> Vec<ScoringProfile> {
        self.active().filter_map(|f| f.presets).flat_map(|make| make()).collect()
    }

    pub fn all_preset_ids() -> Vec<String> {
        FEATURES.iter().filter_map(|f| f.presets).flat_map(|make| make()).map(|p| p.id).collect()
    }

    /// Take what a feature remembered. Hand it back with [`Self::keep`].
    pub fn recall<T: 'static>(&mut self, id: &'static str) -> Option<T> {
        self.memory.remove(id).and_then(|b| b.downcast().ok()).map(|b| *b)
    }

    pub fn keep<T: 'static>(&mut self, id: &'static str, value: T) {
        self.memory.insert(id, Box::new(value));
    }
}

/// Sentences for the rows that help and hurt the most.
pub fn highlights(rows: &[InspectorRow]) -> (Vec<String>, Vec<String>) {
    let words = |r: &InspectorRow| match &r.plain {
        Some(text) => format!("{}: {text}", r.label),
        None => format!("{}: {}", r.label, r.raw_display),
    };
    let mut counted: Vec<&InspectorRow> = rows.iter().filter(|r| r.share > 0.0).collect();
    counted.sort_by(|a, b| (b.share * b.score_100).total_cmp(&(a.share * a.score_100)));
    let good = counted.iter().filter(|r| r.score_100 >= 70.0).take(3).map(|r| words(r)).collect();
    counted.sort_by(|a, b| b.points_lost.total_cmp(&a.points_lost));
    let bad = counted.iter().filter(|r| r.score_100 < 50.0).take(3).map(|r| words(r)).collect();
    (good, bad)
}

/// Write a file into the app's `exports` folder and say where it went.
pub fn export(state: &mut AppState, name: &str, text: &str) {
    let dir = state.paths.data_dir.join("exports");
    let path = dir.join(name);
    let done = std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&path, text));
    state.status_message = Some(match done {
        Ok(()) => format!("Saved {}", path.display()),
        Err(e) => format!("Could not save {}: {e}", path.display()),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_is_consistent() {
        let ids: BTreeSet<&str> = FEATURES.iter().map(|f| f.id).collect();
        assert_eq!(ids.len(), FEATURES.len(), "feature ids are unique");
        for f in FEATURES {
            assert!(!f.name.is_empty() && !f.about.is_empty(), "{} needs a name and a description", f.id);
            assert!(!livability_modules::MODULES.iter().any(|m| m.id == f.id), "{} is also a module", f.id);
            let used = f.window.is_some() || f.summary.is_some() || f.inspector.is_some() || f.layer.is_some() || f.presets.is_some();
            assert!(used, "{} adds nothing", f.id);
        }
    }

    #[test]
    fn switched_off_features_disappear() {
        let mut s = FeatureState::new(BTreeSet::new(), BTreeSet::new());
        let all = s.active().count();
        s.off.extend(FEATURES.iter().map(|f| f.id.to_owned()));
        assert_eq!((all, s.active().count(), s.presets().len()), (FEATURES.len(), 0, 0));
    }

    #[test]
    fn memory_is_typed_and_survives_a_wrong_guess() {
        let mut s = FeatureState::new(BTreeSet::new(), BTreeSet::new());
        s.keep("a", 5u32);
        assert_eq!(s.recall::<u32>("a"), Some(5));
        assert_eq!(s.recall::<u32>("a"), None);
        s.keep("a", 5u32);
        assert_eq!(s.recall::<String>("a"), None);
    }
}
