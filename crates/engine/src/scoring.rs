use crate::anchors::{LandmarkRelation, PersonalAnchor, TravelMode};
use crate::buildings::BuildingLayer;
use crate::freshness::{FreshnessStatus, StaleMitigationPolicy};
use crate::geo::LatLon;
use crate::routing::{ModeSet, RaptorResult, TransitNetwork};
use crate::suburbs::{SuburbLayer, SuburbRecord};
use crate::user_store::{UserPolygon, UserPolygonRole};
use bytemuck::{Pod, Zeroable};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::OnceLock;

/// Aggregation strategy for combining weighted factor utilities.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum AggregationMode {
    /// Default locked v1 mode: Non-compensatory weighted geometric / power mean.
    /// `p == 0.0` is geometric mean; negative `p` penalizes weak scores harder.
    PowerMean { p: f32 },
    /// Optional compensatory weighted arithmetic mean.
    ArithmeticMean,
}

impl Default for AggregationMode {
    fn default() -> Self {
        Self::PowerMean { p: 0.0 }
    }
}

/// Optional Profile Diff / Compromise overlay mode for comparing two profiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ProfileCompareMode {
    #[default]
    Single,
    /// `min(A, B)` — best areas that satisfy BOTH people's minimum bar.
    CompromiseMin,
    /// `sqrt(A * B)` — balanced geometric compromise.
    CompromiseGeometric,
    /// `A - B` mapped to `[0, 1]` (`0.5` = neutral, `<0.5` favors B, `>0.5` favors A).
    DeltaAB,
}

impl ProfileCompareMode {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Single => "Single Profile",
            Self::CompromiseMin => "Compromise: min(A, B)",
            Self::CompromiseGeometric => "Compromise: √(A·B)",
            Self::DeltaAB => "Profile Diff: A − B",
        }
    }
}

/// Maps a raw metric value to a normalized utility score in `[0.0, 1.0]`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum ResponseCurve {
    LinearClamped { min: f32, max: f32, invert: bool },
    Decay { free_zone: f32, scale: f32, power: f32 },
    SweetSpotBand { low: f32, high: f32, falloff: f32 },
}

impl ResponseCurve {
    pub fn evaluate(&self, raw: f32) -> f32 {
        match *self {
            Self::LinearClamped { min, max, invert } => {
                let denom = (max - min).max(1e-6);
                let t = ((raw - min) / denom).clamp(0.0, 1.0);
                if invert { 1.0 - t } else { t }
            }
            Self::Decay {
                free_zone,
                scale,
                power,
            } => {
                let excess = (raw - free_zone).max(0.0);
                (-((excess / scale.max(1e-6)).powf(power))).exp().clamp(0.0, 1.0)
            }
            Self::SweetSpotBand { low, high, falloff } => {
                if raw >= low && raw <= high {
                    1.0
                } else {
                    let dist = if raw < low { low - raw } else { raw - high };
                    (-((dist / falloff.max(1e-6)).powi(2))).exp().clamp(0.0, 1.0)
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SpatialScale {
    Suburb,
    Building,
    Dynamic,
}

impl SpatialScale {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Suburb => "Suburb",
            Self::Building => "Building",
            Self::Dynamic => "Dynamic",
        }
    }
}

/// Built-in Melbourne domain factor definitions mapped to real Suburb / Building attributes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FactorMetric {
    MedianRent2Br,
    CrimeSafety,
    Walkability,
    TreeCanopy,
    QuietnessNoise,
    Amenities,
    Schools,
    TransitStopWalk,
    SupermarketWalk,
}

impl FactorMetric {
    /// True when the values are the built-in suburb figures rather than downloaded data.
    pub fn is_estimate(self) -> bool {
        !matches!(self, Self::QuietnessNoise | Self::TransitStopWalk | Self::SupermarketWalk)
    }
}

/// Provenance shown for the built-in suburb figures.
const ESTIMATE_SOURCE: &str = "built-in estimate";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FactorConfig {
    pub id: String,
    pub metric: FactorMetric,
    pub dataset_id: String,
    pub name: String,
    pub category: String,
    pub unit: String,
    pub native_scale: SpatialScale,
    pub weight: f32,
    pub enabled: bool,
    pub curve: ResponseCurve,
    pub hard_min: Option<f32>,
    pub hard_max: Option<f32>,
    pub freshness: FreshnessStatus,
}

/// Walk to the nearest Coles, Woolworths, Aldi or IGA. Full marks within 400 m (five minutes),
/// about 70 at 800 m, and little beyond 2 km.
fn supermarket_factor() -> FactorConfig {
    FactorConfig {
        id: "supermarket".into(),
        metric: FactorMetric::SupermarketWalk,
        dataset_id: "osm_melbourne".into(),
        name: "Supermarket Walk".into(),
        category: "Access".into(),
        unit: "m".into(),
        native_scale: SpatialScale::Building,
        weight: 0.14,
        enabled: true,
        curve: ResponseCurve::Decay { free_zone: 400.0, scale: 900.0, power: 1.3 },
        hard_min: None,
        hard_max: None,
        freshness: FreshnessStatus::Fresh,
    }
}

/// Complete, serializable & shareable user livability profile (`.livability.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoringProfile {
    pub id: String,
    pub name: String,
    pub aggregation: AggregationMode,
    pub stale_mitigation: StaleMitigationPolicy,
    /// Hard dealbreaker: exclude buildings/suburbs in LSIO flood overlay.
    pub exclude_flood_overlay: bool,
    /// Read from profiles saved before the two noise limits were merged; see
    /// [`Self::merge_legacy_noise_limit`].
    #[serde(default, rename = "max_building_noise_db", skip_serializing)]
    legacy_building_noise_db: Option<f32>,
    /// Optional solo factor index to inspect one factor directly on the map.
    pub solo_factor: Option<usize>,
    pub factors: Vec<FactorConfig>,
    pub anchors: Vec<PersonalAnchor>,
    pub landmark_relations: Vec<LandmarkRelation>,
}

impl ScoringProfile {
    pub fn melbourne_balanced() -> Self {
        Self {
            id: "melb_balanced".into(),
            name: "Melbourne Balanced".into(),
            aggregation: AggregationMode::default(),
            stale_mitigation: StaleMitigationPolicy::WarnOnly,
            exclude_flood_overlay: true,
            legacy_building_noise_db: None,
            solo_factor: None,
            factors: vec![
                FactorConfig {
                    id: "walkability".into(),
                    metric: FactorMetric::Walkability,
                    dataset_id: "osm_melbourne".into(),
                    name: "Walkability & Streets".into(),
                    category: "Access".into(),
                    unit: "idx".into(),
                    native_scale: SpatialScale::Suburb,
                    weight: 0.18,
                    enabled: true,
                    curve: ResponseCurve::LinearClamped { min: 55.0, max: 98.0, invert: false },
                    hard_min: None,
                    hard_max: None,
                    freshness: FreshnessStatus::Fresh,
                },
                FactorConfig {
                    id: "quiet_noise".into(),
                    metric: FactorMetric::QuietnessNoise,
                    dataset_id: "osm_melbourne".into(),
                    name: "Acoustic Quietness".into(),
                    category: "Environment".into(),
                    unit: "dB".into(),
                    native_scale: SpatialScale::Building,
                    weight: 0.18,
                    enabled: true,
                    curve: ResponseCurve::LinearClamped { min: 48.0, max: 74.0, invert: true },
                    hard_min: None,
                    hard_max: Some(72.0),
                    freshness: FreshnessStatus::Fresh,
                },
                FactorConfig {
                    id: "rent_2br".into(),
                    metric: FactorMetric::MedianRent2Br,
                    dataset_id: "dffh_rents".into(),
                    name: "Affordability (2BR Rent)".into(),
                    category: "Housing".into(),
                    unit: "$/wk".into(),
                    native_scale: SpatialScale::Suburb,
                    weight: 0.16,
                    enabled: true,
                    curve: ResponseCurve::LinearClamped { min: 500.0, max: 760.0, invert: true },
                    hard_min: None,
                    hard_max: Some(750.0),
                    freshness: FreshnessStatus::Fresh,
                },
                FactorConfig {
                    id: "crime_safety".into(),
                    metric: FactorMetric::CrimeSafety,
                    dataset_id: "csa_crime".into(),
                    name: "Safety (Low Crime)".into(),
                    category: "Safety".into(),
                    unit: "/100k".into(),
                    native_scale: SpatialScale::Suburb,
                    weight: 0.16,
                    enabled: true,
                    curve: ResponseCurve::LinearClamped { min: 3500.0, max: 13500.0, invert: true },
                    hard_min: None,
                    hard_max: None,
                    freshness: FreshnessStatus::Aging { age_days: 78 },
                },
                FactorConfig {
                    id: "tree_canopy".into(),
                    metric: FactorMetric::TreeCanopy,
                    dataset_id: "deeca_canopy".into(),
                    name: "Tree Canopy & Greenery".into(),
                    category: "Environment".into(),
                    unit: "%".into(),
                    native_scale: SpatialScale::Suburb,
                    weight: 0.12,
                    enabled: true,
                    curve: ResponseCurve::LinearClamped { min: 10.0, max: 42.0, invert: false },
                    hard_min: None,
                    hard_max: None,
                    freshness: FreshnessStatus::Fresh,
                },
                FactorConfig {
                    id: "amenities".into(),
                    metric: FactorMetric::Amenities,
                    dataset_id: "osm_melbourne".into(),
                    name: "Cafes, Parks & Groceries".into(),
                    category: "Lifestyle".into(),
                    unit: "idx".into(),
                    native_scale: SpatialScale::Suburb,
                    weight: 0.12,
                    enabled: true,
                    curve: ResponseCurve::LinearClamped { min: 65.0, max: 98.0, invert: false },
                    hard_min: None,
                    hard_max: None,
                    freshness: FreshnessStatus::Fresh,
                },
                FactorConfig {
                    id: "schools".into(),
                    metric: FactorMetric::Schools,
                    dataset_id: "abs_census".into(),
                    name: "School Catchments".into(),
                    category: "Education".into(),
                    unit: "idx".into(),
                    native_scale: SpatialScale::Suburb,
                    weight: 0.08,
                    enabled: true,
                    curve: ResponseCurve::LinearClamped { min: 70.0, max: 96.0, invert: false },
                    hard_min: None,
                    hard_max: None,
                    freshness: FreshnessStatus::Fresh,
                },
                supermarket_factor(),
            ],
            anchors: vec![PersonalAnchor::default_melbourne_work()],
            landmark_relations: LandmarkRelation::default_melbourne_relations(),
        }
    }

    pub fn quiet_leafy_family() -> Self {
        let mut p = Self::melbourne_balanced();
        p.id = "melb_quiet_family".into();
        p.name = "Quiet Leafy Family".into();
        for f in &mut p.factors {
            match f.metric {
                FactorMetric::QuietnessNoise => {
                    f.weight = 0.25;
                    f.hard_max = Some(64.0);
                }
                FactorMetric::CrimeSafety => {
                    f.weight = 0.24;
                    f.hard_max = Some(7200.0);
                }
                FactorMetric::TreeCanopy => f.weight = 0.22,
                FactorMetric::Schools => f.weight = 0.20,
                FactorMetric::Walkability => f.weight = 0.08,
                FactorMetric::Amenities => f.weight = 0.08,
                FactorMetric::MedianRent2Br => {
                    f.weight = 0.08;
                    f.hard_max = None;
                }
                _ => {}
            }
        }
        p
    }

    pub fn car_free_inner_walker() -> Self {
        let mut p = Self::melbourne_balanced();
        p.id = "melb_car_free".into();
        p.name = "Car-Free Inner Walker".into();
        for f in &mut p.factors {
            match f.metric {
                FactorMetric::Walkability => {
                    f.weight = 0.28;
                    f.hard_min = Some(84.0);
                }
                FactorMetric::Amenities => f.weight = 0.24,
                FactorMetric::QuietnessNoise => f.weight = 0.14,
                FactorMetric::MedianRent2Br => f.weight = 0.12,
                FactorMetric::CrimeSafety => f.weight = 0.10,
                FactorMetric::TreeCanopy => f.weight = 0.10,
                FactorMetric::Schools => f.enabled = false,
                FactorMetric::SupermarketWalk => f.weight = 0.24,
                _ => {}
            }
        }
        if let Some(a) = p.anchors.first_mut() {
            a.max_minutes = Some(26.0);
            a.weight = 0.35;
        }
        p
    }

    pub fn budget_first_home() -> Self {
        let mut p = Self::melbourne_balanced();
        p.id = "melb_budget".into();
        p.name = "Budget First-Home / Renter".into();
        for f in &mut p.factors {
            match f.metric {
                FactorMetric::MedianRent2Br => {
                    f.weight = 0.36;
                    f.hard_max = Some(625.0);
                }
                FactorMetric::CrimeSafety => f.weight = 0.16,
                FactorMetric::Walkability => f.weight = 0.16,
                FactorMetric::QuietnessNoise => f.weight = 0.14,
                FactorMetric::Amenities => f.weight = 0.12,
                FactorMetric::TreeCanopy => f.weight = 0.08,
                FactorMetric::Schools => f.weight = 0.08,
                _ => {}
            }
        }
        p
    }

    pub fn builtin_presets() -> Vec<Self> {
        vec![
            Self::melbourne_balanced(),
            Self::quiet_leafy_family(),
            Self::car_free_inner_walker(),
            Self::budget_first_home(),
        ]
    }

    /// Bring a profile saved by an earlier version up to date.
    pub fn upgrade(&mut self) {
        self.merge_legacy_noise_limit();
        if !self.factors.iter().any(|f| f.metric == FactorMetric::SupermarketWalk) {
            // At the end, because Solo and failure flags refer to factors by position.
            self.factors.push(supermarket_factor());
        }
    }

    /// Fold the old separate building limit into the Acoustic Quietness limit, keeping the stricter.
    fn merge_legacy_noise_limit(&mut self) {
        if let Some(old) = self.legacy_building_noise_db.take()
            && let Some(f) = self.factors.iter_mut().find(|f| f.metric == FactorMetric::QuietnessNoise)
        {
            f.hard_max = Some(f.hard_max.map_or(old, |cur| cur.min(old)));
        }
    }

    /// The furthest acceptable walk to a supermarket, if there is a limit.
    fn supermarket_limit_m(&self) -> Option<f32> {
        self.supermarket().and_then(|f| f.hard_max)
    }

    fn supermarket(&self) -> Option<&FactorConfig> {
        self.factors.iter().find(|f| f.metric == FactorMetric::SupermarketWalk && f.enabled)
    }

    /// The one noise limit: suburb average at suburb scale, the building's own noise at building scale.
    fn noise_limit_db(&self) -> Option<f32> {
        self.factors
            .iter()
            .find(|f| f.metric == FactorMetric::QuietnessNoise && f.enabled)
            .and_then(|f| f.hard_max)
    }

    /// Propagate live dataset freshness statuses from `melbourne.db` onto factors.
    pub fn apply_dataset_freshness(&mut self, by_dataset: &HashMap<String, FreshnessStatus>) {
        for f in &mut self.factors {
            if f.metric.is_estimate() {
                f.freshness = FreshnessStatus::Estimate;
            } else if let Some(st) = by_dataset.get(&f.dataset_id) {
                f.freshness = st.clone();
            }
        }
    }

    pub fn worst_freshness_severity(&self) -> u8 {
        self.factors
            .iter()
            .filter(|f| f.enabled)
            .map(|f| f.freshness.severity())
            .max()
            .unwrap_or(0)
    }
}

/// GPU-uploadable per-polygon score (`8 bytes`, matches `poly_overlay.wgsl`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct CellScoreVisual {
    /// Final score in `[0.0, 1.0]`.
    pub score: f32,
    /// Bitmask of failed hard constraints (`0` = passes all dealbreakers).
    pub failed_mask: u32,
}

impl CellScoreVisual {
    const NO_DATA_BIT: u32 = 1 << 31;

    /// Drawn grey: the figure being shown does not exist here (`poly_overlay.wgsl`: NO_DATA).
    const NO_DATA: Self = Self { score: 0.5, failed_mask: Self::NO_DATA_BIT };

    pub fn is_no_data(&self) -> bool {
        self.failed_mask & Self::NO_DATA_BIT != 0
    }

    /// Fails at least one dealbreaker.
    pub fn is_failed(&self) -> bool {
        self.failed_mask & !Self::NO_DATA_BIT != 0
    }
}

/// Detailed factor row for the Swiss-GIS Inspector table.
#[derive(Debug, Clone)]
pub struct InspectorRow {
    pub label: String,
    pub raw_display: String,
    pub score_100: f32,
    pub scale_tag: &'static str,
    pub provenance: String,
    pub freshness: FreshnessStatus,
    pub failed: bool,
}

/// Complete explainable breakdown for a selected Suburb or Building.
#[derive(Debug, Clone)]
pub struct ScoreBreakdown {
    pub total_score_100: f32,
    pub failed_reasons: Vec<String>,
    pub building_rows: Vec<InspectorRow>,
    pub context_rows: Vec<InspectorRow>,
    pub commute_summary: Option<String>,
    pub user_zone_note: Option<String>,
}

impl ScoreBreakdown {
    /// Give rows that cite a tracked dataset that dataset's real freshness.
    pub fn apply_dataset_freshness(&mut self, by_dataset: &HashMap<String, FreshnessStatus>) {
        for r in self.building_rows.iter_mut().chain(&mut self.context_rows) {
            if let Some(st) = by_dataset.get(&r.provenance) {
                r.freshness = st.clone();
            }
        }
    }
}

/// Precomputed RAPTOR results for all enabled Personal Anchors in a profile.
pub struct AnchorRoutingCache {
    pub raptors: Vec<RaptorResult>,
    /// Minutes from each anchor to each building, filled on first use. Weights do not affect them,
    /// so dragging a slider reuses them. Tagged with the building list they belong to.
    building_minutes: OnceLock<(usize, usize, Vec<Vec<f32>>)>,
    /// The same for suburbs: the median over each one's sample addresses.
    suburb_minutes: OnceLock<(usize, usize, Vec<Vec<f32>>)>,
}

impl AnchorRoutingCache {
    pub fn compute(profile: &ScoringProfile, transit: &TransitNetwork) -> Self {
        let raptors = profile
            .anchors
            .iter()
            .map(|a| transit.compute_for_mode(a.coord, a.mode, ModeSet::ALL))
            .collect();
        Self::from_raptors(raptors)
    }

    pub fn from_raptors(raptors: Vec<RaptorResult>) -> Self {
        Self { raptors, building_minutes: OnceLock::new(), suburb_minutes: OnceLock::new() }
    }

    fn minutes_to_suburbs(
        &self,
        suburbs: &SuburbLayer,
        profile: &ScoringProfile,
        transit: &TransitNetwork,
    ) -> Cow<'_, [Vec<f32>]> {
        let compute = || -> Vec<Vec<f32>> {
            profile
                .anchors
                .iter()
                .zip(&self.raptors)
                .map(|(a, raptor)| {
                    suburbs.suburbs.par_iter().map(|s| suburb_minutes(s, a.mode, raptor, transit)).collect()
                })
                .collect()
        };
        let tag = (suburbs.suburbs.as_ptr() as usize, suburbs.len());
        let (ptr, len, minutes) = self.suburb_minutes.get_or_init(|| (tag.0, tag.1, compute()));
        if (*ptr, *len) == tag { Cow::Borrowed(minutes) } else { Cow::Owned(compute()) }
    }

    fn minutes_to_buildings(
        &self,
        buildings: &BuildingLayer,
        profile: &ScoringProfile,
        transit: &TransitNetwork,
    ) -> Cow<'_, [Vec<f32>]> {
        let compute = || -> Vec<Vec<f32>> {
            profile
                .anchors
                .iter()
                .zip(&self.raptors)
                .map(|(a, raptor)| {
                    if !a.enabled {
                        return Vec::new();
                    }
                    buildings
                        .buildings
                        .par_iter()
                        .enumerate()
                        .map(|(i, b)| transit.minutes_at(raptor, a.mode, b.centroid, buildings.link_of(i)))
                        .collect()
                })
                .collect()
        };
        let tag = (buildings.buildings.as_ptr() as usize, buildings.len());
        let (ptr, len, minutes) = self.building_minutes.get_or_init(|| (tag.0, tag.1, compute()));
        if (*ptr, *len) == tag { Cow::Borrowed(minutes) } else { Cow::Owned(compute()) }
    }
}

/// Typical trip from a suburb: the median over its sample addresses.
pub fn suburb_minutes(s: &SuburbRecord, mode: TravelMode, raptor: &RaptorResult, transit: &TransitNetwork) -> f32 {
    let mut all: Vec<f32> =
        s.samples.iter().map(|&pt| transit.minutes_for_mode(raptor, mode, pt)).collect();
    if all.is_empty() {
        return transit.minutes_for_mode(raptor, mode, s.centroid);
    }
    all.sort_by(f32::total_cmp);
    all[all.len() / 2]
}

/// `None` where the figure does not exist.
fn suburb_raw_metric(s: &SuburbRecord, metric: FactorMetric) -> Option<f32> {
    if metric.is_estimate() && !s.has_figures() {
        return None;
    }
    Some(match metric {
        FactorMetric::MedianRent2Br => s.median_rent_2br,
        FactorMetric::CrimeSafety => s.crime_per_100k,
        FactorMetric::Walkability => s.walkability_idx,
        FactorMetric::TreeCanopy => s.canopy_pct,
        FactorMetric::QuietnessNoise => s.avg_noise_db,
        FactorMetric::Amenities => s.amenity_density,
        FactorMetric::Schools => s.school_score,
        FactorMetric::TransitStopWalk => return None,
        FactorMetric::SupermarketWalk => return s.supermarket_walk_m,
    })
}

fn avoid_zone_failures(polygons: &[UserPolygon], pt: LatLon) -> Vec<String> {
    polygons
        .iter()
        .filter(|z| z.role == UserPolygonRole::AvoidExclude && z.contains(pt))
        .map(|z| format!("Inside avoid zone: {}", z.name))
        .collect()
}

/// One Inspector row per enabled landmark rule, evaluated at `pt`.
fn landmark_rows(profile: &ScoringProfile, pt: LatLon, scale_tag: &'static str) -> impl Iterator<Item = InspectorRow> {
    profile.landmark_relations.iter().filter(|r| r.enabled).map(move |r| {
        let (u, raw, failed) = r.evaluate(pt);
        let unit = match r.kind {
            crate::anchors::LandmarkRelationKind::BearingSector { .. } => "°",
            _ => " km",
        };
        InspectorRow {
            label: r.label.clone(),
            raw_display: format!("{raw:.1}{unit}"),
            score_100: u * 100.0,
            scale_tag,
            provenance: r.landmark_name.clone(),
            freshness: FreshnessStatus::Fresh,
            failed,
        }
    })
}

fn landmark_failures(profile: &ScoringProfile, pt: LatLon) -> Vec<String> {
    profile
        .landmark_relations
        .iter()
        .filter(|r| r.enabled && r.evaluate(pt).2)
        .map(|r| format!("Landmark rule: {}", r.label))
        .collect()
}

fn freshness_weight_scale(status: &FreshnessStatus, policy: StaleMitigationPolicy) -> f32 {
    match policy {
        StaleMitigationPolicy::WarnOnly => 1.0,
        StaleMitigationPolicy::ConfidenceDownWeight => match status.severity() {
            0 => 1.0,
            1 => 0.85,
            2 => 0.55,
            _ => 0.25,
        },
        StaleMitigationPolicy::AutoExclude => {
            if status.severity() >= 3 {
                0.0
            } else {
                1.0
            }
        }
    }
}

fn combine_weighted(items: &[(f32, f32)], mode: AggregationMode) -> f32 {
    let w_sum: f32 = items.iter().map(|(w, _)| *w).sum();
    if w_sum <= 1e-6 {
        return 0.5;
    }
    match mode {
        AggregationMode::ArithmeticMean => {
            let acc: f32 = items.iter().map(|(w, u)| (*w / w_sum) * u).sum();
            acc.clamp(0.0, 1.0)
        }
        AggregationMode::PowerMean { p } => {
            const EPS: f32 = 1e-3;
            if p.abs() < 1e-4 {
                let log_sum: f32 = items
                    .iter()
                    .map(|(w, u)| (*w / w_sum) * u.max(EPS).ln())
                    .sum();
                log_sum.exp().clamp(0.0, 1.0)
            } else {
                let acc: f32 = items
                    .iter()
                    .map(|(w, u)| (*w / w_sum) * u.max(EPS).powf(p))
                    .sum();
                acc.powf(1.0 / p).clamp(0.0, 1.0)
            }
        }
    }
}

fn apply_user_polygons(pt: LatLon, polygons: &[UserPolygon], score: &mut f32, failed_mask: &mut u32) -> Option<String> {
    let mut note = None;
    for up in polygons {
        if up.contains(pt) {
            match up.role {
                UserPolygonRole::Bookmark => {}
                UserPolygonRole::PreferredBonus => {
                    *score = (*score + up.score_delta / 100.0).clamp(0.0, 1.0);
                    note = Some(format!("+{} pts ({})", up.score_delta.round(), up.name));
                }
                UserPolygonRole::AvoidExclude => {
                    *failed_mask |= 1u32 << 30;
                    *score = (*score - 0.30).clamp(0.0, 1.0);
                    note = Some(format!("Excluded: {}", up.name));
                }
            }
        }
    }
    note
}

/// Evaluate all Melbourne suburbs in parallel via `rayon`.
pub fn evaluate_suburbs(
    suburbs: &SuburbLayer,
    profile: &ScoringProfile,
    transit: &TransitNetwork,
    routing_cache: &AnchorRoutingCache,
    user_polygons: &[UserPolygon],
) -> Vec<CellScoreVisual> {
    let commutes = routing_cache.minutes_to_suburbs(suburbs, profile, transit);
    (0..suburbs.len())
        .into_par_iter()
        .map(|idx| {
            let s = &suburbs.suburbs[idx];
            let mut failed_mask = 0u32;
            let mut terms: Vec<(f32, f32)> = Vec::with_capacity(14);

            for (fi, f) in profile.factors.iter().enumerate() {
                if !f.enabled {
                    continue;
                }
                let Some(raw) = suburb_raw_metric(s, f.metric) else { continue };
                if f.hard_min.is_some_and(|mn| raw < mn) || f.hard_max.is_some_and(|mx| raw > mx) {
                    failed_mask |= 1u32 << fi.min(23);
                }
                let w = f.weight * freshness_weight_scale(&f.freshness, profile.stale_mitigation);
                if w > 0.0 {
                    terms.push((w, f.curve.evaluate(raw)));
                }
            }

            if profile.exclude_flood_overlay && s.flood_exposure >= 0.30 {
                failed_mask |= 1u32 << 28;
            }

            // Personal Anchor commute scoring via RAPTOR
            for (ai, anchor) in profile.anchors.iter().enumerate() {
                if !anchor.enabled {
                    continue;
                }
                if let Some(minutes) = commutes.get(ai).map(|m| m[idx]) {
                    if anchor.violates_max(minutes) {
                        failed_mask |= 1u32 << 26;
                    }
                    terms.push((anchor.weight, anchor.utility_for_minutes(minutes)));
                }
            }

            // Landmark spatial relations
            for rel in &profile.landmark_relations {
                if !rel.enabled {
                    continue;
                }
                let (u, _, failed) = rel.evaluate(s.centroid);
                if failed {
                    failed_mask |= 1u32 << 27;
                }
                terms.push((rel.weight, u));
            }

            let mut score = if let Some(solo) = profile.solo_factor
                && solo < profile.factors.len()
            {
                let f = &profile.factors[solo];
                match suburb_raw_metric(s, f.metric) {
                    Some(raw) => f.curve.evaluate(raw),
                    None => return CellScoreVisual::NO_DATA,
                }
            } else {
                combine_weighted(&terms, profile.aggregation)
            };

            apply_user_polygons(s.centroid, user_polygons, &mut score, &mut failed_mask);

            CellScoreVisual { score, failed_mask }
        })
        .collect()
}

/// Share given to a building's own walk to the supermarket, scaling with the factor's slider.
fn building_supermarket_weight(profile: &ScoringProfile) -> f32 {
    profile.supermarket().map_or(0.0, |f| 0.28 * f.weight / 0.14)
}

/// Share of the building-local score given to arterial noise: 0.38 at the default 18% Acoustic
/// Quietness weight, scaling with that slider and dropping out when the factor is off.
fn building_noise_weight(profile: &ScoringProfile) -> f32 {
    profile
        .factors
        .iter()
        .find(|f| f.metric == FactorMetric::QuietnessNoise)
        .filter(|f| f.enabled)
        .map_or(0.0, |f| 0.38 * f.weight / 0.18)
}

/// The suburb whose figures a building inherits: its own, if there are figures for it.
pub fn figures_parent(buildings: &BuildingLayer, suburbs: &SuburbLayer, building: usize) -> Option<usize> {
    let parent = buildings.parent_suburb_indices.get(building).copied().flatten()?;
    suburbs.suburbs.get(parent)?.has_figures().then_some(parent)
}

/// Evaluate all individual buildings in parallel via `rayon` by blending hyper-local building
/// attributes (arterial noise, exact stop walk, LSIO flood) with enclosing suburb context. Outside the
/// suburbs that have figures, commute and landmark rules at the building stand in for that context.
pub fn evaluate_buildings(
    buildings: &BuildingLayer,
    suburbs: &SuburbLayer,
    profile: &ScoringProfile,
    transit: &TransitNetwork,
    routing_cache: &AnchorRoutingCache,
    user_polygons: &[UserPolygon],
) -> Vec<CellScoreVisual> {
    let noise_curve = ResponseCurve::LinearClamped {
        min: 46.0,
        max: 74.0,
        invert: true,
    };
    let stop_curve = ResponseCurve::Decay {
        free_zone: 120.0,
        scale: 420.0,
        power: 1.3,
    };
    // Inherited context must not include user zones: a zone over a suburb's centroid says nothing
    // about buildings outside it. Zones are applied once, at each building's own position.
    let suburb_scores = evaluate_suburbs(suburbs, profile, transit, routing_cache, &[]);
    // The suburb's typical noise and supermarket walk give way to the building's own.
    let replaced_bits = profile
        .factors
        .iter()
        .enumerate()
        .filter(|(_, f)| matches!(f.metric, FactorMetric::QuietnessNoise | FactorMetric::SupermarketWalk))
        .fold(0u32, |m, (i, _)| m | 1u32 << i.min(23));
    let noise_weight = building_noise_weight(profile);
    let noise_limit = profile.noise_limit_db();
    let market = profile.supermarket();
    let market_weight = building_supermarket_weight(profile);
    let commutes = routing_cache.minutes_to_buildings(buildings, profile, transit);

    (0..buildings.len())
        .into_par_iter()
        .map(|idx| {
            let b = &buildings.buildings[idx];
            let parent = figures_parent(buildings, suburbs, idx);
            let mut failed_mask = 0u32;
            if let Some(si) = parent {
                // Building-level truth replaces the suburb's flood, noise and commute flags.
                failed_mask =
                    suburb_scores[si].failed_mask & !(1u32 << 28 | 1u32 << 26 | replaced_bits);
                if profile.exclude_flood_overlay && b.flood_risk > 0.55 {
                    failed_mask |= 1u32 << 28;
                }
            }
            if noise_limit.is_some_and(|mx| b.arterial_noise_db > mx) {
                failed_mask |= 1u32 << 25;
            }

            if let (Some(limit), Some(m)) = (profile.supermarket_limit_m(), b.supermarket_walk_m)
                && m > limit
            {
                failed_mask |= 1u32 << 24;
            }

            let u_noise = noise_curve.evaluate(b.arterial_noise_db);
            let u_stop = stop_curve.evaluate(b.nearest_stop_walk_m);
            let u_flood = (1.0 - b.flood_risk).clamp(0.0, 1.0);

            // Exact door-to-anchor score for this building, across every enabled anchor (weighted),
            // replacing the suburb-centroid commute result.
            let (mut u_sum, mut w_sum) = (0.0f32, 0.0f32);
            for (anchor, minutes) in profile.anchors.iter().zip(commutes.iter()).filter(|(a, _)| a.enabled) {
                let minutes = minutes[idx];
                if anchor.violates_max(minutes) {
                    failed_mask |= 1u32 << 26;
                }
                u_sum += anchor.weight * anchor.utility_for_minutes(minutes);
                w_sum += anchor.weight;
            }

            let context_score = match parent {
                Some(si) => Some(suburb_scores[si].score),
                None => {
                    let mut terms: Vec<(f32, f32)> = Vec::with_capacity(4);
                    if w_sum > 1e-6 {
                        terms.push((w_sum, u_sum / w_sum));
                    }
                    for rel in profile.landmark_relations.iter().filter(|r| r.enabled) {
                        let (u, _, failed) = rel.evaluate(b.centroid);
                        if failed {
                            failed_mask |= 1u32 << 27;
                        }
                        terms.push((rel.weight, u));
                    }
                    (!terms.is_empty()).then(|| combine_weighted(&terms, profile.aggregation))
                }
            };

            let mut score = if let Some(solo) = profile.solo_factor
                && solo < profile.factors.len()
            {
                let f = &profile.factors[solo];
                match f.metric {
                    FactorMetric::QuietnessNoise => u_noise,
                    FactorMetric::TransitStopWalk => u_stop,
                    FactorMetric::SupermarketWalk => match b.supermarket_walk_m {
                        Some(m) => f.curve.evaluate(m),
                        None => return CellScoreVisual::NO_DATA,
                    },
                    _ => match parent.and_then(|si| suburb_raw_metric(&suburbs.suburbs[si], f.metric)) {
                        Some(raw) => f.curve.evaluate(raw),
                        None => return CellScoreVisual::NO_DATA,
                    },
                }
            } else {
                let has_anchor = w_sum > 1e-6;
                let local_terms = [
                    (noise_weight, u_noise),
                    (0.28, u_stop),
                    match (market, b.supermarket_walk_m) {
                        (Some(f), Some(m)) => (market_weight, f.curve.evaluate(m)),
                        _ => (0.0, 1.0),
                    },
                    // The built-in flood outlines only cover the inner suburbs.
                    (if parent.is_some() { 0.10 } else { 0.0 }, u_flood),
                    if has_anchor { (0.10, u_sum / w_sum) } else { (0.0, 1.0) },
                ];
                let local_score = combine_weighted(&local_terms, profile.aggregation);
                match context_score {
                    Some(c) => combine_weighted(&[(0.58, c), (0.42, local_score)], profile.aggregation),
                    None => local_score,
                }
            };

            apply_user_polygons(b.centroid, user_polygons, &mut score, &mut failed_mask);

            CellScoreVisual { score, failed_mask }
        })
        .collect()
}

/// Combine two score vectors according to `ProfileCompareMode` (Compromise or Diff).
pub fn combine_compare_scores(
    a: &[CellScoreVisual],
    b: &[CellScoreVisual],
    mode: ProfileCompareMode,
) -> Vec<CellScoreVisual> {
    a.iter()
        .zip(b.iter())
        .map(|(va, vb)| match mode {
            ProfileCompareMode::Single => *va,
            ProfileCompareMode::CompromiseMin => CellScoreVisual {
                score: va.score.min(vb.score),
                failed_mask: va.failed_mask | vb.failed_mask,
            },
            ProfileCompareMode::CompromiseGeometric => CellScoreVisual {
                score: (va.score.max(1e-4) * vb.score.max(1e-4)).sqrt().clamp(0.0, 1.0),
                failed_mask: va.failed_mask | vb.failed_mask,
            },
            ProfileCompareMode::DeltaAB => CellScoreVisual {
                // Map [-0.5, +0.5] delta to [0, 1] centered at 0.5
                score: (0.5 + (va.score - vb.score)).clamp(0.0, 1.0),
                failed_mask: 0,
            },
        })
        .collect()
}

fn commute_provenance(anchor: &PersonalAnchor, transit: &TransitNetwork) -> &'static str {
    match anchor.mode {
        crate::anchors::TravelMode::Transit if transit.has_timetable() => "PTV timetable, arrive 8-9 am",
        crate::anchors::TravelMode::Transit => "simplified network",
        _ if transit.streets().is_some() => "OpenStreetMap streets",
        _ => "distance estimate",
    }
}

fn suburb_provenance(suburb: &SuburbRecord, f: &FactorConfig) -> (String, FreshnessStatus) {
    match &suburb.figures_from {
        _ if !f.metric.is_estimate() && suburb.supermarket_walk_m.is_some() => {
            (f.dataset_id.clone(), FreshnessStatus::Fresh)
        }
        Some(from) if *from != suburb.name => (format!("estimate for {from}"), FreshnessStatus::Estimate),
        _ => (ESTIMATE_SOURCE.into(), FreshnessStatus::Estimate),
    }
}

/// Produce a full human-readable breakdown for the right-hand Swiss-GIS Inspector panel.
pub fn explain_suburb(
    suburb: &SuburbRecord,
    visual: CellScoreVisual,
    profile: &ScoringProfile,
    transit: &TransitNetwork,
    routing_cache: &AnchorRoutingCache,
    user_polygons: &[UserPolygon],
) -> ScoreBreakdown {
    let mut context_rows = Vec::new();
    let mut failed_reasons = Vec::new();

    for f in &profile.factors {
        if !f.enabled {
            continue;
        }
        let Some(raw) = suburb_raw_metric(suburb, f.metric) else { continue };
        let u = f.curve.evaluate(raw);
        let failed = f.hard_min.is_some_and(|mn| raw < mn) || f.hard_max.is_some_and(|mx| raw > mx);
        if failed {
            failed_reasons.push(format!("{} ({:.0} {}) outside dealbreaker", f.name, raw, f.unit));
        }
        let raw_display = match f.metric {
            FactorMetric::MedianRent2Br => format!("${:.0}/wk", raw),
            FactorMetric::CrimeSafety => format!("{:.0}/100k", raw),
            FactorMetric::TreeCanopy => format!("{:.0}%", raw),
            FactorMetric::QuietnessNoise => format!("{:.0} dB", raw),
            FactorMetric::SupermarketWalk => format!("{:.0} m", raw),
            _ => format!("{:.0} {}", raw, f.unit),
        };
        let (provenance, freshness) = suburb_provenance(suburb, f);
        context_rows.push(InspectorRow {
            label: f.name.clone(),
            raw_display,
            score_100: u * 100.0,
            scale_tag: "Suburb",
            provenance,
            freshness,
            failed,
        });
    }

    let mut commute_summary = None;
    for (ai, anchor) in profile.anchors.iter().enumerate() {
        if !anchor.enabled {
            continue;
        }
        if let Some(raptor) = routing_cache.raptors.get(ai) {
            // The trip shown is the one from the address whose time is typical of the suburb.
            let typical = suburb_minutes(suburb, anchor.mode, raptor, transit);
            let from = suburb
                .samples
                .iter()
                .copied()
                .find(|&pt| transit.minutes_for_mode(raptor, anchor.mode, pt) == typical)
                .unwrap_or(suburb.centroid);
            let itin = transit.travel_time_for_mode(raptor, anchor.mode, from);
            let failed = anchor.violates_max(itin.total_minutes);
            if failed {
                failed_reasons.push(format!(
                    "Commute to {} ({:.0}m > {:.0}m max)",
                    anchor.name,
                    itin.total_minutes,
                    anchor.max_minutes.unwrap_or(0.0)
                ));
            }
            if commute_summary.is_none() {
                commute_summary = Some(format!("{}: {}", anchor.name, itin.summary));
            }
            context_rows.insert(
                0,
                InspectorRow {
                    label: format!("Commute: {}", anchor.name),
                    raw_display: format!("{:.0} min", itin.total_minutes.round()),
                    score_100: anchor.utility_for_minutes(itin.total_minutes) * 100.0,
                    scale_tag: anchor.mode.label(),
                    provenance: commute_provenance(anchor, transit).into(),
                    freshness: FreshnessStatus::Fresh,
                    failed,
                },
            );
        }
    }

    context_rows.extend(landmark_rows(profile, suburb.centroid, "Suburb"));
    failed_reasons.extend(landmark_failures(profile, suburb.centroid));
    failed_reasons.extend(avoid_zone_failures(user_polygons, suburb.centroid));

    if profile.exclude_flood_overlay && suburb.flood_exposure >= 0.30 {
        failed_reasons.push(format!(
            "High LSIO flood exposure ({:.0}%)",
            suburb.flood_exposure * 100.0
        ));
    }

    let mut dummy_s = visual.score;
    let mut dummy_m = visual.failed_mask;
    let user_zone_note = apply_user_polygons(suburb.centroid, user_polygons, &mut dummy_s, &mut dummy_m);

    ScoreBreakdown {
        total_score_100: visual.score * 100.0,
        failed_reasons,
        building_rows: Vec::new(),
        context_rows,
        commute_summary,
        user_zone_note,
    }
}

/// Produce a split `BUILDING-SCALE` vs `INHERITED CONTEXT` breakdown for a clicked building!
pub fn explain_building(
    b: &crate::buildings::BuildingFootprint,
    parent_suburb: Option<&SuburbRecord>,
    visual: CellScoreVisual,
    profile: &ScoringProfile,
    transit: &TransitNetwork,
    routing_cache: &AnchorRoutingCache,
    user_polygons: &[UserPolygon],
) -> ScoreBreakdown {
    let noise_curve = ResponseCurve::LinearClamped {
        min: 46.0,
        max: 74.0,
        invert: true,
    };
    let stop_curve = ResponseCurve::Decay {
        free_zone: 120.0,
        scale: 420.0,
        power: 1.3,
    };

    let mut failed_reasons = Vec::new();
    let noise_limit = profile.noise_limit_db().filter(|mx| b.arterial_noise_db > *mx);
    let noise_fail = noise_limit.is_some();
    if let Some(mx) = noise_limit {
        failed_reasons.push(format!("Road noise {:.1} dB > {mx:.0} dB max", b.arterial_noise_db));
    }
    let flood_fail = parent_suburb.is_some() && profile.exclude_flood_overlay && b.flood_risk > 0.55;
    if flood_fail {
        failed_reasons.push("Inside LSIO Flood Overlay".into());
    }

    let mut building_rows = vec![
        InspectorRow {
            label: "Road Noise (modelled)".into(),
            raw_display: format!("{:.1} dB", b.arterial_noise_db),
            score_100: noise_curve.evaluate(b.arterial_noise_db) * 100.0,
            scale_tag: "Building",
            provenance: "osm_melbourne".into(),
            freshness: FreshnessStatus::Fresh,
            failed: noise_fail,
        },
        InspectorRow {
            label: "Nearest Transit Stop".into(),
            raw_display: format!("{:.0} m", b.nearest_stop_walk_m.round()),
            score_100: stop_curve.evaluate(b.nearest_stop_walk_m) * 100.0,
            scale_tag: "Building",
            provenance: b.nearest_stop_name.clone(),
            freshness: FreshnessStatus::Fresh,
            failed: false,
        },
    ];
    if let (Some(f), Some(m)) = (profile.supermarket(), b.supermarket_walk_m) {
        let failed = profile.supermarket_limit_m().is_some_and(|mx| m > mx);
        if failed {
            failed_reasons.push(format!("Supermarket {m:.0} m > {:.0} m max", f.hard_max.unwrap_or(0.0)));
        }
        building_rows.push(InspectorRow {
            label: "Nearest Supermarket".into(),
            raw_display: format!("{:.0} m", m.round()),
            score_100: f.curve.evaluate(m) * 100.0,
            scale_tag: "Building",
            provenance: b.supermarket_name.clone(),
            freshness: FreshnessStatus::Fresh,
            failed,
        });
    }
    // The built-in flood outlines only cover the inner suburbs; elsewhere "Clear" would be a guess.
    if parent_suburb.is_some() {
        building_rows.push(InspectorRow {
            label: "Flood Overlay (LSIO)".into(),
            raw_display: if b.flood_risk > 0.55 { "IN ZONE".into() } else { "Clear".into() },
            score_100: (1.0 - b.flood_risk) * 100.0,
            scale_tag: "Building",
            provenance: "built-in outline".into(),
            freshness: FreshnessStatus::Fresh,
            failed: flood_fail,
        });
    }

    let mut commute_summary = None;
    for (ai, anchor) in profile.anchors.iter().enumerate() {
        if !anchor.enabled {
            continue;
        }
        if let Some(raptor) = routing_cache.raptors.get(ai) {
            let itin = transit.travel_time_for_mode(raptor, anchor.mode, b.centroid);
            let failed = anchor.violates_max(itin.total_minutes);
            if failed {
                failed_reasons.push(format!(
                    "{}: {:.0}m > {:.0}m",
                    anchor.name,
                    itin.total_minutes,
                    anchor.max_minutes.unwrap_or(0.0)
                ));
            }
            if commute_summary.is_none() {
                commute_summary = Some(itin.summary.clone());
            }
            building_rows.insert(
                0,
                InspectorRow {
                    label: format!("Door → {}", anchor.name),
                    raw_display: format!("{:.0} min", itin.total_minutes.round()),
                    score_100: anchor.utility_for_minutes(itin.total_minutes) * 100.0,
                    scale_tag: anchor.mode.label(),
                    provenance: commute_provenance(anchor, transit).into(),
                    freshness: FreshnessStatus::Fresh,
                    failed,
                },
            );
        }
    }

    let mut context_rows = Vec::new();
    if let Some(sub) = parent_suburb {
        for f in &profile.factors {
            if !f.enabled || !f.metric.is_estimate() {
                continue;
            }
            let Some(raw) = suburb_raw_metric(sub, f.metric) else { continue };
            let u = f.curve.evaluate(raw);
            let failed = f.hard_min.is_some_and(|mn| raw < mn) || f.hard_max.is_some_and(|mx| raw > mx);
            if failed {
                failed_reasons.push(format!("Suburb {} failed dealbreaker", f.name));
            }
            let raw_display = match f.metric {
                FactorMetric::MedianRent2Br => format!("${:.0}/wk", raw),
                FactorMetric::CrimeSafety => format!("{:.0}/100k", raw),
                FactorMetric::TreeCanopy => format!("{:.0}%", raw),
                _ => format!("{:.0} {}", raw, f.unit),
            };
            context_rows.push(InspectorRow {
                label: f.name.clone(),
                raw_display,
                score_100: u * 100.0,
                scale_tag: "Suburb",
                provenance: suburb_provenance(sub, f).0,
                freshness: FreshnessStatus::Estimate,
                failed,
            });
        }
    }

    // Landmark dealbreakers are evaluated at the parent suburb and inherited by its buildings, or at
    // the building itself where there is no parent.
    let (landmark_at, tag) = parent_suburb.map_or((b.centroid, "Building"), |s| (s.centroid, "Suburb"));
    context_rows.extend(landmark_rows(profile, landmark_at, tag));
    failed_reasons.extend(landmark_failures(profile, landmark_at));
    failed_reasons.extend(avoid_zone_failures(user_polygons, b.centroid));

    let mut dummy_s = visual.score;
    let mut dummy_m = visual.failed_mask;
    let user_zone_note = apply_user_polygons(b.centroid, user_polygons, &mut dummy_s, &mut dummy_m);

    ScoreBreakdown {
        total_score_100: visual.score * 100.0,
        failed_reasons,
        building_rows,
        context_rows,
        commute_summary,
        user_zone_note,
    }
}

/// Evaluate a single point's quick summary score (useful for CLI & tests).
pub fn nearest_suburb_score<'a>(
    pt: LatLon,
    suburbs: &'a SuburbLayer,
    scores: &[CellScoreVisual],
) -> Option<(&'a SuburbRecord, CellScoreVisual)> {
    let idx = suburbs.find_nearest(pt)?;
    Some((&suburbs.suburbs[idx], scores[idx]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buildings::generate_melbourne_baseline_buildings;
    use crate::suburbs::build_melbourne_suburbs;

    #[test]
    fn suburb_and_building_scoring_end_to_end() {
        let suburbs = build_melbourne_suburbs();
        let transit = TransitNetwork::build_melbourne_default();
        let buildings = generate_melbourne_baseline_buildings(&suburbs, &transit);
        let profile = ScoringProfile::melbourne_balanced();
        let rcache = AnchorRoutingCache::compute(&profile, &transit);

        let sub_scores = evaluate_suburbs(&suburbs, &profile, &transit, &rcache, &[]);
        assert_eq!(sub_scores.len(), suburbs.len());
        assert!(sub_scores.iter().all(|s| (0.0..=1.0).contains(&s.score)));

        let b_scores = evaluate_buildings(
            &buildings,
            &suburbs,
            &profile,
            &transit,
            &rcache,
            &[],
        );
        assert_eq!(b_scores.len(), buildings.len());
        // 42 Napier St, Fitzroy should be high-scoring and pass dealbreakers.
        assert!(b_scores[0].score > 0.65, "42 Napier St score={}", b_scores[0].score);
        assert_eq!(b_scores[0].failed_mask, 0);
    }

    #[test]
    fn dealbreakers_hold_at_zero_weight_and_for_every_anchor() {
        let suburbs = build_melbourne_suburbs();
        let transit = TransitNetwork::build_melbourne_default();
        let buildings = generate_melbourne_baseline_buildings(&suburbs, &transit);
        let mut profile = ScoringProfile::melbourne_balanced();
        // Second anchor 60+ km away with an impossible limit and no weight.
        let mut far = PersonalAnchor::default_melbourne_work();
        far.coord = LatLon::new(-38.40, 144.20);
        far.max_minutes = Some(10.0);
        far.weight = 0.0;
        profile.anchors.push(far);
        let rcache = AnchorRoutingCache::compute(&profile, &transit);
        let subs = evaluate_suburbs(&suburbs, &profile, &transit, &rcache, &[]);
        assert!(subs.iter().all(|s| s.failed_mask & (1 << 26) != 0));
        let blds = evaluate_buildings(&buildings, &suburbs, &profile, &transit, &rcache, &[]);
        assert!(blds.iter().all(|s| s.failed_mask & (1 << 26) != 0));
    }

    #[test]
    fn user_zones_affect_only_what_they_contain_and_only_once() {
        let suburbs = build_melbourne_suburbs();
        let transit = TransitNetwork::build_melbourne_default();
        let mut buildings = generate_melbourne_baseline_buildings(&suburbs, &transit);
        let profile = ScoringProfile::melbourne_balanced();
        let rcache = AnchorRoutingCache::compute(&profile, &transit);
        let si = buildings.parent_suburb_indices[0].unwrap();
        // Building 0 stands exactly on its suburb's centroid; building 1 is in the same suburb.
        let c = suburbs.suburbs[si].centroid;
        buildings.buildings[0].centroid = c;
        buildings.parent_suburb_indices[1] = Some(si);
        buildings.buildings[1].centroid = LatLon::new(c.lat + 0.004, c.lon);
        let zone = |role| UserPolygon {
            id: "z".into(),
            region_id: "melbourne".into(),
            name: "Zone".into(),
            role,
            score_delta: 5.0,
            polygon: [(-1.0, -1.0), (-1.0, 1.0), (1.0, 1.0), (1.0, -1.0)]
                .map(|(y, x)| LatLon::new(c.lat + y * 0.0005, c.lon + x * 0.0005))
                .to_vec(),
            notes: String::new(),
        };
        let score = |z: &[UserPolygon]| evaluate_buildings(&buildings, &suburbs, &profile, &transit, &rcache, z);
        let base = score(&[]);
        let avoid = [zone(UserPolygonRole::AvoidExclude)];
        let avoided = score(&avoid);
        assert_ne!(avoided[0].failed_mask & (1 << 30), 0);
        assert_eq!(avoided[1].failed_mask, base[1].failed_mask);
        assert_eq!(avoided[1].score, base[1].score);
        let bonus = score(&[zone(UserPolygonRole::PreferredBonus)]);
        assert!((bonus[0].score - base[0].score - 0.05).abs() < 1e-4);
        assert_eq!(bonus[1].score, base[1].score);

        let e = explain_suburb(&suburbs.suburbs[si], base[0], &profile, &transit, &rcache, &avoid);
        assert!(e.failed_reasons.iter().any(|r| r.contains("avoid zone")));
        assert!(e.context_rows.iter().any(|r| r.provenance == "Melbourne CBD"));
    }

    #[test]
    fn buildings_without_suburb_figures_use_only_real_inputs() {
        let suburbs = build_melbourne_suburbs();
        let transit = TransitNetwork::build_melbourne_default();
        let mut buildings = generate_melbourne_baseline_buildings(&suburbs, &transit);
        // Doncaster, well outside the suburbs that have figures.
        let b = &mut buildings.buildings[0];
        b.centroid = LatLon::new(-37.7870, 145.1240);
        b.suburb_id.clear();
        b.flood_risk = 0.9;
        buildings.link_suburbs(&suburbs);
        assert_eq!(buildings.parent_suburb_indices[0], None);
        let mut profile = ScoringProfile::melbourne_balanced();
        profile.landmark_relations.iter_mut().for_each(|r| r.hard_dealbreaker = false);
        profile.anchors[0].max_minutes = None;
        let rcache = AnchorRoutingCache::compute(&profile, &transit);
        let run = |p: &ScoringProfile| evaluate_buildings(&buildings, &suburbs, p, &transit, &rcache, &[])[0];
        let base = run(&profile);
        assert_eq!(base.failed_mask, 0);
        let rent = profile.factors.iter().position(|f| f.metric == FactorMetric::MedianRent2Br).unwrap();
        profile.factors[rent].weight = 0.5;
        profile.factors[rent].hard_max = Some(1.0);
        let changed = run(&profile);
        assert_eq!((changed.score, changed.failed_mask), (base.score, 0));
        profile.solo_factor = Some(rent);
        let solo = run(&profile);
        assert!(solo.is_no_data() && !solo.is_failed());
    }

    #[test]
    fn old_building_noise_limit_merges_into_the_quietness_limit() {
        let mut json = serde_json::to_value(ScoringProfile::melbourne_balanced()).unwrap();
        assert!(json.get("max_building_noise_db").is_none());
        json["max_building_noise_db"] = 60.0.into();
        let mut p: ScoringProfile = serde_json::from_value(json).unwrap();
        p.merge_legacy_noise_limit();
        assert_eq!(p.noise_limit_db(), Some(60.0));
    }

    #[test]
    fn supermarket_walk_scores_limits_and_reaches_old_profiles() {
        let mut suburbs = build_melbourne_suburbs();
        let transit = TransitNetwork::build_melbourne_default();
        let mut buildings = generate_melbourne_baseline_buildings(&suburbs, &transit);
        let mut profile = ScoringProfile::melbourne_balanced();
        profile.factors.retain(|f| f.metric != FactorMetric::SupermarketWalk);
        profile.upgrade();
        profile.upgrade();
        let at: Vec<usize> = (0..profile.factors.len())
            .filter(|&i| profile.factors[i].metric == FactorMetric::SupermarketWalk)
            .collect();
        assert_eq!(at, [profile.factors.len() - 1], "added once, at the end");
        let rcache = AnchorRoutingCache::compute(&profile, &transit);

        let mut score = |walk: f32, limit: Option<f32>| {
            suburbs.suburbs[0].supermarket_walk_m = Some(walk);
            buildings.buildings[0].supermarket_walk_m = Some(walk);
            profile.factors[at[0]].hard_max = limit;
            let s = evaluate_suburbs(&suburbs, &profile, &transit, &rcache, &[])[0];
            let b = evaluate_buildings(&buildings, &suburbs, &profile, &transit, &rcache, &[])[0];
            (s, b)
        };
        let (near, far, over) = (score(200.0, None), score(3_000.0, None), score(3_000.0, Some(1_200.0)));
        assert!(near.0.score > far.0.score && near.1.score > far.1.score);
        assert_eq!((far.0.failed_mask, far.1.failed_mask), (near.0.failed_mask, near.1.failed_mask));
        assert!(over.0.failed_mask != far.0.failed_mask && over.1.failed_mask != far.1.failed_mask);
    }

    #[test]
    fn unknown_suburb_figures_are_left_out_not_guessed() {
        let mut suburbs = build_melbourne_suburbs();
        let transit = TransitNetwork::build_melbourne_default();
        let profile = ScoringProfile::melbourne_balanced();
        let rcache = AnchorRoutingCache::compute(&profile, &transit);
        suburbs.suburbs[0].figures_from = None;
        let mut score = |rent: f32| {
            suburbs.suburbs[0].median_rent_2br = rent;
            evaluate_suburbs(&suburbs, &profile, &transit, &rcache, &[])[0]
        };
        let (cheap, dear) = (score(100.0), score(5_000.0));
        assert_eq!((cheap.score, cheap.failed_mask), (dear.score, dear.failed_mask));
    }

    #[test]
    fn quietness_slider_drives_building_noise() {
        let mut p = ScoringProfile::melbourne_balanced();
        assert!((building_noise_weight(&p) - 0.38).abs() < 1e-4);
        let f = p.factors.iter_mut().find(|f| f.metric == FactorMetric::QuietnessNoise).unwrap();
        f.enabled = false;
        assert_eq!(building_noise_weight(&p), 0.0);
    }

    #[test]
    fn non_compensatory_penalizes_weak_factor() {
        let terms = [(0.5, 0.95), (0.5, 0.05)];
        let arith = combine_weighted(&terms, AggregationMode::ArithmeticMean);
        let geom = combine_weighted(&terms, AggregationMode::PowerMean { p: 0.0 });
        assert!(geom < arith, "geom={geom} should be < arith={arith}");
    }
}
