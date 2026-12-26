use crate::features::FeatureState;
use crate::render::AsyncTileLoader;
use crate::theme::rgb32;
use chrono::Utc;
use eframe::egui::{self, Color32};
use livability_engine::anchors::{LandmarkRelation, LandmarkRelationKind, PersonalAnchor, TravelMode};
use livability_engine::buildings::{BuildingLayer, MAX_BUILDINGS, generate_melbourne_baseline_buildings};
use livability_engine::camera::MapCamera;
use livability_engine::custom_layers::{CustomLayer, load_custom_layers};
use livability_engine::freshness::{DatasetFreshnessRecord, FreshnessStatus};
use livability_engine::geo::{LatLon, haversine_km};
use livability_engine::isochrone::{SurfaceGrid, TimeSurface, travel_time_rgb};
use livability_engine::metrics::{MetricColumn, Outline, MetricStore, dataset_id, load_shapes};
use livability_engine::offline_map::OfflineMap;
use livability_engine::overlays::{OverlayKind, OverlayStack, ResolvedScale, ScaleMode, profile_diff_rgb};
use livability_engine::region::RegionManifest;
use livability_engine::routing::{
    ModeSet, NoiseCorridorLine, RaptorResult, RouteItinerary, TransitMode, TransitNetwork, melbourne_flood_zones,
    melbourne_noise_corridors,
};
use livability_engine::scoring::{
    AnchorRoutingCache, CellScoreVisual, Place, ProfileCompareMode, ScoreBreakdown, ScoreInputs,
    ScoringProfile, combine_compare_scores, evaluate_buildings, evaluate_suburbs, explain, metric_visuals, suburb_minutes,
};
use livability_engine::search::{SearchHit, search_in_memory};
use livability_engine::storage::{AppPaths, init_region_db};
use livability_engine::streets::{Supermarket, load_supermarkets};
use livability_engine::suburbs::{SuburbLayer, build_melbourne_suburbs};
use livability_engine::tiles::{BasemapStyle, CachedBasemapSource, MapTheme, MbtilesTileSource, TileSource};
use livability_engine::user_store::{
    CompareItemKind, PinnedCompareItem, UserPin, UserPolygon, UserPolygonRole, UserStore,
};
use livability_ingest::melbourne::SyncReport;
use livability_ingest::staleness::{freshness_map, load_region_freshness};
use livability_modules::{load_metrics, metrics_of, sync_region};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapTool {
    Pan,
    Select,
    Measure,
    PlaceAnchor,
    AddPin,
    DrawZone,
}

impl MapTool {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Pan => "Pan",
            Self::Select => "Select",
            Self::Measure => "Measure",
            Self::PlaceAnchor => "+ Anchor",
            Self::AddPin => "+ Pin",
            Self::DrawZone => "+ Zone",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selection {
    None,
    Suburb(usize),
    Building(usize),
}

/// What the left panel shows. How places are scored and how the map looks are kept apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum LeftTab {
    #[default]
    Scoring,
    Map,
    Lines,
}

const SESSION_KEY: &str = "session";
/// Label earlier builds seeded for `building:1`, which is a different building in real OSM data.
const LEGACY_SEED_LABEL: &str = "42 Napier St, Fitzroy";

/// Everything restored on the next launch (stored as JSON in `user.db::app_settings`).
#[derive(Serialize, Deserialize)]
struct SessionSettings {
    theme: MapTheme,
    basemap_style: BasemapStyle,
    offline: bool,
    overlays: OverlayStack,
    camera: [f64; 3],
    split_view: bool,
    split_camera: [f64; 3],
    left_panel_open: bool,
    #[serde(default)]
    left_tab: LeftTab,
    right_panel_open: bool,
    profile_id: String,
    compare_profile_id: String,
    compare_mode: ProfileCompareMode,
    /// Modules and features switched off, and extra map layers switched on.
    #[serde(default)]
    off: BTreeSet<String>,
    #[serde(default)]
    extra_layers: BTreeSet<String>,
}

pub struct RegionData {
    transit: TransitNetwork,
    suburbs: SuburbLayer,
    buildings: BuildingLayer,
    freshness: Vec<DatasetFreshnessRecord>,
    custom_layers: Vec<CustomLayer>,
    supermarkets: Vec<Supermarket>,
    metrics: MetricStore,
    official_flood: Vec<Outline>,
}

/// The map shaded by one measurement.
pub struct MetricFill {
    id: String,
    revision: (u64, u64),
    pub suburbs: Arc<Vec<CellScoreVisual>>,
    pub buildings: Arc<Vec<CellScoreVisual>>,
}

/// What a [`TravelMap`] was worked out for.
#[derive(Clone, PartialEq)]
struct TravelKey {
    to: LatLon,
    by: TravelMode,
    using: ModeSet,
    geom_revision: u64,
}

/// Travel time to one anchor, ready to draw and to look up under the pointer.
pub struct TravelMap {
    key: TravelKey,
    pub anchor_name: String,
    pub routes: RaptorResult,
    surface: TimeSurface,
    /// Typical trip from each suburb.
    pub suburb_minutes: Vec<f32>,
    /// Limit and theme the drawing below was made for.
    drawn_for: Option<(f32, MapTheme)>,
    pub image: Option<egui::TextureHandle>,
    /// `(minutes, longest line first)`.
    pub contours: Vec<(f32, Vec<Vec<LatLon>>)>,
}

type SyncResult = Result<(SyncReport, RegionData), String>;

pub struct AppState {
    pub ctx: egui::Context,
    pub paths: AppPaths,
    pub manifest: RegionManifest,
    pub theme: MapTheme,
    pub basemap_style: BasemapStyle,
    pub offline_mode: Arc<AtomicBool>,
    pub tile_loader: AsyncTileLoader,
    pub tile_cache_epoch: u64,

    // Primary camera + optional right-pane building camera for Dual-Scale Split View (View 1 + View 2!)
    pub camera: MapCamera,
    pub split_view: bool,
    pub split_camera: MapCamera,
    pub last_frame_time: Instant,
    pub hover_lat_lon: Option<LatLon>,
    pub hover_suburb_idx: Option<usize>,
    pub hover_building_idx: Option<usize>,
    /// Viewport under the pointer, if any (0 = main/metro pane, 1 = building pane).
    pub hover_pane: Option<u8>,

    // Spatial Data
    pub suburbs: Arc<SuburbLayer>,
    pub buildings: Arc<BuildingLayer>,
    pub transit: TransitNetwork,
    pub noise_corridors: Vec<NoiseCorridorLine>,
    pub flood_zones: Vec<Outline>,
    pub freshness_records: Vec<DatasetFreshnessRecord>,
    pub custom_layers: Vec<CustomLayer>,
    pub supermarkets: Vec<Supermarket>,
    /// Everything the modules measured, and the part of it whose modules are switched on.
    all_metrics: MetricStore,
    pub metrics: MetricStore,
    metrics_revision: u64,
    pub metric_fill: Option<MetricFill>,
    official_flood: Vec<Outline>,
    /// Optional parts of the app and what they keep between frames.
    pub features: FeatureState,
    pub geom_revision: u64,
    pub sync_job: Option<Receiver<SyncResult>>,
    pub sync_notes: Vec<String>,

    // Scoring & Overlays
    pub overlays: OverlayStack,
    pub profiles: Vec<ScoringProfile>,
    pub active_profile_idx: usize,
    pub compare_profile_idx: usize,
    pub compare_mode: ProfileCompareMode,
    pub routing_cache: AnchorRoutingCache,
    /// Travel times for profile B in compare views, with the anchors they were worked out for.
    compare_routes: Option<(Vec<(LatLon, TravelMode, bool)>, AnchorRoutingCache)>,
    pub travel_map: Option<TravelMap>,
    pub travel_grid: Option<SurfaceGrid>,
    pub suburb_scores: Arc<Vec<CellScoreVisual>>,
    /// The active profile's scores without Solo or a comparison.
    pub own_suburb_scores: Arc<Vec<CellScoreVisual>>,
    pub own_building_scores: Arc<Vec<CellScoreVisual>>,
    pub building_scores: Arc<Vec<CellScoreVisual>>,
    pub score_revision: u64,
    pub last_score_ms: f64,

    // User Persistence (`user.db`)
    pub user_store: Option<UserStore>,
    pub user_pins: Vec<UserPin>,
    pub user_polygons: Vec<UserPolygon>,
    pub pinned_compare: Vec<PinnedCompareItem>,
    /// Fingerprint of each profile as last saved, to flag unsaved edits.
    saved_profiles: HashMap<String, String>,
    saved_session: String,
    /// Name being typed for "Save As"; `None` when that row is closed.
    pub save_as_name: Option<String>,
    /// Item whose delete button was pressed once and is waiting for the confirming click.
    pub confirm_delete: Option<String>,

    // Interactive Tools & Modals
    pub active_tool: MapTool,
    pub selection: Selection,
    pub left_panel_open: bool,
    pub left_tab: LeftTab,
    /// Words typed to narrow the Lines tab, and the mode it lists.
    pub line_filter: String,
    pub line_mode: TransitMode,
    /// Line drawn on top of everything else (index into `transit.lines`).
    pub shown_line: Option<usize>,
    pub right_panel_open: bool,
    pub search_query: String,
    pub search_hits: Vec<SearchHit>,
    pub measure_points: Vec<LatLon>,
    pub draft_zone_points: Vec<LatLon>,
    pub draft_zone_name: String,
    pub draft_zone_role: UserPolygonRole,
    pub draft_zone_delta: f32,

    // Modals & status toast
    pub show_data_manager: bool,
    pub show_compare_modal: bool,
    pub show_profile_json_modal: bool,
    pub profile_json_buffer: String,
    pub profile_export_anonymize: bool,
    pub show_pin_modal: bool,
    pub editing_pin: Option<UserPin>,
    pub editing_zone: Option<UserPolygon>,
    pub status_message: Option<String>,
    pub new_anchor_name: String,
    pub new_anchor_mode: TravelMode,
    pub show_add_landmark_rule: bool,
    pub new_lm_idx: usize,
    pub new_lm_kind_idx: usize,
}

impl AppState {
    pub fn initialize(ctx: &egui::Context) -> Self {
        Self::open(ctx, AppPaths::resolve().expect("resolve app paths"))
    }

    pub fn open(ctx: &egui::Context, paths: AppPaths) -> Self {
        let manifest = RegionManifest::melbourne_default().expect("parse melbourne manifest");
        let _ = paths.ensure_dirs(&manifest.region.id);

        // The user store comes first: a saved Offline lock must hold before any tile is requested.
        let user_store = UserStore::open(&paths.user_db).ok();
        let saved_session = user_store
            .as_ref()
            .and_then(|s| s.get_setting(SESSION_KEY))
            .unwrap_or_default();
        let session: Option<SessionSettings> = serde_json::from_str(&saved_session).ok();

        let offline_mode = Arc::new(AtomicBool::new(session.as_ref().is_some_and(|s| s.offline)));
        let tile_source: Arc<dyn TileSource> = {
            let mbtiles = paths.region_mbtiles(&manifest.region.id);
            if mbtiles.exists()
                && let Ok(src) = MbtilesTileSource::open(&mbtiles)
            {
                Arc::new(src)
            } else {
                let offline_map = OfflineMap::at(paths.region_offline_map(&manifest.region.id));
                let cache_db = paths.region_basemap_cache(&manifest.region.id);
                Arc::new(
                    CachedBasemapSource::open(&cache_db, offline_map, Arc::clone(&offline_mode))
                        .expect("open basemap cache"),
                )
            }
        };
        let tile_loader = AsyncTileLoader::spawn(tile_source, Arc::clone(&offline_mode), ctx.clone());

        let noise_corridors = melbourne_noise_corridors();
        // Load from local `melbourne.db` if populated, otherwise seed cleanly on first launch.
        let db_path = paths.region_db(&manifest.region.id);
        let RegionData {
            transit,
            suburbs,
            buildings,
            freshness: freshness_records,
            custom_layers,
            supermarkets,
            metrics: all_metrics,
            official_flood,
        } = load_or_bootstrap_region(&paths, &manifest, &db_path);

        let features = FeatureState::new(
            session.as_ref().map(|s| s.off.clone()).unwrap_or_default(),
            session.as_ref().map(|s| s.extra_layers.clone()).unwrap_or_default(),
        );
        let metrics = all_metrics.without(&metrics_of(features.off.iter().map(String::as_str)));
        let flood_zones = flood_outlines(&metrics, &official_flood);
        let mut profiles = ScoringProfile::builtin_presets();
        profiles.extend(features.presets());
        let mut user_pins = Vec::new();
        let mut user_polygons = Vec::new();
        let mut pinned_compare = Vec::new();

        if let Some(store) = &user_store {
            if let Ok(saved) = store.list_profiles(&manifest.region.id) {
                for sp in saved {
                    if let Some(pos) = profiles.iter().position(|p| p.id == sp.id) {
                        profiles[pos] = sp;
                    } else {
                        profiles.push(sp);
                    }
                }
            }
            user_pins = store.list_pins(&manifest.region.id).unwrap_or_default();
            user_polygons = store.list_polygons(&manifest.region.id).unwrap_or_default();
            pinned_compare = store
                .list_pinned_compare(&manifest.region.id)
                .unwrap_or_default();
        }

        // Seed 3 helpful Melbourne compare defaults if empty so PINNED COMPARE isn't blank on first run.
        if pinned_compare.is_empty() && session.is_none() {
            let defaults = [
                ("suburb:fitzroy", CompareItemKind::Suburb, "fitzroy", "Fitzroy", LatLon::new(-37.8012, 144.9788)),
                ("suburb:carlton_north", CompareItemKind::Suburb, "carlton_north", "Carlton North", LatLon::new(-37.7845, 144.9695)),
                ("building:1", CompareItemKind::Building, "1", LEGACY_SEED_LABEL, LatLon::new(-37.8042, 144.9794)),
            ];
            let now = Utc::now().timestamp();
            for (k, kind, rid, lbl, coord) in defaults {
                let item = PinnedCompareItem {
                    key: k.into(),
                    region_id: manifest.region.id.clone(),
                    kind,
                    ref_id: rid.into(),
                    label: lbl.into(),
                    coord,
                    pinned_at: now,
                };
                if let Some(store) = &user_store {
                    let _ = store.upsert_pinned_compare(&item);
                }
                pinned_compare.push(item);
            }
        }

        reconcile_building_pins(&mut pinned_compare, &buildings, user_store.as_ref());

        // Apply live freshness status onto all profiles.
        let fmap = freshness_map(&freshness_records);
        for p in &mut profiles {
            p.apply_dataset_freshness(&fmap, &metrics);
        }

        let saved_profiles = profiles
            .iter()
            .map(|p| (p.id.clone(), profile_fingerprint(p)))
            .collect();

        let overlays = OverlayStack::restore(
            session.as_ref().map(|s| s.overlays.clone()).unwrap_or_default(),
            &layer_names(&custom_layers),
        );
        let profile_idx = |id: Option<&String>, default: usize| {
            id.and_then(|id| profiles.iter().position(|p| &p.id == id))
                .unwrap_or(default)
        };
        let active_profile_idx = profile_idx(session.as_ref().map(|s| &s.profile_id), 0);
        let compare_profile_idx = profile_idx(session.as_ref().map(|s| &s.compare_profile_id), 1);
        let camera_from = |saved: Option<[f64; 3]>, lat: f64, lon: f64, zoom: f64| {
            let [lat, lon, zoom] = saved.unwrap_or([lat, lon, zoom]);
            MapCamera::new(LatLon::new(lat, lon), zoom)
        };

        // Default selection: Fitzroy (matches Swiss-GIS View 1)
        let default_sel = suburbs
            .find_by_id("fitzroy")
            .map(Selection::Suburb)
            .unwrap_or(Selection::None);

        let mut state = Self {
            ctx: ctx.clone(),
            paths,
            manifest,
            // Locked V1 Swiss-GIS high-contrast daylight paper default
            theme: session.as_ref().map_or(MapTheme::Light, |s| s.theme),
            basemap_style: session.as_ref().map_or(BasemapStyle::default(), |s| s.basemap_style),
            offline_mode,
            tile_loader,
            tile_cache_epoch: 0,
            camera: camera_from(session.as_ref().map(|s| s.camera), -37.8136, 144.9720, 12.1),
            split_view: session.as_ref().is_some_and(|s| s.split_view),
            split_camera: camera_from(session.as_ref().map(|s| s.split_camera), -37.8044, 144.9792, 16.4),
            last_frame_time: Instant::now(),
            hover_lat_lon: None,
            hover_suburb_idx: None,
            hover_building_idx: None,
            hover_pane: None,
            suburbs: Arc::new(suburbs),
            buildings: Arc::new(buildings),
            transit,
            noise_corridors,
            flood_zones,
            freshness_records,
            custom_layers,
            supermarkets,
            all_metrics,
            metrics,
            metrics_revision: 0,
            metric_fill: None,
            official_flood,
            features,
            geom_revision: 1,
            sync_job: None,
            sync_notes: Vec::new(),
            overlays,
            profiles,
            active_profile_idx,
            compare_profile_idx,
            compare_mode: session.as_ref().map_or(ProfileCompareMode::Single, |s| s.compare_mode),
            routing_cache: AnchorRoutingCache::from_raptors(Vec::new()),
            travel_map: None,
            travel_grid: None,
            suburb_scores: Arc::new(Vec::new()),
            own_suburb_scores: Arc::new(Vec::new()),
            own_building_scores: Arc::new(Vec::new()),
            building_scores: Arc::new(Vec::new()),
            score_revision: 0,
            last_score_ms: 0.0,
            user_store,
            user_pins,
            user_polygons,
            pinned_compare,
            saved_profiles,
            saved_session,
            save_as_name: None,
            confirm_delete: None,
            active_tool: MapTool::Select,
            selection: default_sel,
            left_panel_open: session.as_ref().is_none_or(|s| s.left_panel_open),
            left_tab: session.as_ref().map(|s| s.left_tab).unwrap_or_default(),
            line_filter: String::new(),
            line_mode: TransitMode::Bus,
            shown_line: None,
            compare_routes: None,
            right_panel_open: session.as_ref().is_none_or(|s| s.right_panel_open),
            search_query: String::new(),
            search_hits: Vec::new(),
            measure_points: Vec::new(),
            draft_zone_points: Vec::new(),
            draft_zone_name: "Preferred Pocket".into(),
            draft_zone_role: UserPolygonRole::PreferredBonus,
            draft_zone_delta: 8.0,
            show_data_manager: false,
            show_compare_modal: false,
            show_profile_json_modal: false,
            profile_json_buffer: String::new(),
            profile_export_anonymize: true,
            show_pin_modal: false,
            editing_pin: None,
            editing_zone: None,
            status_message: None,
            new_anchor_name: "Partner Work / Gym".into(),
            new_anchor_mode: TravelMode::Transit,
            show_add_landmark_rule: false,
            new_lm_idx: 1,
            new_lm_kind_idx: 0,
        };
        state.recompute_routing_and_scores();
        state
    }

    pub fn active_profile(&self) -> &ScoringProfile {
        &self.profiles[self.active_profile_idx]
    }

    pub fn active_profile_mut(&mut self) -> &mut ScoringProfile {
        &mut self.profiles[self.active_profile_idx]
    }

    pub fn recompute_routing_and_scores(&mut self) {
        let prof = &self.profiles[self.active_profile_idx];
        self.routing_cache = AnchorRoutingCache::compute(prof, &self.transit);
        self.recompute_scores();
    }

    pub fn has_buildings(&self, suburb: usize) -> bool {
        self.buildings.suburb_has_buildings.get(suburb).copied().unwrap_or(false)
    }

    /// The anchor the travel-time layer is about.
    pub fn travel_anchor(&self) -> Option<usize> {
        let anchors = &self.active_profile().anchors;
        let chosen = self.overlays.travel.anchor_id.as_ref();
        chosen
            .and_then(|id| anchors.iter().position(|a| &a.id == id))
            .or_else(|| anchors.iter().position(|a| a.enabled))
    }

    /// Bring the travel-time layer up to date with its settings. Cheap when nothing changed.
    pub fn refresh_travel_map(&mut self) {
        if !self.overlays.is_visible(&OverlayKind::TransitIsochrone) {
            return;
        }
        let Some(idx) = self.travel_anchor() else {
            self.travel_map = None;
            return;
        };
        let view = &self.overlays.travel;
        let anchor = &self.profiles[self.active_profile_idx].anchors[idx];
        let using = if view.by == TravelMode::Transit { view.using } else { ModeSet::ALL };
        let key = TravelKey { to: anchor.coord, by: view.by, using, geom_revision: self.geom_revision };
        let grid = self
            .travel_grid
            .get_or_insert_with(|| SurfaceGrid::new(self.transit.streets().map(|s| &**s)));
        if self.travel_map.as_ref().is_none_or(|m| m.key != key) {
            // The scores have already needed this very search, unless some vehicles are left out.
            let known = (anchor.mode == key.by && using == ModeSet::ALL)
                .then(|| self.routing_cache.raptors.get(idx).filter(|r| r.anchor_coord == key.to))
                .flatten();
            let routes =
                known.cloned().unwrap_or_else(|| self.transit.compute_for_mode(key.to, key.by, using));
            self.travel_map = Some(TravelMap {
                surface: TimeSurface::new(grid, &self.transit, &routes, key.by),
                suburb_minutes: self
                    .suburbs
                    .suburbs
                    .iter()
                    .map(|s| suburb_minutes(s, key.by, &routes, &self.transit))
                    .collect(),
                key,
                anchor_name: String::new(),
                routes,
                drawn_for: None,
                image: None,
                contours: Vec::new(),
            });
        }
        let map = self.travel_map.as_mut().expect("filled above");
        map.anchor_name.clone_from(&anchor.name);
        let look = (view.limit_min, self.theme);
        if map.drawn_for != Some(look) {
            let dark = self.theme == MapTheme::Dark;
            let pixels = map.surface.minutes.iter().map(|&m| {
                if m <= view.limit_min { rgb32(travel_time_rgb(m, view.limit_min, dark)) } else { Color32::TRANSPARENT }
            });
            let image = egui::ColorImage { size: [map.surface.cols, map.surface.rows], pixels: pixels.collect() };
            map.image = Some(self.ctx.load_texture("travel_time", image, egui::TextureOptions::LINEAR));
            map.contours = view
                .contour_minutes()
                .map(|m| {
                    let mut lines = map.surface.contour(grid, m);
                    lines.sort_by_key(|l| std::cmp::Reverse(l.len()));
                    (m, lines)
                })
                .collect();
            map.drawn_for = Some(look);
        }
    }

    /// Trip from a point under the current travel-time settings.
    pub fn travel_trip(&self, from: LatLon) -> Option<RouteItinerary> {
        let map = self.travel_map.as_ref()?;
        Some(self.transit.travel_time_for_mode(&map.routes, map.key.by, from))
    }

    pub fn inputs(&self) -> ScoreInputs<'_> {
        ScoreInputs {
            suburbs: &self.suburbs,
            buildings: &self.buildings,
            transit: &self.transit,
            metrics: &self.metrics,
            zones: &self.user_polygons,
        }
    }

    /// The selected place, if it still exists.
    pub fn selected_place(&self) -> Option<Place> {
        match self.selection {
            Selection::Suburb(i) => (i < self.suburbs.len()).then_some(Place::Suburb(i)),
            Selection::Building(i) => (i < self.buildings.len()).then_some(Place::Building(i)),
            Selection::None => None,
        }
    }

    /// How a place got its score under the active profile.
    pub fn explain(&self, place: Place) -> Option<ScoreBreakdown> {
        let known = match place {
            Place::Suburb(i) => i < self.suburbs.len(),
            Place::Building(i) => i < self.buildings.len(),
        };
        known.then(|| explain(&self.inputs(), place, self.active_profile(), &self.routing_cache))
    }

    /// Select a place and move the map there.
    pub fn show_place(&mut self, place: Place, at: LatLon) {
        match place {
            Place::Suburb(i) => {
                self.selection = Selection::Suburb(i);
                self.fly_to(at, 13.4, false);
            }
            Place::Building(i) => {
                self.selection = Selection::Building(i);
                self.fly_to(at, 16.6, true);
            }
        }
    }

    pub fn freshness_of(&self, metric: &str) -> FreshnessStatus {
        let id = dataset_id(metric);
        let known = self.freshness_records.iter().find(|r| r.dataset_id == id);
        known.map_or(FreshnessStatus::Fresh, |r| r.status.clone())
    }

    /// Everything measured, whether switched on or not.
    /// Measurements made by an earlier version, which have to be worked out again.
    pub fn outdated_metrics(&self) -> usize {
        let made = |id: &str| self.freshness_records.iter().any(|r| r.dataset_id == dataset_id(id));
        livability_modules::specs().filter(|s| made(s.id) && self.all_metrics.get(s.id).is_none()).count()
    }

    pub fn metrics_loaded(&self) -> &MetricStore {
        &self.all_metrics
    }

    /// The measurement the map is shaded by, if it is not the score.
    pub fn shaded_metric(&self) -> Option<&MetricColumn> {
        self.metrics.get(&self.metric_fill.as_ref()?.id)
    }

    /// What the map's colour says about a place, in a few characters.
    pub fn shade_text(&self, place: Place) -> String {
        if let Some(c) = self.shaded_metric() {
            let own = match place {
                Place::Suburb(i) => c.at_suburb(i),
                Place::Building(i) => {
                    let parent = self.buildings.parent_suburb_indices.get(i).copied().flatten();
                    c.at_home(i, parent)
                }
            };
            return own.map_or("—".into(), |v| c.spec.show(v));
        }
        let score = match place {
            Place::Suburb(i) => self.suburb_scores.get(i),
            Place::Building(i) => self.building_scores.get(i),
        };
        score.map_or("—".into(), |v| self.score_text(*v))
    }

    /// Switch modules or features on or off.
    pub fn set_enabled(&mut self, ids: &[&str], on: bool) {
        for id in ids {
            if on {
                self.features.off.remove(*id);
            } else {
                self.features.off.insert((*id).to_owned());
            }
        }
        self.apply_switches();
    }

    /// Bring metrics and preset profiles in line with what is switched on.
    fn apply_switches(&mut self) {
        self.metrics = self.all_metrics.without(&metrics_of(self.features.off.iter().map(String::as_str)));
        self.metrics_revision += 1;
        self.flood_zones = flood_outlines(&self.metrics, &self.official_flood);
        let [active, compare] =
            [self.active_profile_idx, self.compare_profile_idx].map(|i| self.profiles[i.min(self.profiles.len() - 1)].id.clone());
        let on: Vec<ScoringProfile> = self.features.presets();
        let edited: Vec<String> = match &self.user_store {
            Some(s) => s.list_profiles(&self.manifest.region.id).unwrap_or_default().into_iter().map(|p| p.id).collect(),
            None => Vec::new(),
        };
        // A preset somebody has changed is theirs to keep, saved or not.
        let presets = FeatureState::all_preset_ids();
        let changed: Vec<bool> = (0..self.profiles.len()).map(|i| self.profile_is_dirty(i)).collect();
        let mut changed = changed.into_iter();
        self.profiles.retain(|p| {
            let changed = changed.next().unwrap_or(false) || edited.contains(&p.id);
            changed || !presets.contains(&p.id) || on.iter().any(|q| q.id == p.id)
        });
        for p in on {
            if !self.profiles.iter().any(|q| q.id == p.id) {
                self.saved_profiles.insert(p.id.clone(), profile_fingerprint(&p));
                self.profiles.push(p);
            }
        }
        let find = |id: &str| self.profiles.iter().position(|p| p.id == id);
        let (a, c) = (find(&active).unwrap_or(0), find(&compare).unwrap_or(0));
        (self.active_profile_idx, self.compare_profile_idx) = (a, c);
        let fmap = freshness_map(&self.freshness_records);
        for p in &mut self.profiles {
            p.apply_dataset_freshness(&fmap, &self.metrics);
        }
        self.recompute_routing_and_scores();
    }

    /// Bring the single-measurement shading up to date. Cheap when nothing changed.
    pub fn refresh_metric_fill(&mut self) {
        let wanted = self.overlays.metric.as_deref().filter(|_| !self.overlays.shades_travel_time());
        let column = wanted.and_then(|id| self.metrics.get(id));
        let revision = (self.geom_revision, self.metrics_revision);
        let current = self.metric_fill.as_ref().map(|f| (f.id.as_str(), f.revision));
        if column.map(|c| (c.spec.id, revision)) == current {
            return;
        }
        let fill = column.map(|c| MetricFill {
            id: c.spec.id.to_owned(),
            revision,
            suburbs: Arc::new(metric_visuals(&self.inputs(), c, false)),
            buildings: Arc::new(metric_visuals(&self.inputs(), c, true)),
        });
        self.metric_fill = fill;
        // The map uploads colours again whenever this number changes.
        self.score_revision += 1;
    }

    /// What the map is coloured by: suburbs, then buildings.
    pub fn shown_fill(&self) -> (&Arc<Vec<CellScoreVisual>>, &Arc<Vec<CellScoreVisual>>) {
        match &self.metric_fill {
            Some(f) => (&f.suburbs, &f.buildings),
            None => (&self.suburb_scores, &self.building_scores),
        }
    }

    pub fn recompute_scores(&mut self) {
        let t0 = Instant::now();
        let prof_a = &self.profiles[self.active_profile_idx];
        let sub_a = evaluate_suburbs(&self.inputs(), prof_a, &self.routing_cache);
        let bld_a = evaluate_buildings(&self.inputs(), prof_a, &self.routing_cache);

        let (sub_final, bld_final) = if self.compare_mode == ProfileCompareMode::Single {
            (sub_a, bld_a)
        } else {
            let prof_b = &self.profiles[self.compare_profile_idx.min(self.profiles.len() - 1)];
            let anchors: Vec<_> = prof_b.anchors.iter().map(|a| (a.coord, a.mode, a.enabled)).collect();
            if self.compare_routes.as_ref().is_none_or(|(key, _)| *key != anchors) {
                self.compare_routes = Some((anchors, AnchorRoutingCache::compute(prof_b, &self.transit)));
            }
            let rcache_b = &self.compare_routes.as_ref().expect("filled above").1;
            let sub_b = evaluate_suburbs(&self.inputs(), prof_b, rcache_b);
            let bld_b = evaluate_buildings(&self.inputs(), prof_b, rcache_b);
            (
                combine_compare_scores(&sub_a, &sub_b, self.compare_mode),
                combine_compare_scores(&bld_a, &bld_b, self.compare_mode),
            )
        };

        // Tables and reports go by the profile itself, whatever Solo or a comparison shows on the map.
        let plain = self.active_profile().solo_factor.is_none() && self.compare_mode == ProfileCompareMode::Single;
        let own = (!plain).then(|| {
            let mut profile = self.active_profile().clone();
            profile.solo_factor = None;
            let (inputs, routes) = (self.inputs(), &self.routing_cache);
            (evaluate_suburbs(&inputs, &profile, routes), evaluate_buildings(&inputs, &profile, routes))
        });
        self.suburb_scores = Arc::new(sub_final);
        self.building_scores = Arc::new(bld_final);
        (self.own_suburb_scores, self.own_building_scores) = match own {
            Some((s, b)) => (Arc::new(s), Arc::new(b)),
            None => (Arc::clone(&self.suburb_scores), Arc::clone(&self.building_scores)),
        };
        self.score_revision += 1;
        self.last_score_ms = t0.elapsed().as_secs_f64() * 1000.0;
    }

    pub fn save_active_profile(&mut self) {
        let region_id = self.manifest.region.id.clone();
        let mut prof = self.profiles[self.active_profile_idx].clone();
        prof.solo_factor = None; // Solo is a viewing aid, not part of the profile.
        if let Some(store) = &self.user_store {
            if let Err(e) = store.save_profile(&region_id, &prof) {
                self.status_message = Some(format!("Failed to save profile: {e}"));
            } else {
                self.saved_profiles.insert(prof.id.clone(), profile_fingerprint(&prof));
                self.status_message = Some(format!("Saved profile '{}' to user.db", prof.name));
            }
        }
    }

    pub fn update_search(&mut self) {
        self.search_hits = search_in_memory(
            &self.search_query,
            &self.suburbs,
            &self.buildings,
            &self.transit,
            &self.manifest.landmarks,
            &self.user_pins,
            8,
        );
    }

    pub fn pin_selection_to_compare(&mut self) {
        let now = Utc::now().timestamp();
        let item = match self.selection {
            Selection::Suburb(idx) => self.suburbs.suburbs.get(idx).map(|s| PinnedCompareItem {
                key: format!("suburb:{}", s.id),
                region_id: self.manifest.region.id.clone(),
                kind: CompareItemKind::Suburb,
                ref_id: s.id.clone(),
                label: s.name.clone(),
                coord: s.centroid,
                pinned_at: now,
            }),
            Selection::Building(idx) => self.buildings.buildings.get(idx).map(|b| PinnedCompareItem {
                key: format!("building:{}", b.id),
                region_id: self.manifest.region.id.clone(),
                kind: CompareItemKind::Building,
                ref_id: b.id.to_string(),
                label: b.address.clone(),
                coord: b.centroid,
                pinned_at: now,
            }),
            Selection::None => None,
        };
        if let Some(it) = item
            && !self.pinned_compare.iter().any(|p| p.key == it.key)
        {
            if let Some(store) = &self.user_store {
                let _ = store.upsert_pinned_compare(&it);
            }
            self.pinned_compare.push(it);
        }
    }

    pub fn remove_pinned_compare(&mut self, key: &str) {
        self.pinned_compare.retain(|p| p.key != key);
        if let Some(store) = &self.user_store {
            let _ = store.delete_pinned_compare(key);
        }
    }

    pub fn add_anchor_at(&mut self, coord: LatLon) {
        let name = if self.new_anchor_name.trim().is_empty() {
            format!("Anchor {}", self.active_profile().anchors.len() + 1)
        } else {
            self.new_anchor_name.trim().to_string()
        };
        let mode = self.new_anchor_mode;
        let id = format!("anchor_{}", Utc::now().timestamp_millis());
        self.active_profile_mut().anchors.push(PersonalAnchor {
            id,
            name: name.clone(),
            coord,
            mode,
            max_minutes: Some(35.0),
            ideal_minutes: 15.0,
            weight: 0.20,
            enabled: true,
        });
        self.set_tool(MapTool::Select);
        self.recompute_routing_and_scores();
        self.status_message = Some(format!("Placed anchor '{name}' ({})", mode.label()));
    }

    pub fn commit_draft_zone(&mut self) {
        if self.draft_zone_points.len() < 3 {
            return;
        }
        let poly = UserPolygon {
            id: format!("zone_{}", Utc::now().timestamp_millis()),
            region_id: self.manifest.region.id.clone(),
            name: if self.draft_zone_name.trim().is_empty() {
                "Custom Zone".into()
            } else {
                self.draft_zone_name.trim().to_string()
            },
            role: self.draft_zone_role,
            score_delta: self.draft_zone_delta,
            polygon: std::mem::take(&mut self.draft_zone_points),
            notes: String::new(),
        };
        if let Some(store) = &self.user_store {
            let _ = store.upsert_polygon(&poly);
        }
        self.user_polygons.push(poly);
        self.set_tool(MapTool::Select);
        self.recompute_scores();
        self.status_message = Some("Saved custom polygon zone to user.db".into());
    }

    pub fn add_landmark_relation(&mut self) {
        let Some(lm) = self.manifest.landmarks.get(self.new_lm_idx).cloned() else {
            return;
        };
        let (kind, suffix) = match self.new_lm_kind_idx {
            0 => (
                LandmarkRelationKind::Proximity {
                    ideal_km: 2.0,
                    decay_km: 7.0,
                },
                "Near (≤2 km)",
            ),
            1 => (
                LandmarkRelationKind::AvoidanceBuffer {
                    min_km: 4.0,
                    clear_km: 12.0,
                },
                "Avoid (>4 km)",
            ),
            2 => (
                LandmarkRelationKind::SweetSpotBand {
                    low_km: 2.0,
                    high_km: 8.0,
                    falloff_km: 5.0,
                },
                "Band (2–8 km)",
            ),
            _ => (
                LandmarkRelationKind::BearingSector {
                    center_deg: 65.0,
                    half_width_deg: 50.0,
                },
                "NE–E Sector",
            ),
        };
        let coord = lm.coord();
        let rel = LandmarkRelation {
            id: format!("lm_{}_{}", lm.id, Utc::now().timestamp_millis()),
            label: format!("{}: {suffix}", lm.name),
            landmark_id: lm.id,
            landmark_name: lm.name,
            landmark_coord: coord,
            kind,
            weight: 0.12,
            enabled: true,
            hard_dealbreaker: false,
            show_on_map: true,
        };
        self.active_profile_mut().landmark_relations.push(rel);
        self.show_add_landmark_rule = false;
        self.recompute_scores();
    }

    /// Start a sync on a background thread; `poll_sync` applies the result.
    pub fn start_region_sync(&mut self, online: bool) {
        if self.sync_job.is_some() {
            return;
        }
        if online && self.is_offline() {
            self.status_message = Some("Offline mode is on: go Online first to sync".into());
            return;
        }
        let (tx, rx) = mpsc::channel();
        let (paths, manifest, ctx) = (self.paths.clone(), self.manifest.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let result = sync_region(&paths, online)
                .map(|report| {
                    let db_path = paths.region_db(&manifest.region.id);
                    (report, load_or_bootstrap_region(&paths, &manifest, &db_path))
                })
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(result);
            ctx.request_repaint();
        });
        self.sync_job = Some(rx);
        self.sync_notes.clear();
    }

    pub fn poll_sync(&mut self) {
        let Some(rx) = &self.sync_job else { return };
        let result = match rx.try_recv() {
            Ok(r) => r,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err("sync thread stopped unexpectedly".into()),
        };
        self.sync_job = None;
        match result {
            Ok((report, data)) => {
                self.apply_region_data(data);
                let skipped = report.notes.iter().filter(|n| n.contains("skipped")).count();
                self.status_message = Some(format!(
                    "Region pack ready: {} suburbs, {} buildings{}",
                    report.suburbs_count,
                    report.buildings_count,
                    if skipped > 0 { format!(" ({skipped} areas failed, see Data Manager)") } else { String::new() }
                ));
                self.sync_notes = report.notes;
            }
            Err(e) => self.status_message = Some(format!("Sync failed: {e}")),
        }
    }

    fn apply_region_data(&mut self, data: RegionData) {
        // Indices are only valid for the old layers, so carry the selection over by identity.
        let selected = match self.selection {
            Selection::Suburb(i) => self.suburbs.suburbs.get(i).map(|s| (Some(s.id.clone()), s.centroid)),
            Selection::Building(i) => self.buildings.buildings.get(i).map(|b| (None, b.centroid)),
            Selection::None => None,
        };
        self.transit = data.transit;
        self.shown_line = None;
        self.compare_routes = None;
        self.suburbs = Arc::new(data.suburbs);
        self.buildings = Arc::new(data.buildings);
        self.freshness_records = data.freshness;
        self.custom_layers = data.custom_layers;
        self.supermarkets = data.supermarkets;
        self.all_metrics = data.metrics;
        self.official_flood = data.official_flood;
        self.travel_grid = None;
        self.travel_map = None;
        self.selection = match selected {
            Some((Some(id), _)) => self.suburbs.find_by_id(&id).map(Selection::Suburb),
            Some((None, at)) => building_near(&self.buildings, at).map(Selection::Building),
            None => None,
        }
        .unwrap_or(Selection::None);
        self.hover_building_idx = None;
        self.hover_suburb_idx = None;

        reconcile_building_pins(&mut self.pinned_compare, &self.buildings, self.user_store.as_ref());
        self.overlays = OverlayStack::restore(self.overlays.clone(), &layer_names(&self.custom_layers));
        self.geom_revision += 1;
        self.apply_switches();
    }

    pub fn toggle_offline(&mut self) {
        let cur = self.offline_mode.load(Ordering::Relaxed);
        self.offline_mode.store(!cur, Ordering::Relaxed);
        self.tile_cache_epoch += 1;
        self.tile_loader.reset();
    }

    // --- Score display ---

    pub fn is_diff(&self) -> bool {
        self.compare_mode == ProfileCompareMode::DeltaAB
    }

    /// Score as shown in chrome: `68`, or a signed A − B difference such as `+5` in Profile Diff.
    pub fn score_text(&self, v: CellScoreVisual) -> String {
        if v.is_no_data() {
            "—".into()
        } else if self.is_diff() {
            let d = ((v.score - 0.5) * 100.0).round() as i32;
            if d == 0 { "0".into() } else { format!("{d:+}") }
        } else {
            format!("{:.0}", v.score * 100.0)
        }
    }

    pub fn score_phrase(&self, v: CellScoreVisual) -> String {
        if v.is_no_data() {
            "no estimate here".into()
        } else if self.is_diff() {
            format!("A − B {}", self.score_text(v))
        } else {
            format!("Score {}/100", self.score_text(v))
        }
    }

    /// The colour the map uses for this score under the current palette and compare mode.
    pub fn score_color(&self, score: f32) -> Color32 {
        rgb32(if self.is_diff() {
            profile_diff_rgb(score)
        } else {
            self.overlays.palette.rgb(score, self.overlays.pass_bar / 100.0)
        })
    }

    // --- Navigation ---

    /// Show a place in whichever pane suits it: in Split View the metro pane keeps its overview.
    pub fn fly_to(&mut self, coord: LatLon, zoom: f64, building_scale: bool) {
        if self.split_view {
            self.split_camera.jump_to(coord, if building_scale { zoom.max(16.0) } else { 16.3 });
            self.camera.jump_to(coord, if building_scale { 13.0 } else { zoom.min(13.8) });
            return;
        }
        self.camera.jump_to(coord, zoom);
        // A forced scale could hide the very thing we are flying to.
        let hides_target = match self.overlays.scale_mode {
            ScaleMode::Suburb => building_scale,
            ScaleMode::Building => !building_scale,
            ScaleMode::Auto => false,
        };
        if hides_target {
            self.overlays.scale_mode = ScaleMode::Auto;
        }
    }

    /// Draw a line on top of the map, moving the view to it if asked; the same line again hides it.
    pub fn toggle_line(&mut self, line: usize, fly: bool) {
        if self.shown_line == Some(line) {
            self.shown_line = None;
            return;
        }
        self.shown_line = Some(line);
        self.overlays.overlays_enabled = true;
        let points = || self.transit.lines[line].shapes.iter().flatten();
        let span = |v: fn(&LatLon) -> f64| {
            points().map(v).fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), x| (lo.min(x), hi.max(x)))
        };
        let ((south, north), (west, east)) = (span(|p| p.lat), span(|p| p.lon));
        if fly && south.is_finite() {
            // One zoom level halves the span; 0.35 degrees of longitude fills a window at zoom 11.
            let widest = (east - west).max((north - south) * 2.0).max(0.01);
            let zoom = (11.0 + (0.35 / widest).log2()).clamp(10.5, 14.4);
            self.camera.jump_to(LatLon::new((south + north) / 2.0, (west + east) / 2.0), zoom);
        }
    }

    pub fn toggle_split(&mut self) {
        self.split_view = !self.split_view;
        if !self.split_view {
            return;
        }
        if self.camera.zoom >= 14.5 {
            // Already at street level: that becomes the building pane, metro pane zooms out.
            self.split_camera = self.camera.clone();
            self.camera.zoom = 12.4;
        } else {
            let at = match self.selection {
                Selection::Suburb(i) => self.suburbs.suburbs.get(i).map(|s| s.centroid),
                Selection::Building(i) => self.buildings.buildings.get(i).map(|b| b.centroid),
                Selection::None => None,
            };
            self.split_camera
                .jump_to(at.unwrap_or_else(|| self.camera.center_lat_lon()), 16.3);
        }
    }

    pub fn set_tool(&mut self, tool: MapTool) {
        self.active_tool = tool;
        if matches!(tool, MapTool::PlaceAnchor | MapTool::AddPin | MapTool::DrawZone) {
            // Otherwise whatever gets placed would be saved but stay invisible.
            self.overlays.overlays_enabled = true;
            for l in &mut self.overlays.layers {
                l.visible |= l.kind == OverlayKind::UserAnnotations;
            }
        }
        if tool != MapTool::Measure {
            self.measure_points.clear();
        }
        if tool != MapTool::DrawZone {
            self.draft_zone_points.clear();
        }
    }

    // --- Pins & zones ---

    pub fn save_zone(&mut self, zone: UserPolygon) {
        if let Some(store) = &self.user_store
            && let Err(e) = store.upsert_polygon(&zone)
        {
            self.status_message = Some(format!("Failed to save zone: {e}"));
            return;
        }
        if let Some(slot) = self.user_polygons.iter_mut().find(|z| z.id == zone.id) {
            *slot = zone;
        }
        self.recompute_scores();
        self.status_message = Some("Saved zone".into());
    }

    pub fn delete_pin(&mut self, id: &str) {
        self.user_pins.retain(|p| p.id != id);
        if let Some(store) = &self.user_store {
            let _ = store.delete_pin(id);
        }
        self.status_message = Some("Deleted pin".into());
    }

    pub fn delete_zone(&mut self, id: &str) {
        self.user_polygons.retain(|z| z.id != id);
        if let Some(store) = &self.user_store {
            let _ = store.delete_polygon(id);
        }
        self.recompute_scores();
        self.status_message = Some("Deleted zone".into());
    }

    // --- Profiles ---

    pub fn profile_is_dirty(&self, idx: usize) -> bool {
        let p = &self.profiles[idx];
        self.saved_profiles.get(&p.id) != Some(&profile_fingerprint(p))
    }

    pub fn is_builtin_profile(id: &str) -> bool {
        ScoringProfile::builtin_presets().iter().any(|p| p.id == id) || FeatureState::all_preset_ids().iter().any(|p| p == id)
    }

    pub fn save_profile_as(&mut self, name: &str) {
        let mut copy = self.active_profile().clone();
        copy.id = format!("user_{}", Utc::now().timestamp_millis());
        copy.name = name.trim().to_owned();
        // The edits move to the copy; the original goes back to its last saved state.
        let source = &mut self.profiles[self.active_profile_idx];
        if let Some(saved) = self
            .saved_profiles
            .get(&source.id)
            .and_then(|json| serde_json::from_str::<ScoringProfile>(json).ok())
        {
            *source = saved;
            source.apply_dataset_freshness(&freshness_map(&self.freshness_records), &self.metrics);
        }
        self.profiles.push(copy);
        self.active_profile_idx = self.profiles.len() - 1;
        self.save_active_profile();
        self.recompute_routing_and_scores();
    }

    pub fn delete_active_profile(&mut self) {
        let id = self.active_profile().id.clone();
        if Self::is_builtin_profile(&id) {
            return;
        }
        if let Some(store) = &self.user_store {
            let _ = store.delete_profile(&id);
        }
        self.profiles.remove(self.active_profile_idx);
        self.saved_profiles.remove(&id);
        if self.compare_profile_idx > self.active_profile_idx {
            self.compare_profile_idx -= 1;
        }
        self.active_profile_idx = 0;
        self.compare_profile_idx = self.compare_profile_idx.min(self.profiles.len() - 1);
        self.recompute_routing_and_scores();
        self.status_message = Some("Deleted profile".into());
    }

    // --- Session settings ---

    fn session(&self) -> SessionSettings {
        let cam = |c: &MapCamera| {
            let ll = c.center_lat_lon();
            [ll.lat, ll.lon, c.zoom]
        };
        SessionSettings {
            theme: self.theme,
            basemap_style: self.basemap_style,
            offline: self.is_offline(),
            overlays: self.overlays.clone(),
            camera: cam(&self.camera),
            split_view: self.split_view,
            split_camera: cam(&self.split_camera),
            left_panel_open: self.left_panel_open,
            left_tab: self.left_tab,
            right_panel_open: self.right_panel_open,
            profile_id: self.active_profile().id.clone(),
            compare_profile_id: self.profiles[self.compare_profile_idx].id.clone(),
            compare_mode: self.compare_mode,
            off: self.features.off.clone(),
            extra_layers: self.features.layers_on.clone(),
        }
    }

    /// Write the session to `user.db` if it changed since the last call.
    pub fn save_session_if_changed(&mut self) {
        let Ok(json) = serde_json::to_string(&self.session()) else { return };
        if json != self.saved_session
            && let Some(store) = &self.user_store
            && store.set_setting(SESSION_KEY, &json).is_ok()
        {
            self.saved_session = json;
        }
    }

    pub fn is_offline(&self) -> bool {
        self.offline_mode.load(Ordering::Relaxed)
    }

    /// Worst freshness among the datasets behind the scores at `scale`, with that dataset's id.
    /// Every dataset covers the whole region, so this is one value per scale, not per polygon.
    pub fn audit_severity(&self, scale: ResolvedScale) -> (u8, String) {
        let prof = self.active_profile();
        let mut ids: Vec<String> = prof
            .factors
            .iter()
            .filter(|f| f.enabled)
            .map(|f| match self.metrics.for_factor(f.metric) {
                Some(c) => dataset_id(c.spec.id),
                None => f.dataset_id.clone(),
            })
            .collect();
        if prof.anchors.iter().any(|a| a.enabled && a.mode == TravelMode::Transit) {
            ids.push("ptv_gtfs".into());
        }
        if scale == ResolvedScale::Building {
            ids.push("osm_melbourne".into());
        }
        self.freshness_records
            .iter()
            .filter(|r| ids.contains(&r.dataset_id))
            .max_by_key(|r| r.status.severity())
            .map_or((0, "no tracked dataset".into()), |r| {
                (r.status.severity(), format!("{} {}", r.dataset_id, r.status.short_tag()))
            })
    }

    pub fn flagged_dataset_count(&self) -> usize {
        self.freshness_records
            .iter()
            .filter(|r| r.status.is_flagged())
            .count()
    }
}

fn load_or_bootstrap_region(
    paths: &AppPaths,
    manifest: &RegionManifest,
    db_path: &std::path::Path,
) -> RegionData {
    if !db_path.exists() {
        let _ = sync_region(paths, false);
    }
    if let Ok(conn) = init_region_db(db_path) {
        let transit = TransitNetwork::load_or_default(&conn);
        let subs = SuburbLayer::load_from_db(&conn)
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(build_melbourne_suburbs);
        let mut blds = BuildingLayer::load_from_db(&conn, &subs, None, MAX_BUILDINGS)
            .ok()
            .filter(|b| !b.is_empty())
            .unwrap_or_else(|| generate_melbourne_baseline_buildings(&subs, &transit));
        blds.link_streets(transit.streets());
        let fresh = load_region_freshness(&conn, manifest).unwrap_or_default();
        let metrics = load_metrics(&conn, &blds, subs.len());
        let official_flood = load_shapes(&conn, "flood_zone").unwrap_or_default();
        return RegionData {
            transit,
            suburbs: subs,
            buildings: blds,
            freshness: fresh,
            custom_layers: load_custom_layers(&conn).unwrap_or_default(),
            supermarkets: load_supermarkets(&conn).unwrap_or_default(),
            metrics,
            official_flood,
        };
    }
    let subs = build_melbourne_suburbs();
    let transit = TransitNetwork::build_melbourne_default();
    let blds = generate_melbourne_baseline_buildings(&subs, &transit);
    RegionData {
        transit,
        suburbs: subs,
        buildings: blds,
        freshness: Vec::new(),
        custom_layers: Vec::new(),
        supermarkets: Vec::new(),
        metrics: MetricStore::default(),
        official_flood: Vec::new(),
    }
}

/// What the flood layer shows: the same areas the dealbreaker goes by.
fn flood_outlines(metrics: &MetricStore, official: &[Outline]) -> Vec<Outline> {
    if metrics.flood().is_some() && !official.is_empty() {
        official.to_vec()
    } else {
        melbourne_flood_zones().into_iter().map(|z| vec![z.polygon]).collect()
    }
}

fn layer_names(layers: &[CustomLayer]) -> Vec<(String, String)> {
    layers.iter().map(|l| (l.id.clone(), l.name.clone())).collect()
}

/// Serialized form of a profile's user-editable content (ignores live freshness and Solo).
fn profile_fingerprint(profile: &ScoringProfile) -> String {
    let mut p = profile.clone();
    p.solo_factor = None;
    for f in &mut p.factors {
        f.freshness = FreshnessStatus::Fresh;
    }
    serde_json::to_string(&p).unwrap_or_default()
}

/// Building whose centroid is within 15 m of `at`, else the one containing it.
fn building_near(buildings: &BuildingLayer, at: LatLon) -> Option<usize> {
    buildings
        .buildings
        .iter()
        .enumerate()
        .map(|(i, b)| (i, haversine_km(b.centroid, at)))
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .filter(|(_, km)| *km < 0.015)
        .map(|(i, _)| i)
        .or_else(|| buildings.find_building_at(at))
}

/// Building ids are row numbers that change on every sync, so re-resolve pinned buildings by
/// position and refresh their labels; otherwise a pin silently points at another building.
fn reconcile_building_pins(
    pins: &mut Vec<PinnedCompareItem>,
    buildings: &BuildingLayer,
    store: Option<&UserStore>,
) {
    let mut out: Vec<PinnedCompareItem> = Vec::with_capacity(pins.len());
    for mut pin in std::mem::take(pins) {
        if pin.kind == CompareItemKind::Building {
            let idx = if pin.label == LEGACY_SEED_LABEL {
                buildings.buildings.iter().position(|b| b.address.starts_with("42 Napier St"))
            } else {
                building_near(buildings, pin.coord)
            };
            if let Some(b) = idx.map(|i| &buildings.buildings[i]) {
                let key = format!("building:{}", b.id);
                if key != pin.key || pin.label != b.address {
                    if let Some(store) = store {
                        let _ = store.delete_pinned_compare(&pin.key);
                    }
                    pin.key = key;
                    pin.ref_id = b.id.to_string();
                    pin.label = b.address.clone();
                    pin.coord = b.centroid;
                }
            }
        }
        if !out.iter().any(|p| p.key == pin.key) {
            out.push(pin);
        }
    }
    // Written after every delete, so remapped keys that swapped places are not lost.
    if let Some(store) = store {
        for pin in out.iter().filter(|p| p.kind == CompareItemKind::Building) {
            let _ = store.upsert_pinned_compare(pin);
        }
    }
    *pins = out;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn building_pins_follow_the_building_when_ids_change() {
        let suburbs = build_melbourne_suburbs();
        let transit = TransitNetwork::build_melbourne_default();
        let mut layer = generate_melbourne_baseline_buildings(&suburbs, &transit);
        let target = layer.buildings[10].clone();
        let mut pins = vec![PinnedCompareItem {
            key: format!("building:{}", target.id),
            region_id: "melbourne".into(),
            kind: CompareItemKind::Building,
            ref_id: target.id.to_string(),
            label: "old label".into(),
            coord: target.centroid,
            pinned_at: 0,
        }];
        for b in &mut layer.buildings {
            b.id += 500;
        }
        reconcile_building_pins(&mut pins, &layer, None);
        assert_eq!(pins[0].ref_id, (target.id + 500).to_string());
        assert_eq!(pins[0].label, target.address);
    }

    #[test]
    fn fingerprint_ignores_solo_and_freshness_but_not_weights() {
        let mut p = ScoringProfile::melbourne_balanced();
        let base = profile_fingerprint(&p);
        p.solo_factor = Some(1);
        p.factors[0].freshness = FreshnessStatus::Aging { age_days: 9 };
        assert_eq!(profile_fingerprint(&p), base);
        p.factors[0].weight += 0.1;
        assert_ne!(profile_fingerprint(&p), base);
    }
}
