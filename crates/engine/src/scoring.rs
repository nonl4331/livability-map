use crate::anchors::{LandmarkRelation, PersonalAnchor, TravelMode};
use crate::buildings::BuildingLayer;
use crate::freshness::{FreshnessStatus, StaleMitigationPolicy};
use crate::geo::LatLon;
use crate::overlays::SEQUENTIAL_RANGE;
use crate::metrics::{MetricColumn, MetricId, MetricSpec, MetricStore, dataset_id, format_value};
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
    /// Adjusted Mazziotta-Pareto index: the mean, less a penalty that grows with how uneven the
    /// factors are. Between the other two in strictness.
    MazziottaPareto,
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
    /// `None` for bands, which have a best value in the middle.
    pub fn lower_is_better(&self) -> Option<bool> {
        match *self {
            Self::LinearClamped { invert, .. } => Some(invert),
            Self::Decay { .. } => Some(true),
            Self::SweetSpotBand { .. } => None,
        }
    }

    /// The value that gets the mark `u`, for labelling colour scales. `None` for bands, where two do.
    pub fn value_at(&self, u: f32) -> Option<f32> {
        match *self {
            Self::LinearClamped { min, max, invert } => Some(min + (max - min) * if invert { 1.0 - u } else { u }),
            Self::Decay { free_zone, scale, power } => {
                Some(free_zone + scale * (-u.clamp(1e-6, 1.0).ln()).powf(1.0 / power))
            }
            Self::SweetSpotBand { .. } => None,
        }
    }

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
    /// Supplied by an optional module; see [`crate::metrics`].
    Extra(MetricId),
}

impl FactorMetric {
    /// True when the app only has built-in suburb figures for this, unless a module supplies better.
    pub fn is_estimate(self) -> bool {
        !matches!(self, Self::QuietnessNoise | Self::TransitStopWalk | Self::SupermarketWalk | Self::Extra(_))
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
    /// What the limits were set in, if not `unit`: a module may measure on another scale.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_scale: Option<LimitScale>,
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
        limit_scale: None,
        freshness: FreshnessStatus::Fresh,
    }
}

/// Walk to the nearest stop of any kind. Known for buildings only.
fn stop_walk_factor() -> FactorConfig {
    FactorConfig {
        id: "stop_walk".into(),
        metric: FactorMetric::TransitStopWalk,
        name: "Walk to a Stop".into(),
        weight: 0.12,
        curve: ResponseCurve::Decay { free_zone: 120.0, scale: 420.0, power: 1.3 },
        ..supermarket_factor()
    }
}

/// Complete, serializable & shareable user livability profile (`.livability.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoringProfile {
    pub id: String,
    pub name: String,
    pub aggregation: AggregationMode,
    pub stale_mitigation: StaleMitigationPolicy,
    /// Hard dealbreaker: exclude places in a flood overlay.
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
                    name: "Overall Walkability".into(),
                    category: "Access".into(),
                    unit: "idx".into(),
                    native_scale: SpatialScale::Suburb,
                    weight: 0.18,
                    enabled: true,
                    curve: ResponseCurve::LinearClamped { min: 55.0, max: 98.0, invert: false },
                    hard_min: None,
                    hard_max: None,
                    limit_scale: None,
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
                    limit_scale: None,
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
                    limit_scale: None,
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
                    limit_scale: None,
                    freshness: FreshnessStatus::Aging { age_days: 78 },
                },
                FactorConfig {
                    id: "tree_canopy".into(),
                    metric: FactorMetric::TreeCanopy,
                    dataset_id: "deeca_canopy".into(),
                    name: "Greenery".into(),
                    category: "Environment".into(),
                    unit: "%".into(),
                    native_scale: SpatialScale::Suburb,
                    weight: 0.12,
                    enabled: true,
                    curve: ResponseCurve::LinearClamped { min: 10.0, max: 42.0, invert: false },
                    hard_min: None,
                    hard_max: None,
                    limit_scale: None,
                    freshness: FreshnessStatus::Fresh,
                },
                FactorConfig {
                    id: "amenities".into(),
                    metric: FactorMetric::Amenities,
                    dataset_id: "osm_melbourne".into(),
                    name: "Local Shops & Services".into(),
                    category: "Lifestyle".into(),
                    unit: "idx".into(),
                    native_scale: SpatialScale::Suburb,
                    weight: 0.12,
                    enabled: true,
                    curve: ResponseCurve::LinearClamped { min: 65.0, max: 98.0, invert: false },
                    hard_min: None,
                    hard_max: None,
                    limit_scale: None,
                    freshness: FreshnessStatus::Fresh,
                },
                FactorConfig {
                    id: "schools".into(),
                    metric: FactorMetric::Schools,
                    dataset_id: "abs_census".into(),
                    name: "School Zones".into(),
                    category: "Education".into(),
                    unit: "idx".into(),
                    native_scale: SpatialScale::Suburb,
                    weight: 0.08,
                    enabled: true,
                    curve: ResponseCurve::LinearClamped { min: 70.0, max: 96.0, invert: false },
                    hard_min: None,
                    hard_max: None,
                    limit_scale: None,
                    freshness: FreshnessStatus::Fresh,
                },
                supermarket_factor(),
                stop_walk_factor(),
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
                    // Half marks: with real data, more walkable than half of all homes.
                    f.hard_min = Some(76.5);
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
        // Aircraft are part of the noise figure, so the old rule would count them twice.
        self.landmark_relations.retain(|r| r.id != "airport_avoid");
        let named = Self::melbourne_balanced().factors;
        for f in &mut self.factors {
            if let Some(now) = named.iter().find(|n| n.metric == f.metric) {
                f.name.clone_from(&now.name);
            }
        }
        for f in &mut self.factors {
            f.drop_misplaced_limits();
        }
        if !self.factors.iter().any(|f| f.metric == FactorMetric::SupermarketWalk) {
            // At the end, because Solo and failure flags refer to factors by position.
            self.factors.push(supermarket_factor());
        }
        if !self.factors.iter().any(|f| f.metric == FactorMetric::TransitStopWalk) {
            self.factors.push(stop_walk_factor());
        }
    }

    /// Offer the metrics of installed modules as factors, switched off until chosen.
    pub fn offer(&mut self, specs: impl IntoIterator<Item = &'static MetricSpec>) {
        for spec in specs {
            if !self.factors.iter().any(|f| f.metric == spec.metric()) {
                self.factors.push(spec.factor());
            }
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

    /// Propagate live dataset freshness statuses from `melbourne.db` onto factors.
    pub fn apply_dataset_freshness(
        &mut self,
        by_dataset: &HashMap<String, FreshnessStatus>,
        metrics: &MetricStore,
    ) {
        for f in &mut self.factors {
            if let Some(column) = metrics.for_factor(f.metric) {
                let known = by_dataset.get(&dataset_id(column.spec.id));
                f.freshness = known.cloned().unwrap_or(FreshnessStatus::Fresh);
            } else if f.metric.is_estimate() {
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
    /// Share of the score this row decides, 0 to 1. Zero for rows shown for information.
    pub share: f32,
    /// How many points of 100 it costs, compared with a perfect mark here.
    pub points_lost: f32,
    /// The value in everyday words, where a module provides them.
    pub plain: Option<String>,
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

/// Everything a score depends on apart from the profile.
#[derive(Clone, Copy)]
pub struct ScoreInputs<'a> {
    pub suburbs: &'a SuburbLayer,
    pub buildings: &'a BuildingLayer,
    pub transit: &'a TransitNetwork,
    pub metrics: &'a MetricStore,
    pub zones: &'a [UserPolygon],
}

/// The place being scored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    Suburb(usize),
    Building(usize),
}

/// A factor's value at a place, and whether it was measured there or belongs to the whole suburb.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Reading {
    raw: f32,
    own: bool,
}

/// The scale a limit belongs to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LimitScale {
    pub unit: String,
    pub curve: ResponseCurve,
}

/// `(at least, at most)`.
pub type Limits = (Option<f32>, Option<f32>);

impl FactorConfig {
    /// The unit and curve in use: those of the real data, or the factor's own for built-in figures.
    pub fn scale(&self, column: Option<&MetricColumn>) -> LimitScale {
        match column {
            Some(c) => c.spec.scale(),
            None => LimitScale { unit: self.unit.clone(), curve: self.curve },
        }
    }

    /// The limits on the scale in use. One set on another scale rules out the same marks there: "at
    /// least 84 of the old index" becomes the percentile, or the walking distance, that scores alike.
    pub fn limits(&self, column: Option<&MetricColumn>) -> Limits {
        let now = self.scale(column);
        let set = self.limit_scale.clone().unwrap_or_else(|| self.scale(None));
        if set.unit == now.unit {
            return (self.hard_min, self.hard_max);
        }
        let (Some(was_low), Some(is_low)) = (set.curve.lower_is_better(), now.curve.lower_is_better()) else {
            return (None, None);
        };
        let convert = |v: Option<f32>| now.curve.value_at(set.curve.evaluate(v?));
        let (min, max) = (convert(self.hard_min), convert(self.hard_max));
        if was_low == is_low { (min, max) } else { (max, min) }
    }

    /// A development version kept limits set in a module's units without saying so. On an index they
    /// make no sense, and would rule out places at random.
    fn drop_misplaced_limits(&mut self) {
        let ResponseCurve::LinearClamped { min, max, .. } = self.curve else { return };
        if self.unit == "idx" && self.limit_scale.is_none() {
            let sound = |v: &f32| (min * 0.5..=max * 1.2).contains(v);
            (self.hard_min, self.hard_max) = (self.hard_min.filter(sound), self.hard_max.filter(sound));
        }
    }

    /// Set the limits on the scale in use.
    pub fn set_limits(&mut self, column: Option<&MetricColumn>, (min, max): Limits) {
        (self.hard_min, self.hard_max) = (min, max);
        let now = self.scale(column);
        let set = min.is_some() || max.is_some();
        self.limit_scale = (set && now.unit != self.unit).then_some(now);
    }
}

/// One factor with its data source looked up, so that scoring a building does no searching.
struct Term<'a> {
    factor: &'a FactorConfig,
    column: Option<&'a MetricColumn>,
    limits: Limits,
}

impl<'a> Term<'a> {
    fn new(factor: &'a FactorConfig, metrics: &'a MetricStore) -> Self {
        let column = metrics.for_factor(factor.metric);
        Self { factor, column, limits: factor.limits(column) }
    }

    /// Real data comes with a curve that fits it; the factor's own suits the built-in figures.
    fn utility(&self, raw: f32) -> f32 {
        self.column.map_or(self.factor.curve, |c| c.spec.curve).evaluate(raw)
    }

    fn violates(&self, raw: f32) -> bool {
        self.limits.0.is_some_and(|mn| raw < mn) || self.limits.1.is_some_and(|mx| raw > mx)
    }

    fn name(&self) -> &str {
        self.column.map_or(&self.factor.name, |c| c.spec.name)
    }

    fn show(&self, raw: f32) -> String {
        format_value(self.column.map_or(&self.factor.unit, |c| c.spec.unit), raw)
    }

    fn read(&self, inputs: &ScoreInputs, place: Place) -> Option<Reading> {
        let suburb = match place {
            Place::Suburb(i) => Some(i),
            Place::Building(i) => inputs.buildings.parent_suburb_indices.get(i).copied().flatten(),
        };
        if let Some(column) = self.column {
            return match place {
                Place::Suburb(i) => Some(Reading { raw: column.at_suburb(i)?, own: true }),
                Place::Building(i) => {
                    Some(Reading { raw: column.at_home(i, suburb)?, own: !column.buildings.is_empty() })
                }
            };
        }
        let metric = self.factor.metric;
        if let Place::Building(i) = place {
            let b = &inputs.buildings.buildings[i];
            let own = match metric {
                FactorMetric::QuietnessNoise => Some(b.arterial_noise_db),
                FactorMetric::TransitStopWalk => Some(b.nearest_stop_walk_m),
                FactorMetric::SupermarketWalk => b.supermarket_walk_m,
                _ => None,
            };
            if let Some(raw) = own {
                return Some(Reading { raw, own: true });
            }
        }
        let s = &inputs.suburbs.suburbs[suburb?];
        if metric.is_estimate() && !s.has_figures() {
            return None;
        }
        let raw = match metric {
            FactorMetric::MedianRent2Br => s.median_rent_2br,
            FactorMetric::CrimeSafety => s.crime_per_100k,
            FactorMetric::Walkability => s.walkability_idx,
            FactorMetric::TreeCanopy => s.canopy_pct,
            FactorMetric::QuietnessNoise => s.avg_noise_db,
            FactorMetric::Amenities => s.amenity_density,
            FactorMetric::Schools => s.school_score,
            FactorMetric::SupermarketWalk => s.supermarket_walk_m?,
            FactorMetric::TransitStopWalk | FactorMetric::Extra(_) => return None,
        };
        Some(Reading { raw, own: matches!(place, Place::Suburb(_)) })
    }
}

impl ScoreInputs<'_> {
    /// A factor's value at a place, for tables and rankings.
    pub fn factor_value(&self, f: &FactorConfig, place: Place) -> Option<f32> {
        Term::new(f, self.metrics).read(self, place).map(|r| r.raw)
    }

    /// The same as a mark from 0 to 1.
    pub fn factor_mark(&self, f: &FactorConfig, place: Place) -> Option<f32> {
        let term = Term::new(f, self.metrics);
        term.read(self, place).map(|r| term.utility(r.raw))
    }

    /// How a factor's value reads, such as `$560/wk`.
    pub fn factor_text(&self, f: &FactorConfig, raw: f32) -> String {
        Term::new(f, self.metrics).show(raw)
    }

    /// Whether any place has a value for this factor.
    pub fn has_data(&self, f: &FactorConfig) -> bool {
        match f.metric {
            FactorMetric::Extra(_) => self.metrics.for_factor(f.metric).is_some(),
            _ => true,
        }
    }

    pub fn position(&self, place: Place) -> LatLon {
        match place {
            Place::Suburb(i) => self.suburbs.suburbs[i].centroid,
            Place::Building(i) => self.buildings.buildings[i].centroid,
        }
    }

    /// Whether the flood dealbreaker applies. `None` = not known here.
    pub fn in_flood_zone(&self, place: Place) -> Option<bool> {
        const SUBURB_SHARE: f32 = 0.30;
        if let Some(column) = self.metrics.flood() {
            return match place {
                Place::Suburb(i) => column.at_suburb(i).map(|v| v >= SUBURB_SHARE),
                Place::Building(i) => column.at_building(i).map(|v| v > 0.5),
            };
        }
        // The built-in outlines only cover the suburbs that have built-in figures.
        match place {
            Place::Suburb(i) => {
                let s = &self.suburbs.suburbs[i];
                s.has_figures().then_some(s.flood_exposure >= SUBURB_SHARE)
            }
            Place::Building(i) => {
                figures_parent(self.buildings, self.suburbs, i)?;
                Some(self.buildings.buildings[i].flood_risk > 0.55)
            }
        }
    }
}

/// Running total of weighted marks.
#[derive(Default, Clone, Copy)]
struct Blend {
    weight: f32,
    sum: f32,
    squares: f32,
}

/// Marks this low count as this much in a geometric mean, which would otherwise be zero.
const MARK_FLOOR: f32 = 1e-3;

impl Blend {
    fn add(&mut self, mode: AggregationMode, w: f32, u: f32) {
        if w <= 0.0 {
            return;
        }
        self.weight += w;
        match mode {
            AggregationMode::ArithmeticMean => self.sum += w * u,
            AggregationMode::PowerMean { p } if p.abs() < 1e-4 => self.sum += w * u.max(MARK_FLOOR).ln(),
            AggregationMode::PowerMean { p } => self.sum += w * u.max(MARK_FLOOR).powf(p),
            AggregationMode::MazziottaPareto => {
                // Marks on the index's usual 70 to 130 scale.
                let z = 70.0 + 60.0 * u;
                self.sum += w * z;
                self.squares += w * z * z;
            }
        }
    }

    fn score(&self, mode: AggregationMode) -> f32 {
        if self.weight <= 1e-6 {
            return 0.5;
        }
        let mean = self.sum / self.weight;
        match mode {
            AggregationMode::ArithmeticMean => mean,
            AggregationMode::PowerMean { p } if p.abs() < 1e-4 => mean.exp(),
            AggregationMode::PowerMean { p } => mean.powf(1.0 / p),
            AggregationMode::MazziottaPareto => {
                let variance = (self.squares / self.weight - mean * mean).max(0.0);
                (mean - variance / mean - 70.0) / 60.0
            }
        }
        .clamp(0.0, 1.0)
    }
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
            share: r.weight,
            points_lost: 0.0,
            plain: None,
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

/// The suburb whose built-in figures a building inherits: its own, if there are any for it.
pub fn figures_parent(buildings: &BuildingLayer, suburbs: &SuburbLayer, building: usize) -> Option<usize> {
    let parent = buildings.parent_suburb_indices.get(building).copied().flatten()?;
    suburbs.suburbs.get(parent)?.has_figures().then_some(parent)
}

const FLOOD_BIT: u32 = 1 << 28;
const LANDMARK_BIT: u32 = 1 << 27;
const COMMUTE_BIT: u32 = 1 << 26;

fn factor_bit(position: usize) -> u32 {
    1 << position.min(23)
}

/// Score every place of one kind. The score is the blend of exactly the rows the Inspector lists,
/// each taken at the place itself where it is known there, and from its suburb otherwise.
fn evaluate(
    inputs: &ScoreInputs,
    profile: &ScoringProfile,
    commutes: &[Vec<f32>],
    count: usize,
    place_of: impl Fn(usize) -> Place + Sync,
) -> Vec<CellScoreVisual> {
    let mode = profile.aggregation;
    let terms: Vec<(usize, Term, f32)> = profile
        .factors
        .iter()
        .enumerate()
        .filter(|(_, f)| f.enabled)
        .map(|(i, f)| {
            let w = f.weight * freshness_weight_scale(&f.freshness, profile.stale_mitigation);
            (i, Term::new(f, inputs.metrics), w)
        })
        .collect();
    let solo = profile.solo_factor.and_then(|i| profile.factors.get(i)).map(|f| Term::new(f, inputs.metrics));

    (0..count)
        .into_par_iter()
        .with_min_len(256)
        .map(|idx| {
            let place = place_of(idx);
            let at = inputs.position(place);
            let mut failed_mask = 0u32;
            let mut blend = Blend::default();
            for (i, term, w) in &terms {
                let Some(r) = term.read(inputs, place) else { continue };
                if term.violates(r.raw) {
                    failed_mask |= factor_bit(*i);
                }
                blend.add(mode, *w, term.utility(r.raw));
            }
            if profile.exclude_flood_overlay && inputs.in_flood_zone(place) == Some(true) {
                failed_mask |= FLOOD_BIT;
            }
            for (anchor, minutes) in profile.anchors.iter().zip(commutes).filter(|(a, _)| a.enabled) {
                let minutes = minutes[idx];
                if anchor.violates_max(minutes) {
                    failed_mask |= COMMUTE_BIT;
                }
                blend.add(mode, anchor.weight, anchor.utility_for_minutes(minutes));
            }
            for rel in profile.landmark_relations.iter().filter(|r| r.enabled) {
                let (u, _, failed) = rel.evaluate(at);
                if failed {
                    failed_mask |= LANDMARK_BIT;
                }
                blend.add(mode, rel.weight, u);
            }
            let mut score = match &solo {
                Some(term) => match term.read(inputs, place) {
                    Some(r) => term.utility(r.raw),
                    None => return CellScoreVisual::NO_DATA,
                },
                None => blend.score(mode),
            };
            apply_user_polygons(at, inputs.zones, &mut score, &mut failed_mask);
            CellScoreVisual { score, failed_mask }
        })
        .collect()
}

pub fn evaluate_suburbs(
    inputs: &ScoreInputs,
    profile: &ScoringProfile,
    routing_cache: &AnchorRoutingCache,
) -> Vec<CellScoreVisual> {
    let commutes = routing_cache.minutes_to_suburbs(inputs.suburbs, profile, inputs.transit);
    evaluate(inputs, profile, &commutes, inputs.suburbs.len(), Place::Suburb)
}

pub fn evaluate_buildings(
    inputs: &ScoreInputs,
    profile: &ScoringProfile,
    routing_cache: &AnchorRoutingCache,
) -> Vec<CellScoreVisual> {
    let commutes = routing_cache.minutes_to_buildings(inputs.buildings, profile, inputs.transit);
    evaluate(inputs, profile, &commutes, inputs.buildings.len(), Place::Building)
}

fn dataset_name(id: &str) -> String {
    match id {
        "osm_melbourne" => "OpenStreetMap".into(),
        "ptv_gtfs" => "PTV timetable".into(),
        other => other.into(),
    }
}

/// Marks 0 to 1 spread over the span of the colour ramps, and back.
pub fn mark_to_shade(mark: f32) -> f32 {
    let (lo, hi) = SEQUENTIAL_RANGE;
    lo + (hi - lo) * mark
}

pub fn shade_to_mark(shade: f32) -> f32 {
    let (lo, hi) = SEQUENTIAL_RANGE;
    ((shade - lo) / (hi - lo)).clamp(0.0, 1.0)
}

/// Colour places by one metric alone: its mark where known, grey elsewhere.
pub fn metric_visuals(inputs: &ScoreInputs, column: &MetricColumn, buildings: bool) -> Vec<CellScoreVisual> {
    let mark = |v: Option<f32>| match v {
        Some(v) => CellScoreVisual { score: mark_to_shade(column.spec.utility(v)), failed_mask: 0 },
        None => CellScoreVisual::NO_DATA,
    };
    if !buildings {
        return (0..inputs.suburbs.len()).map(|i| mark(column.at_suburb(i))).collect();
    }
    let parent = |i: usize| inputs.buildings.parent_suburb_indices.get(i).copied().flatten();
    (0..inputs.buildings.len())
        .into_par_iter()
        .map(|i| mark(column.at_home(i, parent(i))))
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

/// Share out the score among the rows: how much each decides, and how many points it costs.
fn attribute(rows: &mut [InspectorRow], mode: AggregationMode) {
    let total: f32 = rows.iter().map(|r| r.share).sum();
    if total <= 1e-6 {
        rows.iter_mut().for_each(|r| r.share = 0.0);
        return;
    }
    let mut blend = Blend::default();
    for r in rows.iter() {
        blend.add(mode, r.share, r.score_100 / 100.0);
    }
    let missing = 1.0 - blend.score(mode);
    // Each row's pull away from a perfect mark, in the terms of the mean being used.
    let pull = |r: &InspectorRow| {
        let u = r.score_100 / 100.0;
        r.share
            * match mode {
                AggregationMode::PowerMean { p } if p.abs() < 1e-4 => -u.max(MARK_FLOOR).ln(),
                AggregationMode::PowerMean { p } => (1.0 - u.max(MARK_FLOOR).powf(p)).abs(),
                _ => 1.0 - u,
            }
    };
    let pulls: Vec<f32> = rows.iter().map(pull).collect();
    let all: f32 = pulls.iter().sum();
    for (r, p) in rows.iter_mut().zip(pulls) {
        r.share /= total;
        r.points_lost = if all > 1e-6 { 100.0 * missing * p / all } else { 0.0 };
    }
}

/// How a place got its score, row by row. For a building, `building_rows` are the things known at
/// its own door and `context_rows` those that hold for the suburb as a whole.
pub fn explain(
    inputs: &ScoreInputs,
    place: Place,
    profile: &ScoringProfile,
    routing_cache: &AnchorRoutingCache,
) -> ScoreBreakdown {
    let at = inputs.position(place);
    let suburb_index = match place {
        Place::Suburb(i) => Some(i),
        Place::Building(i) => inputs.buildings.parent_suburb_indices.get(i).copied().flatten(),
    };
    let suburb = suburb_index.map(|i| &inputs.suburbs.suburbs[i]);
    let building = match place {
        Place::Building(i) => Some(&inputs.buildings.buildings[i]),
        Place::Suburb(_) => None,
    };
    let mut failed_reasons = Vec::new();
    // Rows in order, each with whether it was measured at the place itself.
    let mut rows: Vec<(bool, InspectorRow)> = Vec::new();

    let mut commute_summary = None;
    for (anchor, raptor) in profile.anchors.iter().zip(&routing_cache.raptors).filter(|(a, _)| a.enabled) {
        // For a suburb, show the trip from the address whose time is typical of it.
        let from = match suburb.filter(|_| building.is_none()) {
            Some(s) => {
                let typical = suburb_minutes(s, anchor.mode, raptor, inputs.transit);
                let mut addresses = s.samples.iter().copied();
                addresses
                    .find(|&pt| inputs.transit.minutes_for_mode(raptor, anchor.mode, pt) == typical)
                    .unwrap_or(s.centroid)
            }
            None => at,
        };
        let trip = inputs.transit.travel_time_for_mode(raptor, anchor.mode, from);
        let failed = anchor.violates_max(trip.total_minutes);
        if failed {
            failed_reasons.push(format!(
                "Commute to {} ({:.0} min > {:.0} min max)",
                anchor.name,
                trip.total_minutes,
                anchor.max_minutes.unwrap_or(0.0)
            ));
        }
        if commute_summary.is_none() {
            commute_summary = Some(format!("{}: {}", anchor.name, trip.summary));
        }
        let label = if building.is_some() { format!("Door → {}", anchor.name) } else { format!("Commute: {}", anchor.name) };
        rows.push((
            true,
            InspectorRow {
                label,
                raw_display: format!("{:.0} min", trip.total_minutes.round()),
                score_100: anchor.utility_for_minutes(trip.total_minutes) * 100.0,
                scale_tag: anchor.mode.label(),
                provenance: commute_provenance(anchor, inputs.transit).into(),
                freshness: FreshnessStatus::Fresh,
                failed,
                share: anchor.weight,
                points_lost: 0.0,
                plain: None,
            },
        ));
    }

    for f in profile.factors.iter().filter(|f| f.enabled) {
        let term = Term::new(f, inputs.metrics);
        let Some(r) = term.read(inputs, place) else { continue };
        let failed = term.violates(r.raw);
        let shown = term.show(r.raw);
        if failed {
            failed_reasons.push(format!("{} ({shown}) outside your limit", term.name()));
        }
        let named = |name: &String| (!name.is_empty()).then(|| name.clone());
        let provenance = match (term.column, f.metric) {
            (Some(c), _) => c.provenance_in(suburb_index),
            (None, FactorMetric::TransitStopWalk) => building.and_then(|b| named(&b.nearest_stop_name)).unwrap_or_default(),
            (None, FactorMetric::SupermarketWalk) => {
                building.and_then(|b| named(&b.supermarket_name)).unwrap_or_else(|| dataset_name(&f.dataset_id))
            }
            (None, m) if m.is_estimate() => match suburb.and_then(|s| Some((s, s.figures_from.as_ref()?))) {
                Some((s, from)) if *from != s.name => format!("estimate for {from}"),
                _ => ESTIMATE_SOURCE.into(),
            },
            _ => dataset_name(&f.dataset_id),
        };
        rows.push((
            r.own,
            InspectorRow {
                label: term.name().to_owned(),
                raw_display: shown,
                score_100: term.utility(r.raw) * 100.0,
                scale_tag: if building.is_some() && r.own { "Building" } else { "Suburb" },
                provenance,
                freshness: f.freshness.clone(),
                failed,
                share: f.weight * freshness_weight_scale(&f.freshness, profile.stale_mitigation),
                points_lost: 0.0,
                plain: term.column.map(|c| (c.spec.plain)(r.raw)),
            },
        ));
    }

    let tag = if building.is_some() { "Building" } else { "Suburb" };
    rows.extend(landmark_rows(profile, at, tag).map(|r| (true, r)));
    failed_reasons.extend(landmark_failures(profile, at));
    failed_reasons.extend(avoid_zone_failures(inputs.zones, at));

    // Not part of the blend: it either rules a place out or it does not.
    if let Some(wet) = inputs.in_flood_zone(place) {
        let failed = wet && profile.exclude_flood_overlay;
        if failed {
            failed_reasons.push(match place {
                Place::Building(_) => "Inside a flood overlay".into(),
                Place::Suburb(_) => "Large parts are inside a flood overlay".into(),
            });
        }
        if building.is_some() {
            rows.push((
                true,
                InspectorRow {
                    label: "Flood Overlay".into(),
                    raw_display: if wet { "IN ZONE".into() } else { "Clear".into() },
                    score_100: if wet { 0.0 } else { 100.0 },
                    scale_tag: "Building",
                    provenance: inputs.metrics.flood().map_or("built-in outline".into(), MetricColumn::provenance),
                    freshness: FreshnessStatus::Fresh,
                    failed,
                    share: 0.0,
                    points_lost: 0.0,
                    plain: None,
                },
            ));
        }
    }

    let (owned, mut all): (Vec<bool>, Vec<InspectorRow>) = rows.into_iter().unzip();
    attribute(&mut all, profile.aggregation);
    let (mut building_rows, mut context_rows) = (Vec::new(), Vec::new());
    for (own, row) in owned.into_iter().zip(all) {
        if building.is_some() && own { building_rows.push(row) } else { context_rows.push(row) }
    }

    // This profile's own score, whatever the map shows in Solo or a comparison.
    let counted = building_rows.iter().chain(&context_rows).filter(|r| r.share > 0.0);
    let (n, lost) = counted.fold((0, 0.0), |a, r| (a.0 + 1, a.1 + r.points_lost));
    let (mut score, mut unused_mask) = (if n == 0 { 0.0 } else { (1.0 - lost / 100.0).clamp(0.0, 1.0) }, 0);
    let user_zone_note = apply_user_polygons(at, inputs.zones, &mut score, &mut unused_mask);
    ScoreBreakdown {
        total_score_100: score * 100.0,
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

    fn inputs<'a>(
        suburbs: &'a SuburbLayer,
        buildings: &'a BuildingLayer,
        transit: &'a TransitNetwork,
        zones: &'a [UserPolygon],
    ) -> ScoreInputs<'a> {
        static NONE: OnceLock<MetricStore> = OnceLock::new();
        ScoreInputs { suburbs, buildings, transit, metrics: NONE.get_or_init(MetricStore::default), zones }
    }

    #[test]
    fn suburb_and_building_scoring_end_to_end() {
        let suburbs = build_melbourne_suburbs();
        let transit = TransitNetwork::build_melbourne_default();
        let buildings = generate_melbourne_baseline_buildings(&suburbs, &transit);
        let profile = ScoringProfile::melbourne_balanced();
        let rcache = AnchorRoutingCache::compute(&profile, &transit);

        let sub_scores = evaluate_suburbs(&inputs(&suburbs, &buildings, &transit, &[]), &profile, &rcache);
        assert_eq!(sub_scores.len(), suburbs.len());
        assert!(sub_scores.iter().all(|s| (0.0..=1.0).contains(&s.score)));

        let b_scores = evaluate_buildings(&inputs(&suburbs, &buildings, &transit, &[]), &profile, &rcache);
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
        let subs = evaluate_suburbs(&inputs(&suburbs, &buildings, &transit, &[]), &profile, &rcache);
        assert!(subs.iter().all(|s| s.failed_mask & (1 << 26) != 0));
        let blds = evaluate_buildings(&inputs(&suburbs, &buildings, &transit, &[]), &profile, &rcache);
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
        let score = |z: &[UserPolygon]| evaluate_buildings(&inputs(&suburbs, &buildings, &transit, z), &profile, &rcache);
        let base = score(&[]);
        let avoid = [zone(UserPolygonRole::AvoidExclude)];
        let avoided = score(&avoid);
        assert_ne!(avoided[0].failed_mask & (1 << 30), 0);
        assert_eq!(avoided[1].failed_mask, base[1].failed_mask);
        assert_eq!(avoided[1].score, base[1].score);
        let bonus = score(&[zone(UserPolygonRole::PreferredBonus)]);
        assert!((bonus[0].score - base[0].score - 0.05).abs() < 1e-4);
        assert_eq!(bonus[1].score, base[1].score);

        let e = explain(&inputs(&suburbs, &buildings, &transit, &avoid), Place::Suburb(si), &profile, &rcache);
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
        let run = |p: &ScoringProfile| evaluate_buildings(&inputs(&suburbs, &buildings, &transit, &[]), p, &rcache)[0];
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
        p.upgrade();
        let quiet = p.factors.iter().find(|f| f.metric == FactorMetric::QuietnessNoise).unwrap();
        assert_eq!(quiet.hard_max, Some(60.0));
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
            let s = evaluate_suburbs(&inputs(&suburbs, &buildings, &transit, &[]), &profile, &rcache)[0];
            let b = evaluate_buildings(&inputs(&suburbs, &buildings, &transit, &[]), &profile, &rcache)[0];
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
        let buildings = BuildingLayer::new(Vec::new());
        let profile = ScoringProfile::melbourne_balanced();
        let rcache = AnchorRoutingCache::compute(&profile, &transit);
        suburbs.suburbs[0].figures_from = None;
        let mut score = |rent: f32| {
            suburbs.suburbs[0].median_rent_2br = rent;
            evaluate_suburbs(&inputs(&suburbs, &buildings, &transit, &[]), &profile, &rcache)[0]
        };
        let (cheap, dear) = (score(100.0), score(5_000.0));
        assert_eq!((cheap.score, cheap.failed_mask), (dear.score, dear.failed_mask));
    }

    #[test]
    fn quietness_slider_drives_building_noise() {
        let suburbs = build_melbourne_suburbs();
        let transit = TransitNetwork::build_melbourne_default();
        let mut buildings = generate_melbourne_baseline_buildings(&suburbs, &transit);
        let mut profile = ScoringProfile::melbourne_balanced();
        let rcache = AnchorRoutingCache::compute(&profile, &transit);
        let at = profile.factors.iter().position(|f| f.metric == FactorMetric::QuietnessNoise).unwrap();
        let mut cost_of_noise = |weight: f32, enabled: bool| {
            (profile.factors[at].weight, profile.factors[at].enabled) = (weight, enabled);
            let mut score = |db: f32| {
                buildings.buildings[0].arterial_noise_db = db;
                evaluate_buildings(&inputs(&suburbs, &buildings, &transit, &[]), &profile, &rcache)[0].score
            };
            score(50.0) - score(70.0)
        };
        let (low, high, off) = (cost_of_noise(0.1, true), cost_of_noise(0.4, true), cost_of_noise(0.4, false));
        assert!(high > low && low > 0.01, "{low} {high}");
        assert_eq!(off, 0.0);
    }

    fn blend(terms: &[(f32, f32)], mode: AggregationMode) -> f32 {
        let mut b = Blend::default();
        terms.iter().for_each(|&(w, u)| b.add(mode, w, u));
        b.score(mode)
    }

    const MODES: [AggregationMode; 4] = [
        AggregationMode::ArithmeticMean,
        AggregationMode::MazziottaPareto,
        AggregationMode::PowerMean { p: 0.0 },
        AggregationMode::PowerMean { p: -1.0 },
    ];

    #[test]
    fn stricter_averages_punish_one_bad_factor_more() {
        let uneven = MODES.map(|m| blend(&[(0.5, 0.95), (0.5, 0.05)], m));
        assert!(uneven.windows(2).all(|w| w[0] > w[1]), "{uneven:?}");
        for m in MODES {
            assert!((blend(&[(0.2, 0.6), (0.7, 0.6)], m) - 0.6).abs() < 1e-3, "even marks keep their value");
            assert_eq!(blend(&[], m), 0.5);
        }
    }

    #[test]
    fn inspector_rows_add_up_to_the_score() {
        let suburbs = build_melbourne_suburbs();
        let transit = TransitNetwork::build_melbourne_default();
        let buildings = generate_melbourne_baseline_buildings(&suburbs, &transit);
        for mode in MODES {
            let profile = ScoringProfile { aggregation: mode, ..ScoringProfile::melbourne_balanced() };
            let rcache = AnchorRoutingCache::compute(&profile, &transit);
            let inputs = inputs(&suburbs, &buildings, &transit, &[]);
            for i in [0, 3, 7] {
                let e = explain(&inputs, Place::Building(i), &profile, &rcache);
                let rows = || e.building_rows.iter().chain(&e.context_rows);
                let (share, lost) = rows().fold((0.0, 0.0), |a, r| (a.0 + r.share, a.1 + r.points_lost));
                assert!((share - 1.0).abs() < 1e-3);
                assert!((100.0 - lost - e.total_score_100).abs() < 0.2, "{mode:?}: {lost} vs {}", e.total_score_100);
                assert!(rows().all(|r| r.points_lost >= 0.0));
            }
        }
    }

    #[test]
    fn limits_keep_their_meaning_on_another_scale() {
        use crate::metrics::tests::VIEW;
        let mut f = ScoringProfile::melbourne_balanced().factors[0].clone();
        f.curve = ResponseCurve::LinearClamped { min: 50.0, max: 90.0, invert: false };
        (f.hard_min, f.hard_max) = (Some(70.0), None);
        let view = MetricColumn { spec: &VIEW, vintage: String::new(), remarks: Vec::new(), suburbs: Vec::new(), buildings: Vec::new() };
        assert_eq!(f.limits(None), (Some(70.0), None));
        let (min, max) = f.limits(Some(&view));
        let half = VIEW.curve.value_at(0.5).unwrap();
        assert_eq!(max, None);
        assert!((min.unwrap() - half).abs() < 0.01, "half marks on either scale");
        f.unit = "idx".into();
        f.hard_max = Some(1_600.0);
        f.drop_misplaced_limits();
        assert_eq!((f.hard_min, f.hard_max), (Some(70.0), None), "metres on an index");
        // Set on the module's scale, it converts back when the module goes.
        f.set_limits(Some(&view), (Some(half), None));
        assert!((f.limits(None).0.unwrap() - 70.0).abs() < 0.01);
        let mut none = f.clone();
        none.set_limits(Some(&view), (None, None));
        assert_eq!(none.limit_scale, None);
        // Where low is good, "at least" turns into "at most".
        f.curve = ResponseCurve::LinearClamped { min: 0.0, max: 100.0, invert: true };
        let (min, max) = f.limits(None);
        assert!(min.is_none() && (max.unwrap() - 50.0).abs() < 0.01);
    }

    #[test]
    fn module_metrics_feed_scores_and_their_absence_changes_nothing() {
        use crate::metrics::tests::{RENT, VIEW};
        let suburbs = build_melbourne_suburbs();
        let transit = TransitNetwork::build_melbourne_default();
        let buildings = generate_melbourne_baseline_buildings(&suburbs, &transit);
        let mut profile = ScoringProfile::melbourne_balanced();
        let rcache = AnchorRoutingCache::compute(&profile, &transit);
        let none = MetricStore::default();
        let run = |p: &ScoringProfile, m: &MetricStore| {
            evaluate_buildings(&ScoreInputs { metrics: m, ..inputs(&suburbs, &buildings, &transit, &[]) }, p, &rcache)
        };
        let before = run(&profile, &none);
        profile.offer([&VIEW, &RENT]);
        profile.offer([&VIEW, &RENT]);
        let view = profile.factors.iter().position(|f| f.id == "test_view").unwrap();
        assert_eq!(view, profile.factors.len() - 1, "offered once; rent already has a factor");
        profile.factors[view].enabled = true;
        assert_eq!(run(&profile, &none)[0].score, before[0].score, "no data, no effect");

        let mut values = vec![100.0; buildings.len()];
        values[1] = 0.0;
        values[2] = f32::NAN;
        let mut column = MetricColumn { spec: &VIEW, vintage: String::new(), remarks: Vec::new(), suburbs: Vec::new(), buildings: values };
        let store = MetricStore::new(vec![column.clone()]);
        let after = run(&profile, &store);
        assert!(after[0].score > before[0].score && after[1].score < before[1].score);
        assert_eq!(after[2].score, before[2].score, "unknown here, so skipped here");
        profile.solo_factor = Some(view);
        let solo = run(&profile, &store);
        assert!(solo[0].score > 0.99 && solo[2].is_no_data());
        // A figure for the suburb does not stand in for a building's missing one, unless there are only
        // figures for suburbs.
        column.suburbs = vec![50.0; suburbs.len()];
        assert!(run(&profile, &MetricStore::new(vec![column.clone()]))[2].is_no_data());
        column.buildings.clear();
        assert!((run(&profile, &MetricStore::new(vec![column]))[2].score - 0.5).abs() < 1e-4);

        // Real rent replaces the built-in estimate, limits included.
        profile.solo_factor = None;
        let dear = MetricColumn { spec: &RENT, vintage: String::new(), remarks: Vec::new(), suburbs: vec![790.0; suburbs.len()], buildings: Vec::new() };
        let store = MetricStore::new(vec![dear]);
        let rent = run(&profile, &store);
        assert!(rent.iter().all(|s| s.is_failed()) && rent[0].score < before[0].score);
        let inputs = ScoreInputs { metrics: &store, ..inputs(&suburbs, &buildings, &transit, &[]) };
        let e = explain(&inputs, Place::Building(0), &profile, &rcache);
        assert!(e.context_rows.iter().any(|r| r.label == "Test Rent" && r.raw_display == "$790/wk" && r.failed));
    }
}
