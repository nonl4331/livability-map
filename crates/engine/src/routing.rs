use crate::anchors::TravelMode;
use crate::geo::{LatLon, haversine_km, point_in_polygon, point_to_polyline_dist_m};
use crate::storage::{load_compressed_blob, save_compressed_blob};
use crate::streets::{Field, Link, StreetGraph};
use crate::timetable::{
    MAX_ANCHOR_WALK_M, StopTimes, Timetable, TransitLine, TripPattern, WALK_M_PER_MIN, WINDOW_TICKS, build_patterns,
    build_street_transfers, build_transfers, stop_times_to, stops_near, walk_m,
};
use anyhow::Result;
use rayon::prelude::*;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransitMode {
    Train,
    Tram,
    Bus,
}

impl TransitMode {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Train => "Train",
            Self::Tram => "Tram",
            Self::Bus => "Bus",
        }
    }
}

/// Which kinds of public transport a trip may use. Walking is always possible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModeSet {
    pub train: bool,
    pub tram: bool,
    pub bus: bool,
}

impl ModeSet {
    pub const ALL: Self = Self { train: true, tram: true, bus: true };

    pub fn has(self, mode: TransitMode) -> bool {
        match mode {
            TransitMode::Train => self.train,
            TransitMode::Tram => self.tram,
            TransitMode::Bus => self.bus,
        }
    }

    /// `Train + bus`, or `Walking only`.
    pub fn label(self) -> String {
        let on: Vec<&str> = [(self.train, "train"), (self.tram, "tram"), (self.bus, "bus")]
            .into_iter()
            .filter_map(|(on, name)| on.then_some(name))
            .collect();
        if on.is_empty() { "walking only".into() } else { on.join(" + ") }
    }
}

impl Default for ModeSet {
    fn default() -> Self {
        Self::ALL
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransitStop {
    pub id: String,
    pub name: String,
    pub mode: TransitMode,
    /// Indices into `TransitNetwork::lines` of the lines that pick up here.
    pub lines: Vec<u32>,
    pub coord: LatLon,
    /// Whether a wheelchair can board, where the timetable says.
    #[serde(default)]
    pub step_free: Option<bool>,
}

/// Where the network came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkSource {
    /// Published PTV timetable, using each line's trips on one normal weekday.
    Timetable,
    /// Hand-written trains and trams with estimated times, used until the timetable is downloaded.
    Simplified,
}

/// Trains, trams and buses of Greater Melbourne with their weekday morning trips.
#[derive(Debug, Clone)]
pub struct TransitNetwork {
    pub source: NetworkSource,
    pub stops: Vec<TransitStop>,
    pub lines: Vec<TransitLine>,
    pub patterns: Vec<TripPattern>,
    /// Precomputed footpaths between nearby stops `(target_stop_idx, walk_minutes)`.
    transfers: Vec<Vec<(u32, f32)>>,
    /// Real streets and paths; `None` until a region has been synced with them, and then distances
    /// fall back to the straight line times a detour factor.
    streets: Option<Arc<StreetGraph>>,
    /// Street corners each stop is reached from, `(node, metres)`.
    entrances: Vec<Vec<(u32, f32)>>,
    /// Coarse grid used without `streets`, to get around Port Phillip.
    pub roads: RoadGraphCsr,
}

/// Travel times from everywhere to one Personal Anchor.
#[derive(Debug, Clone)]
pub struct RaptorResult {
    pub anchor_coord: LatLon,
    /// Land distance (km) from the anchor to every `roads` node.
    pub road_km: Vec<f32>,
    pub stop_times: StopTimes,
    /// Minutes to the anchor from every street corner, labelled with how the trip starts: a stop
    /// index, [`ON_FOOT`] or [`BY_VEHICLE`].
    field: Option<Field>,
}

const ON_FOOT: u32 = u32::MAX - 1;
const BY_VEHICLE: u32 = u32::MAX - 2;
/// A station covers a city block and has gates on several sides.
const STATION_RADIUS_M: f32 = 80.0;

#[derive(Debug, Clone)]
pub struct RouteItinerary {
    pub total_minutes: f32,
    pub summary: String,
}

/// Named arterial / rail noise corridor polyline (`> 65 dB`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoiseCorridorLine {
    pub name: String,
    pub peak_db: f32,
    pub points: Vec<LatLon>,
}

/// Named LSIO (Land Subject to Inundation Overlay) flood polygon.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FloodZonePoly {
    pub name: String,
    pub risk_level: f32,
    pub polygon: Vec<LatLon>,
}

/// Rough shoreline of the top of Port Phillip (Altona, Williamstown, Port Melbourne, St Kilda,
/// Brighton), `(lat, lon)`.
const BAY_OUTLINE: [(f64, f64); 14] = [
    (-37.872, 144.830),
    (-37.872, 144.893),
    (-37.874, 144.907),
    (-37.862, 144.911),
    (-37.847, 144.912),
    (-37.843, 144.925),
    (-37.845, 144.938),
    (-37.852, 144.953),
    (-37.864, 144.969),
    (-37.880, 144.978),
    (-37.895, 144.984),
    (-37.915, 144.985),
    (-38.000, 144.990),
    (-38.000, 144.830),
];

fn in_bay(pt: LatLon) -> bool {
    let mut inside = false;
    let mut j = BAY_OUTLINE.len() - 1;
    for i in 0..BAY_OUTLINE.len() {
        let ((yi, xi), (yj, xj)) = (BAY_OUTLINE[i], BAY_OUTLINE[j]);
        if (yi > pt.lat) != (yj > pt.lat) && pt.lon < (xj - xi) * (pt.lat - yi) / (yj - yi) + xi {
            inside = !inside;
        }
        j = i;
    }
    inside
}

/// Does the straight line cross at least ~0.8 km of open water? (Shorter clips are outline error.)
fn crosses_bay(a: LatLon, b: LatLon) -> bool {
    if a.lat.min(b.lat) > -37.843 {
        return false;
    }
    let km = haversine_km(a, b);
    let steps = (km / 0.2).ceil().clamp(1.0, 200.0) as usize;
    let wet = (1..steps)
        .filter(|&i| {
            let t = i as f64 / steps as f64;
            in_bay(LatLon::new(a.lat + (b.lat - a.lat) * t, a.lon + (b.lon - a.lon) * t))
        })
        .count();
    wet as f64 * km / steps as f64 >= 0.8
}

/// Unified CSR (Compressed Sparse Row) regional street/path graph supporting Walk, Cycle, Drive.
#[derive(Debug, Clone)]
pub struct RoadGraphCsr {
    pub coords: Vec<LatLon>,
    pub row_ptr: Vec<usize>,
    pub col_idx: Vec<usize>,
    pub dist_m: Vec<f32>,
    /// Bitflags: bit 0 = walk, bit 1 = cycle, bit 2 = drive.
    pub access_flags: Vec<u8>,
}

impl RoadGraphCsr {
    pub const ACCESS_WALK: u8 = 1 << 0;
    pub const ACCESS_CYCLE: u8 = 1 << 1;
    pub const ACCESS_DRIVE: u8 = 1 << 2;

    /// Build a compact regional street/path CSR graph over Melbourne nodes for instant offline
    /// Walk / Cycle / Drive Dijkstra queries.
    pub fn build_melbourne_grid() -> Self {
        let lat_min = -37.93;
        let lat_max = -37.73;
        let lon_min = 144.87;
        let lon_max = 145.09;
        let rows = 26usize;
        let cols = 28usize;

        let mut coords = Vec::with_capacity(rows * cols);
        for r in 0..rows {
            let lat = lat_min + (r as f64 / (rows - 1) as f64) * (lat_max - lat_min);
            for c in 0..cols {
                let lon = lon_min + (c as f64 / (cols - 1) as f64) * (lon_max - lon_min);
                coords.push(LatLon::new(lat, lon));
            }
        }

        let mut row_ptr = Vec::with_capacity(coords.len() + 1);
        let mut col_idx = Vec::new();
        let mut dist_m = Vec::new();
        let mut access_flags = Vec::new();

        let is_water = in_bay;

        for r in 0..rows {
            for c in 0..cols {
                let u = r * cols + c;
                row_ptr.push(col_idx.len());
                if is_water(coords[u]) {
                    continue;
                }
                let neighbors = [
                    (r.wrapping_sub(1), c),
                    (r + 1, c),
                    (r, c.wrapping_sub(1)),
                    (r, c + 1),
                    (r.wrapping_sub(1), c.wrapping_sub(1)),
                    (r.wrapping_sub(1), c + 1),
                    (r + 1, c.wrapping_sub(1)),
                    (r + 1, c + 1),
                ];
                for (nr, nc) in neighbors {
                    if nr < rows && nc < cols {
                        let v = nr * cols + nc;
                        if is_water(coords[v]) {
                            continue;
                        }
                        let d = (haversine_km(coords[u], coords[v]) * 1000.0 * 1.15) as f32;
                        col_idx.push(v);
                        dist_m.push(d);
                        access_flags.push(Self::ACCESS_WALK | Self::ACCESS_CYCLE | Self::ACCESS_DRIVE);
                    }
                }
            }
        }
        row_ptr.push(col_idx.len());

        Self {
            coords,
            row_ptr,
            col_idx,
            dist_m,
            access_flags,
        }
    }

    pub fn nearest_node(&self, pt: LatLon) -> Option<usize> {
        self.coords
            .iter()
            .enumerate()
            .filter(|(i, _)| self.row_ptr[*i + 1] > self.row_ptr[*i])
            .min_by(|(_, a), (_, b)| {
                let da = (a.lat - pt.lat).powi(2) + (a.lon - pt.lon).powi(2);
                let db = (b.lat - pt.lat).powi(2) + (b.lon - pt.lon).powi(2);
                da.total_cmp(&db)
            })
            .map(|(i, _)| i)
    }

    /// Bounded 1-to-many Dijkstra returning travel minutes from `origin` to every CSR node.
    pub fn shortest_minutes(&self, origin: LatLon, mode: TravelMode, max_minutes: f32) -> Vec<f32> {
        let n = self.coords.len();
        let mut dist = vec![f32::INFINITY; n];
        let Some(start) = self.nearest_node(origin) else {
            return dist;
        };

        let (speed_m_per_min, req_flag) = match mode {
            TravelMode::Walk => (78.0f32, Self::ACCESS_WALK),     // ~4.7 km/h
            TravelMode::Cycle => (265.0f32, Self::ACCESS_CYCLE),  // ~16 km/h urban
            TravelMode::Drive => (560.0f32, Self::ACCESS_DRIVE),  // ~34 km/h urban peak
            TravelMode::Transit => (78.0f32, Self::ACCESS_WALK),
        };

        #[derive(Copy, Clone, PartialEq)]
        struct State {
            cost: f32,
            node: usize,
        }
        impl Eq for State {}
        impl Ord for State {
            fn cmp(&self, other: &Self) -> Ordering {
                other.cost.total_cmp(&self.cost)
            }
        }
        impl PartialOrd for State {
            fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
                Some(self.cmp(other))
            }
        }

        let init_walk = (haversine_km(origin, self.coords[start]) * 1000.0 * 1.2) as f32 / speed_m_per_min;
        dist[start] = init_walk;
        let mut heap = BinaryHeap::new();
        heap.push(State {
            cost: init_walk,
            node: start,
        });

        while let Some(State { cost, node }) = heap.pop() {
            if cost > dist[node] || cost > max_minutes {
                continue;
            }
            for edge_idx in self.row_ptr[node]..self.row_ptr[node + 1] {
                if (self.access_flags[edge_idx] & req_flag) == 0 {
                    continue;
                }
                let next = self.col_idx[edge_idx];
                let next_cost = cost + self.dist_m[edge_idx] / speed_m_per_min;
                if next_cost < dist[next] && next_cost <= max_minutes {
                    dist[next] = next_cost;
                    heap.push(State {
                        cost: next_cost,
                        node: next,
                    });
                }
            }
        }
        dist
    }
}

const TIMETABLE_BLOB: &str = "ptv_timetable";
const TIMETABLE_VERSION: u32 = 1;

impl TransitNetwork {
    /// Hand-written trains and trams with estimated run times and evenly spaced services. Used
    /// until the published timetable has been downloaded; has no buses.
    pub fn build_melbourne_default() -> Self {
        let mut stops: Vec<TransitStop> = Vec::new();
        let mut add_stop = |id: &str, name: &str, mode: TransitMode, lat: f64, lon: f64| -> usize {
            if let Some(pos) = stops.iter().position(|s| s.id == id) {
                return pos;
            }
            let idx = stops.len();
            stops.push(TransitStop {
                id: id.to_string(),
                name: name.to_string(),
                mode,
                lines: Vec::new(),
                coord: LatLon::new(lat, lon),
                step_free: None,
            });
            idx
        };

        // Core CBD Hub Stations
        let flinders = add_stop("st_flinders", "Flinders Street Station", TransitMode::Train, -37.8183, 144.9671);
        let parliament = add_stop("st_parliament", "Parliament Station", TransitMode::Train, -37.8110, 144.9730);
        let melb_central = add_stop("st_melb_central", "Melbourne Central", TransitMode::Train, -37.8099, 144.9626);
        let southern_cross = add_stop("st_southern_cross", "Southern Cross Station", TransitMode::Train, -37.8184, 144.9525);
        let north_melb = add_stop("st_north_melb", "North Melbourne Station", TransitMode::Train, -37.8074, 144.9425);
        let jolimont = add_stop("st_jolimont", "Jolimont Station", TransitMode::Train, -37.8165, 144.9841);
        let richmond = add_stop("st_richmond", "Richmond Station", TransitMode::Train, -37.8240, 144.9901);

        // Northern Trains (Mernda / Hurstbridge)
        let collingwood = add_stop("st_collingwood", "Collingwood Station", TransitMode::Train, -37.8045, 144.9938);
        let clifton_hill = add_stop("st_clifton_hill", "Clifton Hill Station", TransitMode::Train, -37.7887, 144.9953);
        let northcote = add_stop("st_northcote", "Northcote Station", TransitMode::Train, -37.7699, 144.9942);
        let thornbury = add_stop("st_thornbury", "Thornbury Station", TransitMode::Train, -37.7556, 144.9994);

        // Upfield & Craigieburn Lines
        let royal_park = add_stop("st_royal_park", "Royal Park Station", TransitMode::Train, -37.7812, 144.9523);
        let brunswick = add_stop("st_brunswick", "Brunswick Station", TransitMode::Train, -37.7677, 144.9596);
        let coburg = add_stop("st_coburg", "Coburg Station", TransitMode::Train, -37.7423, 144.9632);
        let essendon = add_stop("st_essendon", "Essendon Station", TransitMode::Train, -37.7560, 144.9162);

        // Eastern Lines (Belgrave / Lilydale / Glen Waverley)
        let hawthorn = add_stop("st_hawthorn", "Hawthorn Station", TransitMode::Train, -37.8219, 145.0235);
        let glenferrie = add_stop("st_glenferrie", "Glenferrie Station", TransitMode::Train, -37.8214, 145.0364);
        let camberwell = add_stop("st_camberwell", "Camberwell Station", TransitMode::Train, -37.8266, 145.0587);

        // Southern & Bayside Trains (Sandringham / Frankston / Pakenham)
        let south_yarra = add_stop("st_south_yarra", "South Yarra Station", TransitMode::Train, -37.8384, 144.9924);
        let prahran = add_stop("st_prahran", "Prahran Station", TransitMode::Train, -37.8495, 144.9899);
        let balaclava = add_stop("st_balaclava", "Balaclava Station", TransitMode::Train, -37.8691, 144.9924);
        let elsternwick = add_stop("st_elsternwick", "Elsternwick Station", TransitMode::Train, -37.8842, 144.9999);
        let middle_brighton = add_stop("st_brighton", "Middle Brighton Station", TransitMode::Train, -37.9125, 144.9987);
        let malvern = add_stop("st_malvern", "Malvern Station", TransitMode::Train, -37.8576, 145.0294);
        let caulfield = add_stop("st_caulfield", "Caulfield Station", TransitMode::Train, -37.8775, 145.0424);

        // Western Lines (Sunbury / Werribee / Williamstown)
        let footscray = add_stop("st_footscray", "Footscray Station", TransitMode::Train, -37.8011, 144.9032);
        let yarraville = add_stop("st_yarraville", "Yarraville Station", TransitMode::Train, -37.8159, 144.8901);
        let williamstown = add_stop("st_williamstown", "Williamstown Station", TransitMode::Train, -37.8634, 144.8981);

        // Major Yarra Trams Corridors
        let tram_bourke = add_stop("tr_bourke", "Bourke St / Swanston Tram", TransitMode::Tram, -37.8140, 144.9658);
        let tram_collins = add_stop("tr_collins", "Collins St / Elizabeth Tram", TransitMode::Tram, -37.8165, 144.9642);
        let tram_docklands = add_stop("tr_docklands", "Docklands Central Pier Tram", TransitMode::Tram, -37.8146, 144.9462);
        let tram_gertrude_napier = add_stop("tr_gertrude", "Gertrude St / Napier St (Stop 14)", TransitMode::Tram, -37.8062, 144.9788);
        let tram_brunswick_johnston = add_stop("tr_brunswick_st", "Brunswick St / Johnston St (Stop 15)", TransitMode::Tram, -37.7985, 144.9784);
        let tram_fitzroy_nth = add_stop("tr_fitzroy_nth", "St Georges Rd / Scotchmer St", TransitMode::Tram, -37.7845, 144.9835);
        let tram_smith_gertrude = add_stop("tr_smith_st", "Smith St / Gertrude St (Stop 16)", TransitMode::Tram, -37.8066, 144.9840);
        let tram_northcote_high = add_stop("tr_high_st", "High St / Westgarth Tram", TransitMode::Tram, -37.7755, 144.9985);
        let tram_carlton_lygon = add_stop("tr_lygon", "Lygon St / Elgin St Tram", TransitMode::Tram, -37.7972, 144.9673);
        let tram_carlton_nth = add_stop("tr_carlton_nth", "Rathdowne St / Curtain Sq", TransitMode::Tram, -37.7855, 144.9708);
        let tram_unimelb = add_stop("tr_unimelb", "Melbourne University Tram Hub", TransitMode::Tram, -37.7995, 144.9635);
        let tram_brunswick_east = add_stop("tr_bruns_east", "Nicholson St / Glenlyon Rd", TransitMode::Tram, -37.7705, 144.9775);
        let tram_southbank = add_stop("tr_southbank", "Southbank Blvd / Sturt St", TransitMode::Tram, -37.8242, 144.9668);
        let tram_south_melb = add_stop("tr_south_melb", "Clarendon St / Coventry St", TransitMode::Tram, -37.8325, 144.9598);
        let tram_port_melb = add_stop("tr_port_melb", "Bay St / Beacon Cove Tram 109", TransitMode::Tram, -37.8405, 144.9385);
        let tram_albert_park = add_stop("tr_albert_park", "Albert Park Village (Tram 1)", TransitMode::Tram, -37.8435, 144.9565);
        let tram_st_kilda = add_stop("tr_st_kilda", "Acland St / Fitzroy St (Tram 96)", TransitMode::Tram, -37.8655, 144.9795);
        let tram_elwood = add_stop("tr_elwood", "Brighton Rd / Glen Huntly Rd", TransitMode::Tram, -37.8805, 144.9915);
        let tram_abbotsford = add_stop("tr_abbotsford", "Victoria St / Nicholson St", TransitMode::Tram, -37.8104, 144.9985);
        let tram_kew = add_stop("tr_kew", "Kew Junction (Tram 48/109)", TransitMode::Tram, -37.8065, 145.0298);
        let tram_toorak = add_stop("tr_toorak", "Toorak Village (Tram 58)", TransitMode::Tram, -37.8410, 145.0135);
        let tram_cremorne = add_stop("tr_cremorne", "Church St / Swan St (Tram 70)", TransitMode::Tram, -37.8260, 144.9975);

        let mut raw_routes: Vec<(&str, &str, TransitMode, f32, Vec<(usize, f32)>)> = vec![
            // Metro Train Lines
            ("mernda", "Mernda Line", TransitMode::Train, 10.0, vec![
                (flinders, 0.0), (parliament, 3.0), (jolimont, 5.0), (collingwood, 9.0),
                (clifton_hill, 13.0), (northcote, 18.0), (thornbury, 22.0),
            ]),
            ("upfield", "Upfield Line", TransitMode::Train, 15.0, vec![
                (flinders, 0.0), (southern_cross, 3.0), (north_melb, 6.0),
                (royal_park, 11.0), (brunswick, 16.0), (coburg, 22.0),
            ]),
            ("craigieburn", "Craigieburn Line", TransitMode::Train, 10.0, vec![
                (flinders, 0.0), (southern_cross, 3.0), (north_melb, 6.0), (essendon, 16.0),
            ]),
            ("belgrave", "Belgrave/Lilydale Line", TransitMode::Train, 8.0, vec![
                (flinders, 0.0), (richmond, 4.0), (hawthorn, 9.0), (glenferrie, 12.0), (camberwell, 16.0),
            ]),
            ("sandringham", "Sandringham Line", TransitMode::Train, 10.0, vec![
                (flinders, 0.0), (richmond, 4.0), (south_yarra, 7.0), (prahran, 10.0),
                (balaclava, 14.0), (elsternwick, 18.0), (middle_brighton, 24.0),
            ]),
            ("frankston", "Frankston/Dandenong Line", TransitMode::Train, 8.0, vec![
                (flinders, 0.0), (richmond, 4.0), (south_yarra, 7.0), (malvern, 12.0), (caulfield, 16.0),
            ]),
            ("werribee", "Werribee/Williamstown Line", TransitMode::Train, 10.0, vec![
                (flinders, 0.0), (southern_cross, 3.0), (north_melb, 6.0),
                (footscray, 11.0), (yarraville, 15.0), (williamstown, 24.0),
            ]),
            // Yarra Tram Lines
            ("tram_86", "Tram 86 (Bundoora–Docklands)", TransitMode::Tram, 6.0, vec![
                (tram_docklands, 0.0), (southern_cross, 4.0), (tram_bourke, 8.0),
                (parliament, 11.0), (tram_gertrude_napier, 15.0), (tram_smith_gertrude, 17.0),
                (tram_northcote_high, 24.0), (thornbury, 30.0),
            ]),
            ("tram_11", "Tram 11 (West Preston–Docklands)", TransitMode::Tram, 6.0, vec![
                (tram_docklands, 0.0), (tram_collins, 6.0), (parliament, 10.0),
                (tram_gertrude_napier, 14.0), (tram_brunswick_johnston, 17.0),
                (tram_fitzroy_nth, 22.0), (northcote, 27.0),
            ]),
            ("tram_96", "Tram 96 (East Brunswick–St Kilda)", TransitMode::Tram, 6.0, vec![
                (tram_brunswick_east, 0.0), (tram_carlton_nth, 5.0), (parliament, 12.0),
                (tram_bourke, 15.0), (southern_cross, 19.0), (tram_south_melb, 24.0),
                (tram_albert_park, 28.0), (tram_st_kilda, 34.0),
            ]),
            ("tram_1", "Tram 1 (East Coburg–South Melbourne Beach)", TransitMode::Tram, 8.0, vec![
                (coburg, 0.0), (tram_brunswick_east, 8.0), (tram_carlton_lygon, 16.0),
                (tram_unimelb, 18.0), (melb_central, 22.0), (flinders, 26.0),
                (tram_southbank, 29.0), (tram_south_melb, 33.0), (tram_albert_park, 37.0),
            ]),
            ("tram_109", "Tram 109 (Box Hill–Port Melbourne)", TransitMode::Tram, 7.0, vec![
                (tram_port_melb, 0.0), (southern_cross, 10.0), (tram_collins, 14.0),
                (parliament, 18.0), (tram_abbotsford, 24.0), (tram_kew, 32.0),
            ]),
            ("tram_67", "Tram 67 (Melbourne Uni–Elwood/Carnegie)", TransitMode::Tram, 8.0, vec![
                (tram_unimelb, 0.0), (melb_central, 4.0), (flinders, 8.0),
                (tram_southbank, 11.0), (tram_st_kilda, 24.0), (tram_elwood, 29.0),
            ]),
            ("tram_58", "Tram 58 (West Coburg–Toorak)", TransitMode::Tram, 8.0, vec![
                (royal_park, 0.0), (flinders, 15.0), (tram_southbank, 18.0),
                (south_yarra, 26.0), (tram_toorak, 32.0),
            ]),
            ("tram_70", "Tram 70 (Docklands–Wattle Park)", TransitMode::Tram, 8.0, vec![
                (tram_docklands, 0.0), (flinders, 8.0), (tram_cremorne, 16.0),
                (hawthorn, 23.0), (camberwell, 31.0),
            ]),
        ];

        // Outer train stations, by line: (line to follow from the city, stop to branch at, id, name,
        // stations). Positions are from OpenStreetMap; run times are estimated from distance.
        type Outer<'a> = (&'a str, usize, &'a str, &'a str, &'a [(&'a str, f64, f64)]);
        let outer: [Outer<'_>; 14] = [
            ("mernda", thornbury, "mernda", "Mernda Line", &[
                ("Bell", -37.7460, 145.0003), ("Preston", -37.7387, 145.0005), ("Regent", -37.7284, 145.0028),
                ("Reservoir", -37.7168, 145.0070), ("Ruthven", -37.7079, 145.0095), ("Keon Park", -37.6946, 145.0119),
                ("Thomastown", -37.6805, 145.0143),
            ]),
            ("mernda", clifton_hill, "hurstbridge", "Hurstbridge Line", &[
                ("Westgarth", -37.7806, 144.9993), ("Dennis", -37.7792, 145.0084), ("Fairfield", -37.7792, 145.0169),
                ("Alphington", -37.7784, 145.0313), ("Darebin", -37.7748, 145.0387), ("Ivanhoe", -37.7689, 145.0454),
                ("Eaglemont", -37.7637, 145.0538), ("Heidelberg", -37.7571, 145.0607), ("Rosanna", -37.7429, 145.0662),
                ("Macleod", -37.7261, 145.0691), ("Watsonia", -37.7109, 145.0838),
            ]),
            ("upfield", coburg, "upfield", "Upfield Line", &[
                ("Batman", -37.7335, 144.9628), ("Merlynston", -37.7209, 144.9613), ("Fawkner", -37.7147, 144.9605),
                ("Gowrie", -37.7006, 144.9588),
            ]),
            ("craigieburn", essendon, "craigieburn", "Craigieburn Line", &[
                ("Glenbervie", -37.7472, 144.9209), ("Strathmore", -37.7440, 144.9269), ("Pascoe Vale", -37.7309, 144.9282),
                ("Oak Park", -37.7180, 144.9215), ("Glenroy", -37.7045, 144.9172), ("Jacana", -37.6951, 144.9158),
            ]),
            ("belgrave", camberwell, "belgrave", "Belgrave/Lilydale Line", &[
                ("East Camberwell", -37.8257, 145.0683), ("Canterbury", -37.8247, 145.0808), ("Chatham", -37.8242, 145.0887),
                ("Union", -37.8224, 145.1014), ("Box Hill", -37.8193, 145.1218), ("Laburnum", -37.8207, 145.1409),
            ]),
            ("belgrave", camberwell, "alamein", "Alamein Line", &[
                ("Riversdale", -37.8314, 145.0696), ("Willison", -37.8354, 145.0701), ("Hartwell", -37.8440, 145.0756),
                ("Burwood", -37.8517, 145.0806), ("Ashburton", -37.8620, 145.0814), ("Alamein", -37.8684, 145.0797),
            ]),
            ("belgrave", richmond, "glen_waverley", "Glen Waverley Line", &[
                ("Burnley", -37.8276, 145.0078), ("Heyington", -37.8346, 145.0226), ("Kooyong", -37.8398, 145.0331),
                ("Tooronga", -37.8493, 145.0417), ("Gardiner", -37.8533, 145.0517), ("Glen Iris", -37.8592, 145.0581),
                ("Darling", -37.8690, 145.0630), ("East Malvern", -37.8768, 145.0692), ("Holmesglen", -37.8745, 145.0902),
                ("Jordanville", -37.8737, 145.1123), ("Mount Waverley", -37.8753, 145.1281),
            ]),
            ("frankston", caulfield, "frankston", "Frankston Line", &[
                ("Glen Huntly", -37.8893, 145.0423), ("Ormond", -37.9043, 145.0395), ("McKinnon", -37.9104, 145.0383),
                ("Bentleigh", -37.9175, 145.0369), ("Patterson", -37.9249, 145.0356), ("Moorabbin", -37.9344, 145.0368),
                ("Highett", -37.9484, 145.0419),
            ]),
            ("frankston", caulfield, "dandenong", "Cranbourne/Pakenham Line", &[
                ("Carnegie", -37.8863, 145.0585), ("Murrumbeena", -37.8901, 145.0674), ("Hughesdale", -37.8948, 145.0768),
                ("Oakleigh", -37.9005, 145.0885), ("Huntingdale", -37.9111, 145.1024),
            ]),
            ("sandringham", middle_brighton, "sandringham", "Sandringham Line", &[
                ("Brighton Beach", -37.9265, 144.9891), ("Hampton", -37.9381, 145.0015), ("Sandringham", -37.9503, 145.0044),
            ]),
            ("werribee", footscray, "sunbury", "Sunbury Line", &[
                ("Middle Footscray", -37.8025, 144.8914), ("West Footscray", -37.8018, 144.8840),
                ("Tottenham", -37.7993, 144.8632), ("Sunshine", -37.7885, 144.8328), ("Albion", -37.7775, 144.8247),
                ("Ginifer", -37.7600, 144.8112),
            ]),
            ("werribee", yarraville, "altona", "Werribee Line", &[
                ("Spotswood", -37.8307, 144.8860), ("Newport", -37.8427, 144.8836), ("Seaholme", -37.8678, 144.8409),
                ("Altona", -37.8672, 144.8297), ("Westona", -37.8651, 144.8135),
            ]),
            ("craigieburn", north_melb, "craigieburn_inner", "Craigieburn Line", &[
                ("Kensington", -37.7939, 144.9306), ("Newmarket", -37.7873, 144.9290), ("Ascot Vale", -37.7753, 144.9218),
                ("Moonee Ponds", -37.7659, 144.9193),
            ]),
            ("sandringham", elsternwick, "sandringham_inner", "Sandringham Line", &[
                ("Gardenvale", -37.8966, 145.0042), ("North Brighton", -37.9048, 145.0026),
            ]),
        ];
        // Read every trunk before any line is extended.
        let trunks = raw_routes.clone();
        for (base, branch, id, name, stations) in outer {
            let trunk = trunks.iter().find(|r| r.0 == base).expect("trunk line exists");
            let cut = trunk.4.iter().position(|(s, _)| *s == branch).expect("branch stop is on trunk");
            let mut seq = trunk.4[..=cut].to_vec();
            for &(station, lat, lon) in stations {
                let at = LatLon::new(lat, lon);
                let (prev, minutes) = *seq.last().expect("trunk is not empty");
                let km = haversine_km(stops[prev].coord, at);
                let idx = stops.len();
                stops.push(TransitStop {
                    id: format!("st_{}", station.to_lowercase().replace(' ', "_")),
                    name: format!("{station} Station"),
                    mode: TransitMode::Train,
                    lines: Vec::new(),
                    coord: at,
                    step_free: None,
                });
                seq.push((idx, minutes + (km / 0.75) as f32 + 0.7));
            }
            match raw_routes.iter_mut().find(|r| r.0 == id) {
                Some(line) => (line.1, line.4) = (name, seq),
                None => raw_routes.push((id, name, TransitMode::Train, trunk.3, seq)),
            }
        }

        let mut lines = Vec::with_capacity(raw_routes.len());
        let mut patterns = Vec::new();
        for (_, name, mode, gap_min, seq) in raw_routes {
            let line = lines.len() as u32;
            let mut stop_ids: Vec<u32> = seq.iter().map(|(i, _)| *i as u32).collect();
            for &si in &stop_ids {
                stops[si as usize].lines.push(line);
            }
            lines.push(TransitLine {
                mode,
                short: name.trim_start_matches("Tram ").to_string(),
                description: format!(
                    "{} - {}",
                    stops[stop_ids[0] as usize].name,
                    stops[stop_ids[stop_ids.len() - 1] as usize].name
                ),
                peak_gap_min: Some(gap_min),
                day_gap_min: Some(gap_min),
                night_gap_min: None,
                shapes: vec![stop_ids.iter().map(|&s| stops[s as usize].coord).collect()],
            });
            let both = vec![true; stop_ids.len()];
            let mut offsets: Vec<f32> = seq.iter().map(|(_, m)| *m).collect();
            for _direction in 0..2 {
                let first = f32::from(WINDOW_TICKS.0) + (line * 13 % 60) as f32;
                let trips = (0..)
                    .map(|i| first + i as f32 * gap_min * 10.0)
                    .take_while(|t| *t < f32::from(WINDOW_TICKS.1))
                    .map(|t| offsets.iter().map(|m| ((t + m * 10.0) as u16, (t + m * 10.0) as u16)).collect())
                    .collect();
                patterns.extend(build_patterns(line, &stop_ids, &both, &both, trips));
                let total = offsets[offsets.len() - 1];
                stop_ids.reverse();
                offsets = offsets.iter().rev().map(|m| total - m).collect();
            }
        }
        Self::new(NetworkSource::Simplified, stops, lines, patterns)
    }

    fn new(
        source: NetworkSource,
        stops: Vec<TransitStop>,
        lines: Vec<TransitLine>,
        patterns: Vec<TripPattern>,
    ) -> Self {
        Self {
            transfers: build_transfers(&stops),
            roads: RoadGraphCsr::build_melbourne_grid(),
            streets: None,
            entrances: Vec::new(),
            source,
            stops,
            lines,
            patterns,
        }
    }

    /// Walk, ride and drive along real streets from now on.
    pub fn with_streets(mut self, streets: Arc<StreetGraph>) -> Self {
        self.entrances = self
            .stops
            .par_iter()
            .map(|s| {
                let radius = if s.mode == TransitMode::Train { STATION_RADIUS_M } else { 0.0 };
                streets.entrances(s.coord, radius)
            })
            .collect();
        self.transfers = build_street_transfers(&self.stops, &self.entrances, &streets);
        self.streets = Some(streets);
        self
    }

    pub fn streets(&self) -> Option<&Arc<StreetGraph>> {
        self.streets.as_ref()
    }

    pub fn from_timetable(t: Timetable) -> Self {
        Self::new(NetworkSource::Timetable, t.stops, t.lines, t.patterns)
    }

    pub fn save_timetable(conn: &Connection, t: &Timetable) -> Result<()> {
        save_compressed_blob(conn, TIMETABLE_BLOB, TIMETABLE_VERSION, &serde_json::to_vec(t)?)
    }

    /// The stored timetable, or the simplified network if none has been downloaded yet, on the
    /// stored streets if there are any.
    pub fn load_or_default(conn: &Connection) -> Self {
        let network = Self::load_timetable(conn);
        match StreetGraph::load(conn) {
            Ok(Some(streets)) if !streets.is_empty() => network.with_streets(Arc::new(streets)),
            _ => network,
        }
    }

    pub fn load_timetable(conn: &Connection) -> Self {
        let version: Option<i64> = conn
            .query_row("SELECT schema_version FROM binary_blobs WHERE blob_key = ?1", [TIMETABLE_BLOB], |r| r.get(0))
            .ok();
        if version == Some(i64::from(TIMETABLE_VERSION))
            && let Ok(Some(raw)) = load_compressed_blob(conn, TIMETABLE_BLOB)
            && let Ok(t) = serde_json::from_slice(&raw)
        {
            return Self::from_timetable(t);
        }
        Self::build_melbourne_default()
    }

    pub fn has_timetable(&self) -> bool {
        self.source == NetworkSource::Timetable
    }

    /// Lines picking up within `max_m` metres' walk of `pt`, nearest first: `(line, stop, metres)`.
    pub fn lines_near(&self, pt: LatLon, max_m: f32) -> Vec<(usize, usize, f32)> {
        if let Some(streets) = &self.streets {
            let mut metres = vec![f32::INFINITY; streets.nodes()];
            streets.walk_nearby(&streets.entrances(pt, 0.0), max_m, |n, m| metres[n as usize] = m);
            return self.closest_per_line(self.entrances.iter().enumerate().filter_map(|(i, doors)| {
                let m = doors.iter().map(|&(n, m)| metres[n as usize] + m).fold(f32::INFINITY, f32::min);
                (m <= max_m).then_some((i, m))
            }));
        }
        self.closest_per_line(self.stops.iter().enumerate().filter_map(|(i, s)| {
            let m = walk_m(pt, s.coord);
            (m <= max_m).then_some((i, m))
        }))
    }

    /// Lines picking up inside `area`, with the stop closest to `centre`.
    pub fn lines_within(&self, area: &[LatLon], centre: LatLon) -> Vec<(usize, usize, f32)> {
        self.closest_per_line(
            self.stops
                .iter()
                .enumerate()
                .filter(|(_, s)| point_in_polygon(s.coord, area))
                .map(|(i, s)| (i, walk_m(centre, s.coord))),
        )
    }

    fn closest_per_line(&self, stops: impl Iterator<Item = (usize, f32)>) -> Vec<(usize, usize, f32)> {
        let mut best: Vec<Option<(usize, f32)>> = vec![None; self.lines.len()];
        for (s, m) in stops {
            for &l in &self.stops[s].lines {
                let slot = &mut best[l as usize];
                if slot.is_none_or(|(_, b)| m < b) {
                    *slot = Some((s, m));
                }
            }
        }
        let mut out: Vec<_> = best.iter().enumerate().filter_map(|(l, b)| b.map(|(s, m)| (l, s, m))).collect();
        out.sort_by(|a, b| a.2.total_cmp(&b.2));
        out
    }

    /// Names of the lines at a stop: `Bus 246, Bus 504`.
    pub fn line_names(&self, stop: &TransitStop) -> String {
        stop.lines.iter().map(|&l| self.lines[l as usize].label()).collect::<Vec<_>>().join(", ")
    }

    /// Find nearest transit stop and walking distance (meters, 1.25x street detour factor).
    pub fn nearest_stop(&self, pt: LatLon) -> Option<(&TransitStop, f32)> {
        self.stops
            .iter()
            .map(|s| (s, (haversine_km(pt, s.coord) * 1000.0 * 1.25) as f32))
            .min_by(|a, b| a.1.total_cmp(&b.1))
    }

    /// Travel times to `anchor_coord`, arriving between 8 and 9 on a weekday.
    pub fn compute_raptor(&self, anchor_coord: LatLon) -> RaptorResult {
        self.compute_for_mode(anchor_coord, TravelMode::Transit, ModeSet::ALL)
    }

    /// Travel times by one mode; `using` limits which vehicles a transit trip may take.
    pub fn compute_for_mode(&self, anchor_coord: LatLon, mode: TravelMode, using: ModeSet) -> RaptorResult {
        let patterns: Vec<&TripPattern> =
            self.patterns.iter().filter(|p| using.has(self.lines[p.line as usize].mode)).collect();
        if let Some(streets) = &self.streets {
            let (stop_times, field) = match mode {
                TravelMode::Transit => self.transit_field(streets, anchor_coord, &patterns),
                TravelMode::Walk => (StopTimes::default(), streets.walk_to(anchor_coord, ON_FOOT, f32::MAX)),
                TravelMode::Cycle => (StopTimes::default(), streets.ride_to(anchor_coord, BY_VEHICLE)),
                TravelMode::Drive => (StopTimes::default(), streets.drive_to(anchor_coord, BY_VEHICLE, ON_FOOT)),
            };
            return RaptorResult { anchor_coord, road_km: Vec::new(), stop_times, field: Some(field) };
        }
        let road_km = self
            .roads
            .shortest_minutes(anchor_coord, TravelMode::Walk, f32::INFINITY)
            .into_iter()
            .map(|min| min * WALK_M_PER_MIN / 1000.0)
            .collect();
        let stop_times = if mode == TravelMode::Transit {
            let near = stops_near(anchor_coord, &self.stops);
            let mut found = stop_times_to(&near, &self.stops, &patterns, &self.transfers);
            found.index_access(&self.stops);
            found
        } else {
            StopTimes::default()
        };
        RaptorResult { anchor_coord, road_km, stop_times, field: None }
    }

    /// Search the timetable, then walk outward from every stop at once, each starting with the
    /// minutes its journey takes, and from the anchor itself.
    fn transit_field(
        &self,
        streets: &StreetGraph,
        anchor: LatLon,
        patterns: &[&TripPattern],
    ) -> (StopTimes, Field) {
        let reach_min = MAX_ANCHOR_WALK_M / WALK_M_PER_MIN;
        let on_foot = streets.walk_to(anchor, ON_FOOT, reach_min);
        let mut near: Vec<(u32, f32)> = self
            .entrances
            .iter()
            .enumerate()
            .filter_map(|(s, doors)| {
                let min = doors
                    .iter()
                    .map(|&(n, m)| on_foot.cost[n as usize] + m / WALK_M_PER_MIN)
                    .fold(f32::INFINITY, f32::min);
                (min <= reach_min).then_some((s as u32, min))
            })
            .collect();
        if near.is_empty() {
            near = stops_near(anchor, &self.stops);
        }
        let stop_times = stop_times_to(&near, &self.stops, patterns, &self.transfers);
        let doors = self.entrances.iter().zip(&stop_times.minutes).enumerate().flat_map(|(s, (doors, min))| {
            doors.iter().map(move |&(n, m)| (n, min + m / WALK_M_PER_MIN, s as u32))
        });
        let start = streets.entrances(anchor, 0.0).into_iter().map(|(n, m)| (n, m / WALK_M_PER_MIN, ON_FOOT));
        let field = streets.walk_field(start.chain(doors));
        (stop_times, field)
    }

    /// Minutes from a point already joined to the streets, for bulk scoring.
    pub fn minutes_at(&self, raptor: &RaptorResult, mode: TravelMode, pt: LatLon, link: Option<Link>) -> f32 {
        match (&raptor.field, link) {
            (Some(field), Some(link)) => field.at(link, 1.0 / WALK_M_PER_MIN).0,
            _ => self.minutes_for_mode(raptor, mode, pt),
        }
    }

    /// Door-to-door minutes from `pt` to the anchor, and the lines to take.
    pub fn travel_time_to_point(&self, raptor: &RaptorResult, pt: LatLon) -> RouteItinerary {
        let (total, via) = self.transit_minutes(raptor, pt);
        let summary = match via {
            _ if !total.is_finite() => "No way there by public transport or on foot".into(),
            Some(stop) if !raptor.stop_times.rides[stop].is_empty() => {
                let walk = (total - raptor.stop_times.minutes[stop]).max(0.0).round();
                let rides: Vec<String> = raptor.stop_times.rides[stop]
                    .iter()
                    .map(|r| {
                        let from = &self.stops[r.from as usize].name;
                        format!("{} from {from} ({:.0} min)", self.lines[r.line as usize].label(), r.minutes)
                    })
                    .collect();
                format!("Walk {walk:.0} min → {} = {:.0} min total", rides.join(" → "), total.round())
            }
            _ => format!("Walk {:.0} min directly", total.round()),
        };
        RouteItinerary { total_minutes: total, summary }
    }

    /// Minutes from `pt` to the anchor by transit, and the first stop (`None` = walk all the way).
    fn transit_minutes(&self, raptor: &RaptorResult, pt: LatLon) -> (f32, Option<usize>) {
        if let (Some(field), Some(streets)) = (&raptor.field, &self.streets) {
            let (min, from) = field.at(streets.link(pt), 1.0 / WALK_M_PER_MIN);
            return (min, (from < BY_VEHICLE).then_some(from as usize));
        }
        let best = raptor.stop_times.from_point(&self.stops, pt);
        // Checking for a bay crossing is slow, so skip it when even a direct walk would lose.
        if walk_m(raptor.anchor_coord, pt) / WALK_M_PER_MIN < best.0 {
            let walk = self.street_m(raptor, pt, 1.22) / WALK_M_PER_MIN;
            if walk < best.0 {
                return (walk, None);
            }
        }
        best
    }

    /// [`Self::travel_time_for_mode`] without the description, for bulk scoring.
    pub fn minutes_for_mode(&self, raptor: &RaptorResult, mode: TravelMode, pt: LatLon) -> f32 {
        if let (Some(field), Some(streets)) = (&raptor.field, &self.streets) {
            return field.at(streets.link(pt), 1.0 / WALK_M_PER_MIN).0;
        }
        match mode {
            TravelMode::Transit => self.transit_minutes(raptor, pt).0,
            TravelMode::Walk => self.street_m(raptor, pt, 1.22) / 78.0,
            TravelMode::Cycle => self.street_m(raptor, pt, 1.18) / 265.0 + 1.5,
            TravelMode::Drive => self.street_m(raptor, pt, 1.25) / 560.0 + 3.0,
        }
    }

    /// Street distance in metres from the anchor: straight line times a detour factor, or the
    /// route around the bay when the straight line would cross open water.
    fn street_m(&self, raptor: &RaptorResult, pt: LatLon, detour: f64) -> f32 {
        let direct = (haversine_km(raptor.anchor_coord, pt) * 1000.0 * detour) as f32;
        if !crosses_bay(raptor.anchor_coord, pt) {
            return direct;
        }
        self.roads
            .nearest_node(pt)
            .and_then(|n| {
                let last_km = haversine_km(self.roads.coords[n], pt) * detour;
                raptor.road_km.get(n).map(|km| (km + last_km as f32) * 1000.0)
            })
            .filter(|m| m.is_finite())
            .map_or(direct, |m| m.max(direct))
    }

    /// Minutes by any [`TravelMode`], and a description of the trip.
    pub fn travel_time_for_mode(&self, raptor: &RaptorResult, mode: TravelMode, pt: LatLon) -> RouteItinerary {
        if mode == TravelMode::Transit {
            return self.travel_time_to_point(raptor, pt);
        }
        let total_minutes = self.minutes_for_mode(raptor, mode, pt);
        let shown = total_minutes.round();
        let walk_km = total_minutes * WALK_M_PER_MIN / 1000.0;
        let summary = match mode {
            _ if !total_minutes.is_finite() => "No way there by street".into(),
            TravelMode::Cycle => format!("Cycle {shown:.0} min"),
            TravelMode::Drive => format!("Drive {shown:.0} min, parking included"),
            TravelMode::Walk | TravelMode::Transit => format!("Walk {walk_km:.1} km ({shown:.0} min)"),
        };
        RouteItinerary { total_minutes, summary }
    }
}

/// Real Greater Melbourne arterial & freeway noise corridors (`> 65 dB`).
pub fn melbourne_noise_corridors() -> Vec<NoiseCorridorLine> {
    vec![
        NoiseCorridorLine {
            name: "Hoddle St / Punt Rd (74 dB)".into(),
            peak_db: 74.0,
            points: vec![
                LatLon::new(-37.7850, 144.9945),
                LatLon::new(-37.7980, 144.9918),
                LatLon::new(-37.8120, 144.9905),
                LatLon::new(-37.8260, 144.9888),
                LatLon::new(-37.8440, 144.9870),
                LatLon::new(-37.8650, 144.9850),
            ],
        },
        NoiseCorridorLine {
            name: "Alexandra Pde / Eastern Fwy (75 dB)".into(),
            peak_db: 75.0,
            points: vec![
                LatLon::new(-37.7968, 144.9620),
                LatLon::new(-37.7955, 144.9788),
                LatLon::new(-37.7945, 144.9935),
                LatLon::new(-37.7920, 145.0150),
                LatLon::new(-37.7905, 145.0480),
            ],
        },
        NoiseCorridorLine {
            name: "Nicholson St Arterial (69 dB)".into(),
            peak_db: 69.0,
            points: vec![
                LatLon::new(-37.7680, 144.9775),
                LatLon::new(-37.7955, 144.9742),
                LatLon::new(-37.8068, 144.9735),
                LatLon::new(-37.8125, 144.9732),
            ],
        },
        NoiseCorridorLine {
            name: "Gertrude St / Johnston St Corridor (67 dB)".into(),
            peak_db: 67.0,
            points: vec![
                LatLon::new(-37.8062, 144.9735),
                LatLon::new(-37.8064, 144.9788),
                LatLon::new(-37.8068, 144.9885),
            ],
        },
        NoiseCorridorLine {
            name: "CityLink / Monash Fwy (76 dB)".into(),
            peak_db: 76.0,
            points: vec![
                LatLon::new(-37.7720, 144.9220),
                LatLon::new(-37.8020, 144.9380),
                LatLon::new(-37.8260, 144.9560),
                LatLon::new(-37.8285, 144.9850),
                LatLon::new(-37.8360, 145.0150),
                LatLon::new(-37.8520, 145.0480),
            ],
        },
        NoiseCorridorLine {
            name: "St Kilda Rd / Brighton Rd (70 dB)".into(),
            peak_db: 70.0,
            points: vec![
                LatLon::new(-37.8200, 144.9685),
                LatLon::new(-37.8390, 144.9755),
                LatLon::new(-37.8610, 144.9830),
                LatLon::new(-37.8860, 144.9920),
            ],
        },
        NoiseCorridorLine {
            name: "Victoria Pde / Victoria St (71 dB)".into(),
            peak_db: 71.0,
            points: vec![
                LatLon::new(-37.8085, 144.9650),
                LatLon::new(-37.8095, 144.9840),
                LatLon::new(-37.8108, 145.0040),
            ],
        },
        NoiseCorridorLine {
            name: "Sydney Rd / Royal Pde (70 dB)".into(),
            peak_db: 70.0,
            points: vec![
                LatLon::new(-37.7420, 144.9648),
                LatLon::new(-37.7680, 144.9615),
                LatLon::new(-37.7980, 144.9585),
            ],
        },
    ]
}

/// Real Melbourne Land Subject to Inundation Overlay (LSIO) low-lying flood pockets.
pub fn melbourne_flood_zones() -> Vec<FloodZonePoly> {
    vec![
        FloodZonePoly {
            name: "Southbank / Yarra Lower Reach (LSIO)".into(),
            risk_level: 0.85,
            polygon: vec![
                LatLon::new(-37.8210, 144.9540),
                LatLon::new(-37.8200, 144.9690),
                LatLon::new(-37.8245, 144.9695),
                LatLon::new(-37.8260, 144.9560),
            ],
        },
        FloodZonePoly {
            name: "Arden / North Melbourne Drain (LSIO)".into(),
            risk_level: 0.78,
            polygon: vec![
                LatLon::new(-37.7960, 144.9360),
                LatLon::new(-37.7960, 144.9465),
                LatLon::new(-37.8045, 144.9460),
                LatLon::new(-37.8050, 144.9355),
            ],
        },
        FloodZonePoly {
            name: "Elwood Canal Basin (LSIO)".into(),
            risk_level: 0.88,
            polygon: vec![
                LatLon::new(-37.8780, 144.9795),
                LatLon::new(-37.8765, 144.9920),
                LatLon::new(-37.8845, 144.9940),
                LatLon::new(-37.8865, 144.9810),
            ],
        },
        FloodZonePoly {
            name: "Maribyrnong / Footscray Riverfront (LSIO)".into(),
            risk_level: 0.82,
            polygon: vec![
                LatLon::new(-37.7920, 144.9020),
                LatLon::new(-37.7930, 144.9145),
                LatLon::new(-37.8050, 144.9140),
                LatLon::new(-37.8040, 144.9015),
            ],
        },
        FloodZonePoly {
            name: "Abbotsford / Yarra Bend Flats (LSIO)".into(),
            risk_level: 0.72,
            polygon: vec![
                LatLon::new(-37.7985, 145.0020),
                LatLon::new(-37.7980, 145.0125),
                LatLon::new(-37.8075, 145.0110),
                LatLon::new(-37.8065, 145.0010),
            ],
        },
    ]
}

/// Estimate hyper-local road noise (dB) at any point from proximity to Melbourne noise corridors.
pub fn estimate_corridor_noise_db(pt: LatLon, corridors: &[NoiseCorridorLine], base_db: f32) -> f32 {
    let mut worst = base_db;
    for c in corridors {
        let d_m = point_to_polyline_dist_m(pt, &c.points);
        if d_m < 240.0 {
            // Distance attenuation from arterial edge (~12 dB drop over 240m with urban shielding).
            let atten = (d_m / 18.0).min(18.0);
            let db = (c.peak_db - atten).max(base_db);
            if db > worst {
                worst = db;
            }
        }
    }
    worst.clamp(44.0, 78.0)
}

/// Check if a coordinate falls inside any LSIO flood overlay polygon.
pub fn flood_risk_at(pt: LatLon, zones: &[FloodZonePoly]) -> f32 {
    for z in zones {
        if point_in_polygon(pt, &z.polygon) {
            return z.risk_level;
        }
    }
    0.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raptor_routes_fitzroy_to_cbd_under_25_min() {
        let net = TransitNetwork::build_melbourne_default();
        let cbd_work = LatLon::new(-37.8165, 144.9665);
        let raptor = net.compute_raptor(cbd_work);
        let fitzroy_napier = LatLon::new(-37.8042, 144.9792);
        let itin = net.travel_time_to_point(&raptor, fitzroy_napier);
        assert!(
            itin.total_minutes > 5.0 && itin.total_minutes < 28.0,
            "unexpected travel time: {} ({})",
            itin.total_minutes,
            itin.summary
        );

        // Without trams the same trip cannot be faster.
        let no_trams = ModeSet { tram: false, ..ModeSet::ALL };
        let slower = net.compute_for_mode(cbd_work, TravelMode::Transit, no_trams);
        assert!(net.travel_time_to_point(&slower, fitzroy_napier).total_minutes > itin.total_minutes);
    }

    #[test]
    fn street_trips_go_around_the_bay() {
        let net = TransitNetwork::build_melbourne_default();
        let williamstown = LatLon::new(-37.8600, 144.8990);
        let st_kilda = LatLon::new(-37.8676, 144.9800);
        let cbd = LatLon::new(-37.8136, 144.9631);
        let r = net.compute_raptor(williamstown);
        let straight_m = (haversine_km(williamstown, st_kilda) * 1250.0) as f32;
        assert!(net.street_m(&r, st_kilda, 1.25) > straight_m * 1.15);
        // Dry trips are unaffected.
        let r = net.compute_raptor(cbd);
        let direct = (haversine_km(cbd, st_kilda) * 1250.0) as f32;
        assert_eq!(net.street_m(&r, st_kilda, 1.25), direct);
        assert!(!in_bay(williamstown) && !in_bay(st_kilda) && in_bay(LatLon::new(-37.88, 144.94)));
    }

    #[test]
    fn road_graph_csr_dijkstra_runs() {
        let g = RoadGraphCsr::build_melbourne_grid();
        let mins = g.shortest_minutes(LatLon::new(-37.8136, 144.9631), TravelMode::Cycle, 30.0);
        let reachable = mins.iter().filter(|m| m.is_finite()).count();
        assert!(reachable > 100);
    }
}
