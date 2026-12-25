use crate::geo::{
    BoundingBox, LatLon, point_in_polygon, polygon_area_sqm, polygon_centroid,
    triangulate_polygon_indices,
};
use crate::routing::{
    TransitNetwork, estimate_corridor_noise_db, flood_risk_at, melbourne_flood_zones,
    melbourne_noise_corridors,
};
use crate::streets::{Link, StreetGraph};
use crate::suburbs::SuburbLayer;
use anyhow::Result;
use h3o::{CellIndex, LatLng, Resolution};
use rayon::prelude::*;
use rusqlite::{Connection, params};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BuildingType {
    Apartment,
    TerraceHouse,
    DetachedHouse,
    MixedUse,
    Commercial,
    Heritage,
    /// Source has no usable type (e.g. OSM `building=yes`).
    Unclassified,
}

impl BuildingType {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Apartment => "Apartment Block",
            Self::TerraceHouse => "Terrace / Townhouse",
            Self::DetachedHouse => "Detached House",
            Self::MixedUse => "Mixed-Use Residential",
            Self::Commercial => "Commercial / Office",
            Self::Heritage => "Heritage Building",
            Self::Unclassified => "Building (type not recorded)",
        }
    }

    pub fn as_db_str(&self) -> &'static str {
        match self {
            Self::Apartment => "apartment",
            Self::TerraceHouse => "terrace",
            Self::DetachedHouse => "detached",
            Self::MixedUse => "mixed_use",
            Self::Commercial => "commercial",
            Self::Heritage => "heritage",
            Self::Unclassified => "unclassified",
        }
    }

    pub fn from_db_str(s: &str) -> Self {
        match s {
            "apartment" | "apartments" => Self::Apartment,
            "terrace" | "semidetached_house" | "townhouse" => Self::TerraceHouse,
            "detached" | "house" | "residential" => Self::DetachedHouse,
            "mixed_use" | "retail" => Self::MixedUse,
            "commercial" | "office" | "industrial" => Self::Commercial,
            "heritage" | "civic" | "church" => Self::Heritage,
            _ => Self::Unclassified,
        }
    }
}

/// Individual building footprint with hyper-local building-scale attributes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildingFootprint {
    pub id: u64,
    pub osm_id: Option<i64>,
    pub address: String,
    pub suburb: String,
    pub suburb_id: String,
    pub building_type: BuildingType,
    pub levels: u8,
    pub area_sqm: f32,
    pub centroid: LatLon,
    /// Outer polygon ring in WGS84.
    pub polygon: Vec<LatLon>,
    /// `earcutr` triangle indices into `polygon` (supports concave L/U footprints).
    pub tri_indices: Vec<u16>,
    pub bbox: BoundingBox,
    pub parent_h3: CellIndex,
    /// Hyper-local building-specific metrics (vary from one building to its neighbor).
    pub arterial_noise_db: f32,
    pub nearest_stop_walk_m: f32,
    pub nearest_stop_name: String,
    /// Walk to the nearest big supermarket; `None` until a region has been synced with street data.
    pub supermarket_walk_m: Option<f32>,
    pub supermarket_name: String,
    pub flood_risk: f32,
    pub source: String,
}

impl BuildingFootprint {
    pub fn contains_point(&self, pt: LatLon) -> bool {
        self.bbox.contains(pt) && point_in_polygon(pt, &self.polygon)
    }

    pub fn rebuild_geometry(&mut self) {
        if self.polygon.len() >= 3 {
            self.centroid = polygon_centroid(&self.polygon);
            self.bbox = BoundingBox::from_points(&self.polygon);
            if self.area_sqm <= 0.0 {
                self.area_sqm = polygon_area_sqm(&self.polygon);
            }
            // An outline too detailed for 16-bit indices would be left unfilled; none come close.
            self.tri_indices = triangulate_polygon_indices(&self.polygon)
                .into_iter()
                .map(u16::try_from)
                .collect::<Result<_, _>>()
                .unwrap_or_default();
            if let Ok(ll) = LatLng::new(self.centroid.lat, self.centroid.lon) {
                self.parent_h3 = ll.to_cell(Resolution::Nine);
            }
        }
    }
}

pub fn default_melbourne_h3() -> CellIndex {
    LatLng::new(-37.8136, 144.9631)
        .expect("valid melbourne center")
        .to_cell(Resolution::Nine)
}

/// In-memory building layer (loaded from `melbourne.db` + R-Tree, or built-in Melbourne precincts).
#[derive(Debug, Clone)]
pub struct BuildingLayer {
    pub buildings: Vec<BuildingFootprint>,
    /// Cached parent index into `SuburbLayer::suburbs`.
    /// `None` outside every known suburb.
    pub parent_suburb_indices: Vec<Option<usize>>,
    /// ~1 km grid over the buildings, so a frame only touches what is on screen.
    pub cells: Vec<BuildingCell>,
    /// How each building joins the street network; empty until [`Self::link_streets`].
    links: Vec<Link>,
    /// Whether each suburb has any buildings.
    pub suburb_has_buildings: Vec<bool>,
}

#[derive(Debug, Clone)]
pub struct BuildingCell {
    /// Covers every building in the cell, including parts outside the grid square.
    pub bbox: BoundingBox,
    pub members: Vec<u32>,
}

/// Upper bound on buildings held in memory.
pub const MAX_BUILDINGS: usize = 1_000_000;

impl BuildingLayer {
    pub fn len(&self) -> usize {
        self.buildings.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buildings.is_empty()
    }

    /// Index `buildings`. Call [`Self::link_suburbs`] before scoring.
    pub fn new(buildings: Vec<BuildingFootprint>) -> Self {
        let mut grid: BTreeMap<(i32, i32), BuildingCell> = BTreeMap::new();
        for (i, b) in buildings.iter().enumerate() {
            let key = ((b.centroid.lat / 0.010).floor() as i32, (b.centroid.lon / 0.0125).floor() as i32);
            let cell = grid
                .entry(key)
                .or_insert_with(|| BuildingCell { bbox: b.bbox, members: Vec::new() });
            cell.bbox.min_lat = cell.bbox.min_lat.min(b.bbox.min_lat);
            cell.bbox.max_lat = cell.bbox.max_lat.max(b.bbox.max_lat);
            cell.bbox.min_lon = cell.bbox.min_lon.min(b.bbox.min_lon);
            cell.bbox.max_lon = cell.bbox.max_lon.max(b.bbox.max_lon);
            cell.members.push(i as u32);
        }
        Self {
            buildings,
            parent_suburb_indices: Vec::new(),
            cells: grid.into_values().collect(),
            links: Vec::new(),
            suburb_has_buildings: Vec::new(),
        }
    }

    /// Buildings whose bounding box touches `area`.
    pub fn visible(&self, area: BoundingBox) -> impl Iterator<Item = (usize, &BuildingFootprint)> {
        self.cells
            .iter()
            .filter(move |c| c.bbox.intersects(&area))
            .flat_map(|c| &c.members)
            .map(|&i| (i as usize, &self.buildings[i as usize]))
            .filter(move |(_, b)| b.bbox.intersects(&area))
    }

    pub fn find_building_at(&self, pt: LatLon) -> Option<usize> {
        self.cells
            .iter()
            .filter(|c| c.bbox.contains(pt))
            .flat_map(|c| &c.members)
            .map(|&i| i as usize)
            .find(|&i| self.buildings[i].contains_point(pt))
    }

    /// Ids are assigned in row order, so the expected slot is checked before searching.
    pub fn find_by_id(&self, id: u64) -> Option<usize> {
        let guess = id.checked_sub(1)? as usize;
        if self.buildings.get(guess).is_some_and(|b| b.id == id) {
            return Some(guess);
        }
        self.buildings.iter().position(|b| b.id == id)
    }

    pub fn link_suburbs(&mut self, suburbs: &SuburbLayer) {
        let by_id: HashMap<&str, usize> =
            suburbs.suburbs.iter().enumerate().map(|(i, s)| (s.id.as_str(), i)).collect();
        self.parent_suburb_indices = self
            .buildings
            .par_iter()
            .map(|b| by_id.get(b.suburb_id.as_str()).copied().or_else(|| suburbs.find_at(b.centroid)))
            .collect();
        self.suburb_has_buildings = vec![false; suburbs.len()];
        for &i in self.parent_suburb_indices.iter().flatten() {
            self.suburb_has_buildings[i] = true;
        }
    }

    /// Find the street in front of every building, so travel times need no search later.
    pub fn link_streets(&mut self, streets: Option<&Arc<StreetGraph>>) {
        self.links = streets
            .map(|s| self.buildings.par_iter().map(|b| s.link(b.centroid)).collect())
            .unwrap_or_default();
    }

    pub fn link_of(&self, idx: usize) -> Option<Link> {
        self.links.get(idx).copied()
    }

    /// Persist all buildings and populate the SQLite `buildings_rtree` spatial index.
    pub fn save_to_db(&self, conn: &Connection) -> Result<()> {
        let tx = conn.unchecked_transaction()?;
        tx.execute("DELETE FROM buildings_rtree", [])?;
        tx.execute("DELETE FROM buildings", [])?;
        {
            let mut stmt_b = tx.prepare(
                r#"
                INSERT INTO buildings (
                    building_id, osm_id, address, suburb, suburb_id, building_type,
                    levels, area_sqm, centroid_lat, centroid_lon, parent_h3,
                    arterial_noise_db, nearest_stop_walk_m, nearest_stop_name,
                    flood_risk, source, geom_json, supermarket_walk_m, supermarket_name
                ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)
                "#,
            )?;
            let mut stmt_r = tx.prepare(
                "INSERT INTO buildings_rtree (building_id, min_lon, max_lon, min_lat, max_lat) VALUES (?1,?2,?3,?4,?5)",
            )?;

            for b in &self.buildings {
                let geom_json = serde_json::to_string(&b.polygon)?;
                let h3_raw: i64 = u64::from(b.parent_h3) as i64;
                stmt_b.execute(params![
                    b.id as i64,
                    b.osm_id,
                    b.address,
                    b.suburb,
                    b.suburb_id,
                    b.building_type.as_db_str(),
                    b.levels as i64,
                    b.area_sqm,
                    b.centroid.lat,
                    b.centroid.lon,
                    h3_raw,
                    b.arterial_noise_db,
                    b.nearest_stop_walk_m,
                    b.nearest_stop_name,
                    b.flood_risk,
                    b.source,
                    geom_json,
                    b.supermarket_walk_m,
                    b.supermarket_name,
                ])?;
                stmt_r.execute(params![
                    b.id as i64,
                    b.bbox.min_lon,
                    b.bbox.max_lon,
                    b.bbox.min_lat,
                    b.bbox.max_lat,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Load buildings from `melbourne.db` (optionally bounded by an R-Tree viewport bbox).
    pub fn load_from_db(
        conn: &Connection,
        suburbs: &SuburbLayer,
        bbox: Option<BoundingBox>,
        limit: usize,
    ) -> Result<Self> {
        let mut rows_out: Vec<(BuildingFootprint, String)> = Vec::new();
        let sql = if bbox.is_some() {
            r#"
            SELECT b.building_id, b.osm_id, b.address, b.suburb, b.suburb_id, b.building_type,
                   b.levels, b.area_sqm, b.centroid_lat, b.centroid_lon, b.parent_h3,
                   b.arterial_noise_db, b.nearest_stop_walk_m, b.nearest_stop_name,
                   b.flood_risk, b.source, b.geom_json, b.supermarket_walk_m, b.supermarket_name
            FROM buildings b
            JOIN buildings_rtree r ON r.building_id = b.building_id
            WHERE r.max_lon >= ?1 AND r.min_lon <= ?2 AND r.max_lat >= ?3 AND r.min_lat <= ?4
            LIMIT ?5
            "#
        } else {
            r#"
            SELECT building_id, osm_id, address, suburb, suburb_id, building_type,
                   levels, area_sqm, centroid_lat, centroid_lon, parent_h3,
                   arterial_noise_db, nearest_stop_walk_m, nearest_stop_name,
                   flood_risk, source, geom_json, supermarket_walk_m, supermarket_name
            FROM buildings
            LIMIT ?1
            "#
        };

        let mut stmt = conn.prepare(sql)?;
        let mapper = |row: &rusqlite::Row<'_>| -> rusqlite::Result<(BuildingFootprint, String)> {
            let h3_raw: i64 = row.get(10)?;
            let parent_h3 = CellIndex::try_from(h3_raw as u64).unwrap_or_else(|_| {
                LatLng::new(-37.8136, 144.9631)
                    .unwrap()
                    .to_cell(Resolution::Nine)
            });
            let btype_str: String = row.get(5)?;
            let b = BuildingFootprint {
                id: row.get::<_, i64>(0)? as u64,
                osm_id: row.get(1)?,
                address: row.get(2)?,
                suburb: row.get(3)?,
                suburb_id: row.get(4)?,
                building_type: BuildingType::from_db_str(&btype_str),
                levels: row.get::<_, i64>(6)?.clamp(1, 99) as u8,
                area_sqm: row.get(7)?,
                centroid: LatLon::new(row.get(8)?, row.get(9)?),
                polygon: Vec::new(),
                tri_indices: Vec::new(),
                bbox: BoundingBox {
                    min_lat: 0.0,
                    max_lat: 0.0,
                    min_lon: 0.0,
                    max_lon: 0.0,
                },
                parent_h3,
                arterial_noise_db: row.get(11)?,
                nearest_stop_walk_m: row.get(12)?,
                nearest_stop_name: row.get(13)?,
                flood_risk: row.get(14)?,
                source: row.get(15)?,
                supermarket_walk_m: row.get(17)?,
                supermarket_name: row.get(18)?,
            };
            Ok((b, row.get(16)?))
        };

        if let Some(bb) = bbox {
            let rows = stmt.query_map(
                params![bb.min_lon, bb.max_lon, bb.min_lat, bb.max_lat, limit as i64],
                mapper,
            )?;
            for r in rows {
                rows_out.push(r?);
            }
        } else {
            let rows = stmt.query_map(params![limit as i64], mapper)?;
            for r in rows {
                rows_out.push(r?);
            }
        }

        // Parsing and triangulating dominate a large load, so they run on every core.
        let buildings = rows_out
            .into_par_iter()
            .map(|(mut b, geom_json)| {
                b.polygon = serde_json::from_str(&geom_json).unwrap_or_default();
                b.rebuild_geometry();
                b
            })
            .collect();
        let mut layer = Self::new(buildings);
        layer.link_suburbs(suburbs);
        Ok(layer)
    }
}

/// Generate rich Melbourne inner-city building footprints (including iconic Fitzroy streets like
/// `42 Napier St`, Gertrude St, Brunswick St, Carlton, CBD, Southbank, Richmond, St Kilda)
/// with realistic L-shaped and Victorian terrace footprints as an instant offline baseline
/// before/alongside real OSM Overpass sync.
pub fn generate_melbourne_baseline_buildings(
    suburbs: &SuburbLayer,
    transit: &TransitNetwork,
) -> BuildingLayer {
    let corridors = melbourne_noise_corridors();
    let flood_zones = melbourne_flood_zones();

    struct Precinct {
        suburb_id: &'static str,
        suburb_name: &'static str,
        streets: &'static [&'static str],
        center: LatLon,
        cols: usize,
        rows: usize,
        building_types: &'static [BuildingType],
    }

    let precincts = [
        Precinct {
            suburb_id: "fitzroy",
            suburb_name: "Fitzroy",
            streets: &["Napier St", "Gertrude St", "Brunswick St", "Moor St", "Condell St"],
            center: LatLon::new(-37.8045, 144.9792),
            cols: 20,
            rows: 18,
            building_types: &[
                BuildingType::TerraceHouse,
                BuildingType::MixedUse,
                BuildingType::Apartment,
                BuildingType::Heritage,
            ],
        },
        Precinct {
            suburb_id: "carlton",
            suburb_name: "Carlton",
            streets: &["Lygon St", "Drummond St", "Rathdowne St", "Elgin St"],
            center: LatLon::new(-37.7995, 144.9685),
            cols: 16,
            rows: 14,
            building_types: &[
                BuildingType::TerraceHouse,
                BuildingType::Apartment,
                BuildingType::Heritage,
                BuildingType::MixedUse,
            ],
        },
        Precinct {
            suburb_id: "melbourne_cbd",
            suburb_name: "Melbourne CBD",
            streets: &["Collins St", "Flinders Ln", "Bourke St", "Lt Collins St"],
            center: LatLon::new(-37.8152, 144.9655),
            cols: 18,
            rows: 15,
            building_types: &[
                BuildingType::Apartment,
                BuildingType::Commercial,
                BuildingType::MixedUse,
                BuildingType::Heritage,
            ],
        },
        Precinct {
            suburb_id: "southbank",
            suburb_name: "Southbank",
            streets: &["Southbank Blvd", "Sturt St", "City Rd", "Kavanagh St"],
            center: LatLon::new(-37.8242, 144.9642),
            cols: 15,
            rows: 13,
            building_types: &[
                BuildingType::Apartment,
                BuildingType::MixedUse,
                BuildingType::Commercial,
            ],
        },
        Precinct {
            suburb_id: "richmond",
            suburb_name: "Richmond",
            streets: &["Swan St", "Bridge Rd", "Lennox St", "Rowena Pde"],
            center: LatLon::new(-37.8215, 145.0005),
            cols: 16,
            rows: 14,
            building_types: &[
                BuildingType::TerraceHouse,
                BuildingType::Apartment,
                BuildingType::MixedUse,
                BuildingType::DetachedHouse,
            ],
        },
        Precinct {
            suburb_id: "st_kilda",
            suburb_name: "St Kilda",
            streets: &["Acland St", "Fitzroy St", "Barkly St", "Grey St"],
            center: LatLon::new(-37.8655, 144.9808),
            cols: 15,
            rows: 13,
            building_types: &[
                BuildingType::Apartment,
                BuildingType::TerraceHouse,
                BuildingType::Heritage,
                BuildingType::DetachedHouse,
            ],
        },
    ];

    let mut buildings = Vec::with_capacity(1500);
    let mut next_id = 1u64;

    // Seed flagship Fitzroy building ("42 Napier St, Fitzroy") matching the Swiss-GIS View 2 target!
    {
        let clat = -37.8042;
        let clon = 144.9794;
        let poly = vec![
            LatLon::new(clat - 0.00007, clon - 0.00008),
            LatLon::new(clat - 0.00007, clon + 0.00009),
            LatLon::new(clat + 0.00001, clon + 0.00009),
            LatLon::new(clat + 0.00001, clon + 0.00002),
            LatLon::new(clat + 0.00008, clon + 0.00002),
            LatLon::new(clat + 0.00008, clon - 0.00008),
        ];
        let centroid = LatLon::new(clat, clon);
        let (stop_name, stop_walk) = transit
            .nearest_stop(centroid)
            .map(|(s, d)| (s.name.clone(), d))
            .unwrap_or(("Gertrude St / Napier St".into(), 210.0));
        let mut b = BuildingFootprint {
            id: next_id,
            osm_id: None,
            address: "42 Napier St, Fitzroy".into(),
            suburb: "Fitzroy".into(),
            suburb_id: "fitzroy".into(),
            building_type: BuildingType::TerraceHouse,
            levels: 2,
            area_sqm: 185.0,
            centroid,
            polygon: poly,
            tri_indices: Vec::new(),
            bbox: BoundingBox {
                min_lat: 0.0,
                max_lat: 0.0,
                min_lon: 0.0,
                max_lon: 0.0,
            },
            parent_h3: LatLng::new(clat, clon)
                .unwrap()
                .to_cell(Resolution::Nine),
            arterial_noise_db: 51.4,
            nearest_stop_walk_m: stop_walk.min(220.0),
            nearest_stop_name: stop_name,
            supermarket_walk_m: None,
            supermarket_name: String::new(),
            flood_risk: 0.0,
            source: "Melbourne Baseline".into(),
        };
        b.rebuild_geometry();
        buildings.push(b);
        next_id += 1;
    }

    for p in &precincts {
        let step_lat = 0.00024;
        let step_lon = 0.00030;
        let start_lat = p.center.lat - (p.rows as f64 * 0.5) * step_lat;
        let start_lon = p.center.lon - (p.cols as f64 * 0.5) * step_lon;

        for r in 0..p.rows {
            if r % 5 == 2 {
                continue;
            }
            for c in 0..p.cols {
                if c % 6 == 3 {
                    continue;
                }
                let hash = ((next_id * 2654435761) ^ (r as u64 * 97) ^ (c as u64 * 31)) as usize;
                let btype = p.building_types[hash % p.building_types.len()];
                let clat = start_lat + r as f64 * step_lat;
                let clon = start_lon + c as f64 * step_lon;

                // Skip collision with flagship 42 Napier St
                if (clat - (-37.8042)).abs() < 0.00018 && (clon - 144.9794).abs() < 0.00022 {
                    continue;
                }

                let half_h = match btype {
                    BuildingType::Apartment | BuildingType::Commercial => 0.000086,
                    BuildingType::MixedUse | BuildingType::Heritage => 0.000074,
                    BuildingType::TerraceHouse | BuildingType::Unclassified => 0.000060,
                    BuildingType::DetachedHouse => 0.000066,
                };
                let half_w = match btype {
                    BuildingType::Apartment | BuildingType::Commercial => 0.000108,
                    BuildingType::MixedUse | BuildingType::Heritage => 0.000088,
                    BuildingType::TerraceHouse | BuildingType::Unclassified => 0.000056,
                    BuildingType::DetachedHouse => 0.000080,
                };

                // Mix rectangular and concave L-shaped footprints to verify earcutr triangulation.
                let polygon = if hash % 5 == 0 {
                    vec![
                        LatLon::new(clat - half_h, clon - half_w),
                        LatLon::new(clat - half_h, clon + half_w),
                        LatLon::new(clat, clon + half_w),
                        LatLon::new(clat, clon + half_w * 0.15),
                        LatLon::new(clat + half_h, clon + half_w * 0.15),
                        LatLon::new(clat + half_h, clon - half_w),
                    ]
                } else {
                    vec![
                        LatLon::new(clat - half_h, clon - half_w),
                        LatLon::new(clat - half_h, clon + half_w),
                        LatLon::new(clat + half_h, clon + half_w),
                        LatLon::new(clat + half_h, clon - half_w),
                    ]
                };

                let centroid = LatLon::new(clat, clon);
                let parent_h3 = LatLng::new(clat, clon)
                    .expect("valid building coord")
                    .to_cell(Resolution::Nine);
                let arterial_noise_db = estimate_corridor_noise_db(
                    centroid,
                    &corridors,
                    47.0 + (hash % 7) as f32,
                );
                let (nearest_stop_name, nearest_stop_walk_m) = transit
                    .nearest_stop(centroid)
                    .map(|(s, d)| (s.name.clone(), d))
                    .unwrap_or_else(|| ("Local Stop".into(), 320.0));
                let flood_risk = flood_risk_at(centroid, &flood_zones);
                let levels = match btype {
                    BuildingType::Apartment => 5 + (hash % 14) as u8,
                    BuildingType::Commercial => 6 + (hash % 20) as u8,
                    BuildingType::MixedUse => 3 + (hash % 4) as u8,
                    BuildingType::Heritage => 2 + (hash % 2) as u8,
                    BuildingType::TerraceHouse | BuildingType::Unclassified => 2,
                    BuildingType::DetachedHouse => 1 + (hash % 2) as u8,
                };
                let street = p.streets[(r + c) % p.streets.len()];
                let house_num = 8 + (r * 10 + c * 2);

                let mut b = BuildingFootprint {
                    id: next_id,
                    osm_id: None,
                    address: format!("{house_num} {street}, {}", p.suburb_name),
                    suburb: p.suburb_name.to_string(),
                    suburb_id: p.suburb_id.to_string(),
                    building_type: btype,
                    levels,
                    area_sqm: 0.0,
                    centroid,
                    polygon,
                    tri_indices: Vec::new(),
                    bbox: BoundingBox {
                        min_lat: 0.0,
                        max_lat: 0.0,
                        min_lon: 0.0,
                        max_lon: 0.0,
                    },
                    parent_h3,
                    arterial_noise_db,
                    nearest_stop_walk_m,
                    nearest_stop_name,
                    supermarket_walk_m: None,
                    supermarket_name: String::new(),
                    flood_risk,
                    source: "Melbourne Baseline".into(),
                };
                b.rebuild_geometry();
                buildings.push(b);
                next_id += 1;
            }
        }
    }

    let mut layer = BuildingLayer::new(buildings);
    layer.link_suburbs(suburbs);
    layer
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::init_region_db;
    use crate::suburbs::build_melbourne_suburbs;

    #[test]
    fn baseline_buildings_persist_and_query_rtree() {
        let suburbs = build_melbourne_suburbs();
        let transit = TransitNetwork::build_melbourne_default();
        let layer = generate_melbourne_baseline_buildings(&suburbs, &transit);
        assert!(layer.len() > 700);
        assert_eq!(layer.buildings[0].address, "42 Napier St, Fitzroy");
        assert!(!layer.buildings[0].tri_indices.is_empty());

        let tmp = std::env::temp_dir().join("livability_buildings_rtree_test.db");
        let _ = std::fs::remove_file(&tmp);
        let conn = init_region_db(&tmp).unwrap();
        layer.save_to_db(&conn).unwrap();

        let fitzroy_box = BoundingBox {
            min_lat: -37.808,
            max_lat: -37.800,
            min_lon: 144.974,
            max_lon: 144.985,
        };
        let queried = BuildingLayer::load_from_db(&conn, &suburbs, Some(fitzroy_box), 1000).unwrap();
        assert!(!queried.is_empty());
        assert!(queried.buildings.iter().any(|b| b.address.contains("Napier St")));
        let _ = std::fs::remove_file(&tmp);
    }
}
