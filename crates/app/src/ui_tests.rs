//! The whole interface, driven without a window: every panel, window and feature in many states,
//! then thousands of random clicks.

use crate::LivabilityApp;
use crate::features::FEATURES;
use crate::state::{AppState, LeftTab, MapTool, Selection};
use eframe::egui::{self, Event, Pos2, Rect, vec2};
use livability_engine::geo::LatLon;
use livability_engine::metrics::{MetricColumn, MetricStore, layout_stamp, save_shapes};
use livability_engine::overlays::ScaleMode;
use livability_engine::scoring::Place;
use livability_engine::storage::{AppPaths, init_region_db};
use livability_engine::tiles::MapTheme;
use livability_modules::{MODULES, specs};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

/// The app on a throwaway data folder with built-in places and made-up measurements.
struct Rig {
    app: LivabilityApp,
    ctx: egui::Context,
    dir: PathBuf,
    size: egui::Vec2,
    time: f64,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn paths(name: &str) -> AppPaths {
    let dir = std::env::temp_dir().join(format!("livability_ui_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    AppPaths::at(&dir)
}

/// Give every metric a plausible spread, with gaps.
fn fill_metrics(paths: &AppPaths, state: &AppState) {
    let conn = init_region_db(&paths.region_db("melbourne")).unwrap();
    let stamp = layout_stamp(&state.buildings, state.suburbs.len());
    for (k, spec) in specs().enumerate() {
        let value = |i: usize| {
            let u = ((i * 37 + k * 11) % 101) as f32 / 100.0;
            if i % 13 == k % 13 { f32::NAN } else { spec.curve.value_at(u.clamp(0.02, 0.98)).unwrap_or(u) }
        };
        let column = MetricColumn {
            spec,
            vintage: "test".into(),
            remarks: vec![(1, "figure for somewhere else".into())],
            suburbs: (0..state.suburbs.len()).map(value).collect(),
            buildings: (0..state.buildings.len()).map(value).collect(),
        };
        MetricStore::save_column(&conn, &column, stamp).unwrap();
        MetricStore::record_freshness(&conn, &column, chrono::Utc::now().timestamp()).unwrap();
    }
}

impl Rig {
    fn new(name: &str) -> Self {
        let paths = paths(name);
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        let ctx = egui::Context::default();
        // Saved first, so that nothing in the test ever asks for a map tile.
        let mut state = AppState::open(&ctx, paths.clone());
        if !state.is_offline() {
            state.toggle_offline();
        }
        fill_metrics(&paths, &state);
        state.save_session_if_changed();
        drop(state);
        let mut rig = Self { app: Self::reopen(&ctx, &paths), ctx, dir: paths.data_dir, size: vec2(1440.0, 900.0), time: 0.0 };
        assert!(rig.app.state.is_offline(), "the offline lock survives a restart");
        assert_eq!(rig.app.state.metrics.columns().len(), specs().count());
        rig.frame(Vec::new());
        rig
    }

    fn reopen(ctx: &egui::Context, paths: &AppPaths) -> LivabilityApp {
        let state = AppState::open(ctx, paths.clone());
        crate::theme::apply_swiss_gis_style(ctx, state.theme);
        LivabilityApp::from_state(state)
    }

    fn frame(&mut self, events: Vec<Event>) -> egui::FullOutput {
        self.time += 0.05;
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, self.size)),
            time: Some(self.time),
            events,
            ..Default::default()
        };
        let app = &mut self.app;
        self.ctx.run(input, |ctx| {
            app.handle_shortcuts(ctx);
            app.draw(ctx, 0.05, Vec::new(), &HashSet::new(), 0);
        })
    }

    fn click(&mut self, at: Pos2) {
        let button = |pressed| Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        self.frame(vec![Event::PointerMoved(at)]);
        self.frame(vec![button(true)]);
        self.frame(vec![button(false)]);
        self.frame(Vec::new());
    }

    fn key(&mut self, key: egui::Key) {
        let event = |pressed| Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers::NONE };
        self.frame(vec![event(true)]);
        self.frame(vec![event(false)]);
    }

    /// Texts on screen with where they are and whether they stay inside what clips them.
    fn texts(&mut self) -> Vec<(String, Rect)> {
        fn collect(shape: &egui::Shape, clip: Rect, out: &mut Vec<(String, Rect)>) {
            match shape {
                egui::Shape::Text(t) => {
                    let r = t.visual_bounding_rect();
                    if clip.intersects(r) {
                        out.push((t.galley.text().to_owned(), r));
                    }
                }
                egui::Shape::Vec(list) => list.iter().for_each(|s| collect(s, clip, out)),
                _ => {}
            }
        }
        // Twice, because windows learn their size from the frame before.
        self.frame(Vec::new());
        let output = self.frame(Vec::new());
        let mut out = Vec::new();
        for s in &output.shapes {
            collect(&s.shape, s.clip_rect, &mut out);
        }
        out
    }

    fn sees(&mut self, text: &str) -> bool {
        self.texts().iter().any(|t| t.0.contains(text))
    }

    /// Click the first text that reads exactly this.
    fn press(&mut self, text: &str) {
        let at = self.texts().into_iter().find(|t| t.0 == text).unwrap_or_else(|| panic!("no '{text}' on screen")).1;
        self.click(at.center());
    }

    /// Nothing but the map's own labels may stick out of the window sideways.
    fn assert_fits(&mut self, what: &str) {
        let (w, h) = (self.size.x, self.size.y);
        for (text, r) in self.texts() {
            let fits = r.min.x >= -1.0 && r.max.x <= w + 1.0;
            assert!(fits || r.min.y > h, "{what}: '{text}' at {r:?} leaves a {w} px wide window");
        }
        // Windows must fit whole, or their close button is out of reach.
        let screen = Rect::from_min_size(Pos2::ZERO, self.size).expand(1.0);
        for layer in self.ctx.memory(|m| m.areas().visible_layer_ids()) {
            if let Some(r) = self.ctx.memory(|m| m.area_rect(layer.id)) {
                assert!(screen.contains_rect(r), "{what}: a window at {r:?} leaves the screen {screen:?}");
            }
        }
    }
}

const SIZES: [(f32, f32); 4] = [(960.0, 620.0), (1280.0, 720.0), (1440.0, 900.0), (2560.0, 1440.0)];

#[test]
fn every_panel_fits_at_every_size_and_theme() {
    let mut rig = Rig::new("sizes");
    for (w, h) in SIZES {
        rig.size = vec2(w, h);
        for theme in [MapTheme::Light, MapTheme::Dark] {
            rig.app.state.theme = theme;
            for tab in [LeftTab::Scoring, LeftTab::Map, LeftTab::Lines] {
                rig.app.state.left_tab = tab;
                for selection in [Selection::None, Selection::Suburb(3), Selection::Building(5)] {
                    rig.app.state.selection = selection;
                    rig.assert_fits(&format!("{w}x{h} {theme:?}"));
                }
            }
        }
    }
}

#[test]
fn every_feature_window_opens_and_fits() {
    let mut rig = Rig::new("windows");
    for (w, h) in SIZES {
        rig.size = vec2(w, h);
        for selection in [Selection::None, Selection::Suburb(3), Selection::Building(5)] {
            rig.app.state.selection = selection;
            for f in FEATURES {
                let Some((title, _)) = f.window else { continue };
                rig.app.state.features.open = Some(f.id);
                assert!(rig.sees(title), "{title} did not open");
                rig.assert_fits(title);
            }
        }
        rig.app.state.features.open = None;
        rig.app.state.features.show_manager = true;
        assert!(rig.sees("FEATURES & MODULES"));
        rig.assert_fits("features window");
        rig.app.state.features.show_manager = false;
        rig.app.state.show_compare_modal = true;
        assert!(rig.sees("SIDE-BY-SIDE COMPARISON MATRIX"));
        rig.assert_fits("compare window");
        rig.app.state.show_compare_modal = false;
        rig.app.state.show_data_manager = true;
        rig.assert_fits("data window");
        rig.app.state.show_data_manager = false;
    }
}

#[test]
fn windows_open_from_the_menu_and_close_with_escape() {
    let mut rig = Rig::new("menu");
    for f in FEATURES {
        let Some((title, _)) = f.window else { continue };
        rig.press("Tools");
        rig.press(&format!("{title}…"));
        assert_eq!(rig.app.state.features.open, Some(f.id));
        rig.key(egui::Key::Escape);
        assert_eq!(rig.app.state.features.open, None);
    }
    rig.press("Tools");
    rig.press("Features & modules…");
    assert!(rig.app.state.features.show_manager);
    rig.key(egui::Key::Escape);
    assert!(!rig.app.state.features.show_manager);
}

#[test]
fn each_module_and_feature_can_be_switched_off_and_on_again() {
    let mut rig = Rig::new("switches");
    rig.app.state.selection = Selection::Suburb(3);
    let before = rig.app.state.suburb_scores.clone();
    let profiles = rig.app.state.profiles.len();
    for m in MODULES {
        // Shade by it and use it as a factor, then pull it out from under both.
        let spec = &m.metrics[0];
        rig.app.state.overlays.metric = Some(spec.id.into());
        let add = !rig.app.state.active_profile().factors.iter().any(|f| f.metric == spec.metric());
        if add {
            let mut factor = spec.factor();
            factor.enabled = true;
            rig.app.state.active_profile_mut().factors.push(factor);
        }
        rig.frame(Vec::new());
        assert!(rig.app.state.metric_fill.is_some(), "{} shades the map", m.id);
        rig.app.state.set_enabled(&[m.id], false);
        rig.frame(Vec::new());
        assert!(rig.app.state.metric_fill.is_none() && rig.app.state.metrics.get(spec.id).is_none(), "{}", m.id);
        rig.app.state.set_enabled(&[m.id], true);
        if add {
            rig.app.state.active_profile_mut().factors.pop();
        }
        rig.frame(Vec::new());
        assert!(rig.app.state.metrics.get(spec.id).is_some(), "{} comes back", m.id);
    }
    rig.app.state.overlays.metric = None;
    for f in FEATURES {
        rig.app.state.set_enabled(&[f.id], false);
        rig.frame(Vec::new());
        rig.app.state.set_enabled(&[f.id], true);
        rig.frame(Vec::new());
    }
    assert_eq!(rig.app.state.profiles.len(), profiles);
    rig.app.state.recompute_scores();
    let same = |a: f32, b: f32| (a - b).abs() < 1e-5;
    assert!(before.iter().zip(rig.app.state.suburb_scores.iter()).all(|(a, b)| same(a.score, b.score)), "scores return");
}

#[test]
fn everything_off_leaves_a_working_app_and_is_remembered() {
    let mut rig = Rig::new("off");
    let all: Vec<&str> = FEATURES.iter().map(|f| f.id).chain(MODULES.iter().map(|m| m.id)).collect();
    rig.app.state.set_enabled(&all, false);
    rig.app.state.selection = Selection::Suburb(3);
    rig.app.state.left_tab = LeftTab::Map;
    assert!(!rig.sees("One figure"), "nothing to shade by");
    assert!(rig.app.state.metrics.columns().is_empty());
    assert!(rig.app.state.suburb_scores.iter().any(|s| !s.is_no_data()));
    rig.app.state.save_session_if_changed();
    rig.app = Rig::reopen(&rig.ctx, &AppPaths::at(&rig.dir));
    rig.frame(Vec::new());
    assert!(rig.app.state.metrics.columns().is_empty(), "still off after a restart");
    assert_eq!(rig.app.state.features.active().count(), 0);
}

#[test]
fn a_changed_persona_outlives_its_feature() {
    let mut rig = Rig::new("persona");
    let ids = crate::features::FeatureState::all_preset_ids();
    let Some(id) = ids.first() else { return };
    let feature = FEATURES.iter().find(|f| f.presets.is_some()).unwrap().id;
    let state = &mut rig.app.state;
    state.active_profile_idx = state.profiles.iter().position(|p| &p.id == id).unwrap();
    state.active_profile_mut().factors[0].weight = 0.33;
    // Not saved yet: switching a feature off must not lose it either.
    state.set_enabled(&[feature], false);
    assert_eq!(&state.active_profile().id, id, "unsaved changes are kept");
    state.save_active_profile();
    state.set_enabled(&[feature], true);
    state.set_enabled(&[feature], false);
    assert_eq!(&state.active_profile().id, id, "a profile somebody changed is kept");
    assert!(ids[1..].iter().all(|other| !state.profiles.iter().any(|p| &p.id == other)));
}

#[test]
fn flood_outlines_go_with_their_module() {
    let mut rig = Rig::new("flood");
    let state = &mut rig.app.state;
    if state.metrics.flood().is_none() {
        return;
    }
    let conn = init_region_db(&state.paths.region_db("melbourne")).unwrap();
    let ring = |r: f64| [(-r, -r), (-r, r), (r, r), (r, -r)].map(|(y, x)| LatLon::new(-37.8 + y, 144.98 + x)).to_vec();
    save_shapes(&conn, "flood_zone", &[vec![ring(0.02), ring(0.01)]]).unwrap();
    drop(conn);
    rig.app = Rig::reopen(&rig.ctx, &AppPaths::at(&rig.dir));
    assert_eq!(rig.app.state.flood_zones.len(), 1, "the official area, with its hole");
    rig.app.state.set_enabled(&["hazards"], false);
    assert!(rig.app.state.flood_zones.len() > 1, "back to the built-in outlines the score then uses");
}

#[test]
fn solo_and_comparison_leave_tables_and_reports_alone() {
    let mut rig = Rig::new("solo");
    let state = &mut rig.app.state;
    let own = Arc::clone(&state.suburb_scores);
    state.active_profile_mut().solo_factor = Some(1);
    state.recompute_scores();
    assert!((0..own.len()).any(|i| state.suburb_scores[i].score != own[i].score), "the map changes");
    for (i, s) in own.iter().enumerate().filter(|s| !s.1.is_no_data()) {
        assert_eq!(state.own_suburb_scores[i].score, s.score);
        assert!((state.explain(Place::Suburb(i)).unwrap().total_score_100 - s.score * 100.0).abs() < 0.6);
    }
    let i = (0..own.len()).find(|&i| (state.suburb_scores[i].score - own[i].score).abs() > 0.05 && !own[i].is_no_data()).unwrap();
    state.selection = Selection::Suburb(i);
    let badge = format!("{:.0}", own[i].score * 100.0);
    assert!(rig.sees(&badge), "the badge shows the score its rows explain: {badge}");
}

/// A limit that suits one source of a figure must not wipe out the map when another takes over.
#[test]
fn no_preset_rules_out_nearly_everything() {
    let mut rig = Rig::new("limits");
    let state = &mut rig.app.state;
    let ids: Vec<&str> = MODULES.iter().map(|m| m.id).collect();
    for on in [true, false] {
        state.set_enabled(&ids, on);
        for i in 0..state.profiles.len() {
            for f in &state.profiles[i].factors {
                let column = state.metrics.for_factor(f.metric);
                let (min, max) = f.limits(column);
                let mark = |v: f32| f.scale(column).curve.evaluate(v);
                assert!(min.is_none_or(|v| mark(v) < 0.97), "{} / {} (modules {on}): at least {min:?}", state.profiles[i].name, f.name);
                assert!(max.is_none_or(|v| mark(v) < 0.97), "{} / {} (modules {on}): at most {max:?}", state.profiles[i].name, f.name);
            }
        }
    }
}

#[test]
fn shading_by_a_figure_is_chosen_with_the_mouse() {
    let mut rig = Rig::new("shade");
    if specs().next().is_none() {
        return;
    }
    rig.press("Map");
    rig.press("One figure");
    assert!(rig.app.state.overlays.metric.is_some());
    rig.frame(Vec::new());
    assert!(rig.app.state.metric_fill.is_some());
    rig.press("Travel time");
    assert!(rig.app.state.overlays.shades_travel_time());
    rig.press("Livability");
    assert!(!rig.app.state.overlays.shades_travel_time() && rig.app.state.metric_fill.is_none());
}

/// Click, drag, scroll and type at random. Any panic or lost invariant fails the test, and the seed
/// in the message reproduces it.
fn monkey(name: &str, seed: u64, steps: usize) {
    let mut rig = Rig::new(name);
    let mut x = seed;
    let mut next = move |n: u64| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x % n
    };
    for step in 0..steps {
        let (w, h) = SIZES[(next(3)) as usize];
        if step % 60 == 0 {
            rig.size = vec2(w, h);
        }
        // Mostly at texts, which is where the buttons are; the rest anywhere.
        let texts = rig.texts();
        let at = if next(4) > 0 && !texts.is_empty() {
            texts[next(texts.len() as u64) as usize].1.center()
        } else {
            egui::pos2(next(rig.size.x as u64) as f32, next(rig.size.y as u64) as f32)
        };
        match next(12) {
            0 => {
                let to = egui::pos2(next(rig.size.x as u64) as f32, next(rig.size.y as u64) as f32);
                let button = |pos, pressed| Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                };
                rig.frame(vec![Event::PointerMoved(at), button(at, true)]);
                rig.frame(vec![Event::PointerMoved(at.lerp(to, 0.5))]);
                rig.frame(vec![Event::PointerMoved(to), button(to, false)]);
            }
            1 => {
                let delta = vec2(0.0, next(400) as f32 - 200.0);
                let wheel = Event::MouseWheel { unit: egui::MouseWheelUnit::Point, delta, modifiers: egui::Modifiers::NONE };
                rig.frame(vec![Event::PointerMoved(at), wheel]);
            }
            2 => {
                rig.frame(vec![Event::Text(["fitz", "9", "-", "é", " "][next(5) as usize].into())]);
            }
            3 => rig.key([egui::Key::Escape, egui::Key::Enter, egui::Key::Backspace, egui::Key::Tab][next(4) as usize]),
            _ => rig.click(at),
        }
        let s = &rig.app.state;
        let what = format!("seed {seed}, step {step}, at {at:?}");
        assert!(!s.profiles.is_empty() && s.active_profile_idx < s.profiles.len(), "{what}");
        assert_eq!(s.suburb_scores.len(), s.suburbs.len(), "{what}");
        assert_eq!(s.building_scores.len(), s.buildings.len(), "{what}");
        assert!(s.suburb_scores.iter().all(|v| v.score.is_finite()), "{what}");
        assert!(s.camera.zoom.is_finite() && s.camera.center.x.is_finite(), "{what}");
        assert!(s.is_offline() || step > 0, "{what}");
        // Going online would fetch tiles; the lock goes back on at once.
        if !rig.app.state.is_offline() {
            rig.app.state.toggle_offline();
        }
    }
}

#[test]
fn random_use_never_breaks_it_a() {
    monkey("monkey_a", 0x9E37_79B9_7F4A_7C15, 700);
}

#[test]
fn random_use_never_breaks_it_b() {
    monkey("monkey_b", 0xD1B5_4A32_D192_ED03, 700);
}

#[test]
fn random_use_never_breaks_it_c() {
    monkey("monkey_c", 0x2545_F491_4F6C_DD1D, 700);
}

#[test]
fn drawing_tools_work_with_everything_shown() {
    let mut rig = Rig::new("tools");
    for l in &mut rig.app.state.overlays.layers {
        l.visible = true;
    }
    rig.app.state.features.layers_on.extend(FEATURES.iter().filter(|f| f.layer.is_some()).map(|f| f.id.to_owned()));
    for split in [false, true] {
        for scale in [ScaleMode::Auto, ScaleMode::Suburb, ScaleMode::Building] {
            rig.app.state.overlays.scale_mode = scale;
            for zoom in [8.0, 12.0, 14.0, 17.0] {
                rig.app.state.camera.zoom = zoom;
                for tool in [MapTool::Pan, MapTool::Select, MapTool::Measure, MapTool::PlaceAnchor, MapTool::DrawZone] {
                    rig.app.state.set_tool(tool);
                    rig.click(egui::pos2(600.0, 400.0));
                    rig.click(egui::pos2(800.0, 500.0));
                    rig.key(egui::Key::Escape);
                }
            }
        }
        if !split {
            rig.app.state.toggle_split();
        }
    }
}
