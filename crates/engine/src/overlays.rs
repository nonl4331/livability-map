use crate::anchors::TravelMode;
use crate::routing::ModeSet;
use serde::{Deserialize, Serialize};

/// Cartographic color ramp for the Livability Fill overlay.
/// Default is V1 Semantic 5-Band Traffic-Light (high-contrast on clean daylight map).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ColorPalette {
    /// `<50` Red `#DC2626`, `50–64` Orange `#EA580C`, `64–74` Amber `#EAB308`,
    /// `74–84` Green `#16A34A`, `85+` Deep Emerald `#047857`.
    #[default]
    Semantic5Band,
    /// Diverging around user's Pass Bar (terracotta below, slate-teal/emerald above).
    DivergingPassFail,
    /// Swiss monochrome Cobalt Ink ramp (white -> deep cobalt).
    SingleHueCobalt,
    /// Perceptually uniform Viridis (colorblind-safe).
    Viridis,
}

impl ColorPalette {
    pub fn id_f32(&self) -> f32 {
        match self {
            Self::Semantic5Band => 0.0,
            Self::DivergingPassFail => 1.0,
            Self::SingleHueCobalt => 2.0,
            Self::Viridis => 3.0,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Semantic5Band => "Semantic 5-Band (Red→Green)",
            Self::DivergingPassFail => "Diverging vs Pass Bar",
            Self::SingleHueCobalt => "Single-Hue Cobalt Ink",
            Self::Viridis => "Viridis (Colorblind-Safe)",
        }
    }

    /// CPU mirror of the WGSL ramps in `poly_overlay.wgsl`, used for the legend, badges and swatches
    /// so the chrome always matches what the map is actually drawing.
    pub fn rgb(&self, score_0_1: f32, pass_bar_0_1: f32) -> [u8; 3] {
        match self {
            Self::Semantic5Band => semantic_5band_rgb(score_0_1),
            Self::DivergingPassFail => {
                let t = (score_0_1 - pass_bar_0_1) / DIVERGING_HALF_SPAN;
                const MID: [f32; 3] = [0.92, 0.90, 0.84];
                if t < 0.0 {
                    mix_rgb(MID, [0.78, 0.22, 0.18], -t)
                } else {
                    mix_rgb(MID, [0.05, 0.50, 0.38], t)
                }
            }
            Self::SingleHueCobalt => ramp_rgb(
                &[[0.93, 0.95, 0.97], [0.48, 0.67, 0.88], [0.11, 0.31, 0.72]],
                sequential_t(score_0_1),
            ),
            Self::Viridis => ramp_rgb(
                &[
                    [0.267, 0.005, 0.329],
                    [0.229, 0.322, 0.545],
                    [0.128, 0.566, 0.551],
                    [0.369, 0.789, 0.383],
                    [0.993, 0.906, 0.144],
                ],
                sequential_t(score_0_1),
            ),
        }
    }

    pub fn all() -> [Self; 4] {
        [
            Self::Semantic5Band,
            Self::DivergingPassFail,
            Self::SingleHueCobalt,
            Self::Viridis,
        ]
    }
}

/// Active spatial resolution mode for the Livability Fill overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ScaleMode {
    /// Auto-switches from Suburb polygons (`z < 14.5`) to Individual Buildings (`z >= 14.5`).
    #[default]
    Auto,
    Suburb,
    Building,
}

impl ScaleMode {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Auto => "Auto (Suburb ↔ Building)",
            Self::Suburb => "1:30,000 Suburb",
            Self::Building => "1:2,500 Building",
        }
    }

    pub fn resolve(&self, zoom: f64) -> ResolvedScale {
        match self {
            Self::Auto => {
                if zoom >= 14.5 {
                    ResolvedScale::Building
                } else {
                    ResolvedScale::Suburb
                }
            }
            Self::Suburb => ResolvedScale::Suburb,
            Self::Building => ResolvedScale::Building,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedScale {
    Suburb,
    Building,
}

/// Semantic real-geography overlay kinds (no meaningless visual hexagon grids).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OverlayKind {
    LivabilityFill,
    TransitIsochrone,
    LandmarkDistanceBand,
    NoiseCorridor,
    FloodOverlay,
    TransitNetwork,
    BusNetwork,
    Supermarkets,
    UserAnnotations,
    FreshnessDiagnostic,
    CustomGeoJson { layer_id: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverlayLayer {
    pub id: String,
    pub name: String,
    pub subtitle: String,
    pub kind: OverlayKind,
    pub visible: bool,
    pub opacity: f32,
    pub expanded: bool,
}

/// What the travel-time layer shows. Only affects the map, never a score.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TravelView {
    /// Shade the whole map by travel time instead of livability.
    pub shade: bool,
    pub by: TravelMode,
    /// Vehicles a transit trip may use.
    pub using: ModeSet,
    /// Trips longer than this are left blank.
    pub limit_min: f32,
    /// Anchor to travel to; the first enabled one if this is unset or gone.
    pub anchor_id: Option<String>,
}

impl Default for TravelView {
    fn default() -> Self {
        Self { shade: false, by: TravelMode::Transit, using: ModeSet::ALL, limit_min: 60.0, anchor_id: None }
    }
}

impl TravelView {
    /// Contour lines at every quarter hour up to the limit.
    pub fn contour_minutes(&self) -> impl Iterator<Item = f32> + use<> {
        (1..=(self.limit_min / 15.0) as u32).map(|i| i as f32 * 15.0)
    }
}

/// User-configurable ordered stack of real-geography map overlays.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverlayStack {
    /// Master switch for `[Map Only | Overlays]` toolbar toggle.
    pub overlays_enabled: bool,
    pub palette: ColorPalette,
    pub scale_mode: ScaleMode,
    /// Pass threshold (`0..=100`) highlighted in Diverging mode & Inspector badges.
    pub pass_bar: f32,
    pub show_polygon_outlines: bool,
    pub show_suburb_labels: bool,
    #[serde(default)]
    pub travel: TravelView,
    /// Shade by this one measurement instead of the whole score.
    #[serde(default)]
    pub metric: Option<String>,
    pub layers: Vec<OverlayLayer>,
}

impl Default for OverlayStack {
    fn default() -> Self {
        Self {
            overlays_enabled: true,
            palette: ColorPalette::Semantic5Band,
            scale_mode: ScaleMode::Auto,
            pass_bar: 70.0,
            show_polygon_outlines: true,
            show_suburb_labels: true,
            travel: TravelView::default(),
            metric: None,
            // Listed top to bottom, exactly as drawn: fills sit under the line work.
            layers: vec![
                OverlayLayer {
                    id: "user_annotations".into(),
                    name: "User Pins & Zones".into(),
                    subtitle: "Bookmarks / Avoid".into(),
                    kind: OverlayKind::UserAnnotations,
                    visible: true,
                    opacity: 0.90,
                    expanded: false,
                },
                OverlayLayer {
                    id: "transit_isochrone".into(),
                    name: "Travel Time".into(),
                    subtitle: "Lines every 15 min".into(),
                    kind: OverlayKind::TransitIsochrone,
                    visible: true,
                    opacity: 0.85,
                    expanded: false,
                },
                OverlayLayer {
                    id: "landmark_bands".into(),
                    name: "Landmark Bands".into(),
                    subtitle: "Rings around landmarks".into(),
                    kind: OverlayKind::LandmarkDistanceBand,
                    visible: true,
                    opacity: 0.80,
                    expanded: false,
                },
                OverlayLayer {
                    id: "supermarkets".into(),
                    name: "Supermarkets".into(),
                    subtitle: "Appear zoomed in".into(),
                    kind: OverlayKind::Supermarkets,
                    visible: true,
                    opacity: 0.90,
                    expanded: false,
                },
                OverlayLayer {
                    id: "transit_network".into(),
                    name: "Train & Tram Lines".into(),
                    subtitle: "Stops appear zoomed in".into(),
                    kind: OverlayKind::TransitNetwork,
                    visible: true,
                    opacity: 0.78,
                    expanded: false,
                },
                OverlayLayer {
                    id: "bus_network".into(),
                    name: "Bus Routes".into(),
                    subtitle: "Stops appear zoomed in".into(),
                    kind: OverlayKind::BusNetwork,
                    visible: false,
                    opacity: 0.70,
                    expanded: false,
                },
                OverlayLayer {
                    id: "noise_corridor".into(),
                    name: "Noise Corridor".into(),
                    subtitle: "> 65 dB arterials".into(),
                    kind: OverlayKind::NoiseCorridor,
                    visible: true,
                    opacity: 0.85,
                    expanded: false,
                },
                OverlayLayer {
                    id: "flood_overlay".into(),
                    name: "Flood Overlays".into(),
                    subtitle: "Diagonal hatch".into(),
                    kind: OverlayKind::FloodOverlay,
                    visible: false,
                    opacity: 0.70,
                    expanded: false,
                },
                OverlayLayer {
                    id: "livability_fill".into(),
                    name: "Livability Fill".into(),
                    subtitle: "Suburbs / Buildings".into(),
                    kind: OverlayKind::LivabilityFill,
                    visible: true,
                    opacity: 0.62,
                    expanded: true,
                },
                OverlayLayer {
                    id: "freshness_diag".into(),
                    name: "Data Freshness Audit".into(),
                    subtitle: "Staleness diagnostic".into(),
                    kind: OverlayKind::FreshnessDiagnostic,
                    visible: false,
                    opacity: 0.55,
                    expanded: false,
                },
            ],
        }
    }
}

impl OverlayStack {
    pub fn is_visible(&self, kind: &OverlayKind) -> bool {
        if !self.overlays_enabled {
            return false;
        }
        self.layers
            .iter()
            .any(|l| &l.kind == kind && l.visible)
    }

    /// Is the map shaded by travel time rather than livability?
    pub fn shades_travel_time(&self) -> bool {
        self.travel.shade && self.is_visible(&OverlayKind::TransitIsochrone)
    }

    /// Shade by one measurement, or go back to the score if it already is.
    pub fn toggle_metric(&mut self, id: &str) {
        if self.metric.as_deref() == Some(id) {
            self.metric = None;
        } else {
            self.set_shade_travel_time(false);
            self.metric = Some(id.to_owned());
        }
    }

    /// Choose between the two; picking travel time also switches its layer on.
    pub fn set_shade_travel_time(&mut self, on: bool) {
        self.travel.shade = on;
        for l in &mut self.layers {
            if l.kind == (if on { OverlayKind::TransitIsochrone } else { OverlayKind::LivabilityFill }) {
                l.visible = true;
            }
        }
    }

    pub fn opacity_of(&self, kind: &OverlayKind) -> f32 {
        self.layers
            .iter()
            .find(|l| &l.kind == kind)
            .map(|l| l.opacity)
            .unwrap_or(0.6)
    }

    pub fn move_up(&mut self, idx: usize) {
        if idx > 0 && idx < self.layers.len() {
            self.layers.swap(idx, idx - 1);
        }
    }

    pub fn move_down(&mut self, idx: usize) {
        if idx + 1 < self.layers.len() {
            self.layers.swap(idx, idx + 1);
        }
    }

    /// Re-apply a persisted stack: keep the user's order and settings, but refresh names from the
    /// current build, add layers that did not exist when it was saved, and drop custom layers
    /// (the caller re-adds the ones that still exist in the region database).
    pub fn restore(saved: Self, custom: &[(String, String)]) -> Self {
        let defaults = Self::default().layers;
        let mut out = saved;
        out.layers.retain(|l| match &l.kind {
            OverlayKind::CustomGeoJson { layer_id } => custom.iter().any(|(id, _)| id == layer_id),
            kind => defaults.iter().any(|d| &d.kind == kind),
        });
        // A layer new to this build goes below the one it follows in the default order.
        let mut above: Option<OverlayKind> = None;
        for d in defaults {
            let kind = d.kind.clone();
            if let Some(l) = out.layers.iter_mut().find(|l| l.kind == d.kind) {
                l.name = d.name;
                l.subtitle = d.subtitle;
            } else {
                let at = above.and_then(|k| out.layers.iter().position(|l| l.kind == k)).map_or(0, |i| i + 1);
                out.layers.insert(at, d);
            }
            above = Some(kind);
        }
        for (id, name) in custom {
            out.add_custom_layer(id.clone(), name.clone());
        }
        out
    }

    pub fn add_custom_layer(&mut self, layer_id: String, name: String) {
        if self.layers.iter().any(|l| l.id == layer_id) {
            return;
        }
        // On top, so a freshly imported layer is visible straight away.
        self.layers.insert(0, OverlayLayer {
            id: layer_id.clone(),
            name,
            subtitle: "Custom GeoJSON".into(),
            kind: OverlayKind::CustomGeoJson { layer_id },
            visible: true,
            opacity: 0.75,
            expanded: false,
        });
    }
}

/// Score range the sequential ramps (Cobalt, Viridis) are stretched over. Real scores cluster in
/// 40–80, so ramping across the full 0–100 made neighbouring suburbs indistinguishable.
pub const SEQUENTIAL_RANGE: (f32, f32) = (0.30, 0.90);
/// Distance from the pass bar at which the diverging ramp saturates.
pub const DIVERGING_HALF_SPAN: f32 = 0.15;
/// `A − B` difference (in score units) at which the Profile Diff ramp saturates.
pub const DIFF_HALF_SPAN: f32 = 0.20;

fn sequential_t(score: f32) -> f32 {
    ((score - SEQUENTIAL_RANGE.0) / (SEQUENTIAL_RANGE.1 - SEQUENTIAL_RANGE.0)).clamp(0.0, 1.0)
}

fn mix_rgb(a: [f32; 3], b: [f32; 3], t: f32) -> [u8; 3] {
    let t = t.clamp(0.0, 1.0);
    std::array::from_fn(|i| ((a[i] + (b[i] - a[i]) * t) * 255.0).round() as u8)
}

fn ramp_rgb(stops: &[[f32; 3]], t: f32) -> [u8; 3] {
    let x = t.clamp(0.0, 1.0) * (stops.len() - 1) as f32;
    let i = (x as usize).min(stops.len() - 2);
    mix_rgb(stops[i], stops[i + 1], x - i as f32)
}

/// Profile Diff ramp. `encoded` is `0.5 + (A − B)`: red favours B, blue favours A.
pub fn profile_diff_rgb(encoded: f32) -> [u8; 3] {
    let t = (encoded - 0.5) / DIFF_HALF_SPAN;
    const TIE: [f32; 3] = [0.90, 0.90, 0.87];
    if t < 0.0 {
        mix_rgb(TIE, [0.80, 0.18, 0.18], -t)
    } else {
        mix_rgb(TIE, [0.12, 0.35, 0.82], t)
    }
}

/// CPU helper mirroring the WGSL `Semantic5Band` ramp for UI swatches and inspector badges.
pub fn semantic_5band_rgb(score_0_1: f32) -> [u8; 3] {
    let s = (score_0_1 * 100.0).clamp(0.0, 100.0);
    if s < 50.0 {
        [0xDC, 0x26, 0x26] // Red
    } else if s < 64.0 {
        [0xEA, 0x58, 0x0C] // Orange
    } else if s < 74.0 {
        [0xEA, 0xB3, 0x08] // Amber
    } else if s < 84.0 {
        [0x16, 0xA3, 0x4A] // Green
    } else {
        [0x04, 0x78, 0x57] // Deep Emerald
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_puts_a_new_layer_where_it_belongs() {
        let mut saved = OverlayStack::default();
        saved.layers.retain(|l| l.kind != OverlayKind::BusNetwork);
        let kinds: Vec<_> = OverlayStack::restore(saved, &[]).layers.into_iter().map(|l| l.kind).collect();
        let at = |k: OverlayKind| kinds.iter().position(|x| *x == k).unwrap();
        assert_eq!(at(OverlayKind::BusNetwork), at(OverlayKind::TransitNetwork) + 1);
        assert!(at(OverlayKind::BusNetwork) < at(OverlayKind::LivabilityFill));
    }

    #[test]
    fn a_stack_saved_before_the_travel_map_still_loads() {
        let mut json = serde_json::to_value(OverlayStack::default()).unwrap();
        let map = json.as_object_mut().unwrap();
        map.remove("travel");
        map.insert("isochrone_thresholds_min".into(), serde_json::json!([15, 30, 45]));
        map["layers"].as_array_mut().unwrap().retain(|l| l["id"] != "supermarkets");
        let mut stack = OverlayStack::restore(serde_json::from_value(json).unwrap(), &[]);
        assert_eq!(stack.travel, TravelView::default());
        assert!(stack.is_visible(&OverlayKind::Supermarkets));
        assert!(!stack.shades_travel_time());
        stack.set_shade_travel_time(true);
        assert!(stack.shades_travel_time());
        assert_eq!(stack.travel.contour_minutes().collect::<Vec<_>>(), [15.0, 30.0, 45.0, 60.0]);
    }

    #[test]
    fn restore_keeps_order_and_drops_missing_custom_layers() {
        let mut saved = OverlayStack::default();
        saved.add_custom_layer("gone".into(), "Deleted".into());
        saved.add_custom_layer("kept".into(), "Kept".into());
        saved.move_down(1);
        saved.layers.retain(|l| l.kind != OverlayKind::FloodOverlay);
        let first = OverlayKind::CustomGeoJson { layer_id: "kept".into() };

        let restored = OverlayStack::restore(saved, &[("kept".into(), "Kept".into())]);
        assert_eq!(restored.layers[0].kind, first);
        assert!(restored.layers.iter().any(|l| l.id == "kept"));
        assert!(!restored.layers.iter().any(|l| l.id == "gone"));
        assert!(restored.layers.iter().any(|l| l.kind == OverlayKind::FloodOverlay));
    }

    #[test]
    fn diverging_and_diff_ramps_are_neutral_at_their_centre() {
        let mid = ColorPalette::DivergingPassFail.rgb(0.70, 0.70);
        assert_eq!(mid, [235, 230, 214]);
        assert_eq!(profile_diff_rgb(0.5), [230, 230, 222]);
    }
}
