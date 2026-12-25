use crate::geo::{
    BoundingBox, LatLon, lat_lon_to_world, point_in_polygon, triangulate_polygon_indices,
};
use anyhow::Result;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

/// Canonical Greater Melbourne Suburb / SAL polygon with real-world domain attributes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SuburbRecord {
    pub id: String,
    pub name: String,
    pub postcode: String,
    pub lga: String,
    pub centroid: LatLon,
    /// Median 2-bedroom rental price ($ AUD / week, DFFH Victorian Rental Report ranges).
    pub median_rent_2br: f32,
    /// Median 3-bedroom rental price ($ AUD / week).
    pub median_rent_3br: f32,
    /// Recorded criminal incidents per 100k population (CSA Victoria ranges).
    pub crime_per_100k: f32,
    /// Walkability & street connectivity index (`0..100`).
    pub walkability_idx: f32,
    /// Urban tree canopy coverage % (DEECA).
    pub canopy_pct: f32,
    /// Typical neighborhood daytime arterial road noise (dB).
    pub avg_noise_db: f32,
    /// Cafes, groceries, parks, health amenities density (`0..100`).
    pub amenity_density: f32,
    /// Local government school & education catchment score (`0..100`).
    pub school_score: f32,
    /// Fraction of suburb exposed to LSIO flood overlays (`0..1`).
    pub flood_exposure: f32,
    /// Suburb the rent, crime and other built-in figures were written for: usually this one,
    /// sometimes a neighbour. `None` = there are none here and the fields above hold zeros
    /// (road noise excepted, which is modelled everywhere).
    pub figures_from: Option<String>,
    /// Typical street addresses, spread over the suburb. Trips are judged from these rather than
    /// from the middle, which is often a park or a railway yard.
    pub samples: Vec<LatLon>,
    /// Median walk to a big supermarket, in street metres.
    pub supermarket_walk_m: Option<f32>,
    /// Outer polygon ring in WGS84.
    pub polygon: Vec<LatLon>,
    /// Precomputed Web Mercator `[x, y]` vertices matching `polygon`.
    pub world_polygon: Vec<[f64; 2]>,
    /// `earcutr` triangle indices into `world_polygon`.
    pub tri_indices: Vec<usize>,
    pub bbox: BoundingBox,
}

impl SuburbRecord {
    pub fn contains_point(&self, pt: LatLon) -> bool {
        self.bbox.contains(pt) && point_in_polygon(pt, &self.polygon)
    }

    pub fn has_figures(&self) -> bool {
        self.figures_from.is_some()
    }

    /// `3065 · Yarra`, leaving out what is not known.
    pub fn place_line(&self) -> String {
        let known: Vec<&str> = [self.postcode.as_str(), &self.lga].into_iter().filter(|t| !t.is_empty()).collect();
        known.join(" · ")
    }

    pub fn rebuild_geometry(&mut self) {
        self.bbox = BoundingBox::from_points(&self.polygon);
        self.world_polygon = self
            .polygon
            .iter()
            .map(|&ll| {
                let wp = lat_lon_to_world(ll);
                [wp.x, wp.y]
            })
            .collect();
        self.tri_indices = triangulate_polygon_indices(&self.polygon);
    }
}

#[derive(Debug, Clone)]
pub struct SuburbLayer {
    pub suburbs: Vec<SuburbRecord>,
}

impl SuburbLayer {
    pub fn len(&self) -> usize {
        self.suburbs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.suburbs.is_empty()
    }

    pub fn find_at(&self, pt: LatLon) -> Option<usize> {
        self.suburbs.iter().position(|s| s.contains_point(pt))
    }

    pub fn find_by_id(&self, id: &str) -> Option<usize> {
        self.suburbs.iter().position(|s| s.id == id)
    }

    pub fn find_nearest(&self, pt: LatLon) -> Option<usize> {
        if let Some(exact) = self.find_at(pt) {
            return Some(exact);
        }
        self.suburbs
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| {
                let da = (a.centroid.lat - pt.lat).powi(2) + (a.centroid.lon - pt.lon).powi(2);
                let db = (b.centroid.lat - pt.lat).powi(2) + (b.centroid.lon - pt.lon).powi(2);
                da.total_cmp(&db)
            })
            .map(|(idx, _)| idx)
    }

    /// Save all suburbs into `melbourne.db::suburbs`.
    pub fn save_to_db(&self, conn: &Connection) -> Result<()> {
        let tx = conn.unchecked_transaction()?;
        tx.execute("DELETE FROM suburbs", [])?;
        {
            let mut stmt = tx.prepare(
                r#"
                INSERT OR REPLACE INTO suburbs (
                    suburb_id, name, postcode, lga, centroid_lat, centroid_lon,
                    median_rent_2br, median_rent_3br, crime_per_100k, walkability_idx,
                    canopy_pct, avg_noise_db, amenity_density, school_score,
                    flood_exposure, geom_json, figures_from, samples_json, supermarket_walk_m
                ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)
                "#,
            )?;
            for s in &self.suburbs {
                let geom_json = serde_json::to_string(&s.polygon)?;
                stmt.execute(params![
                    s.id,
                    s.name,
                    s.postcode,
                    s.lga,
                    s.centroid.lat,
                    s.centroid.lon,
                    s.median_rent_2br,
                    s.median_rent_3br,
                    s.crime_per_100k,
                    s.walkability_idx,
                    s.canopy_pct,
                    s.avg_noise_db,
                    s.amenity_density,
                    s.school_score,
                    s.flood_exposure,
                    geom_json,
                    s.figures_from,
                    serde_json::to_string(&s.samples)?,
                    s.supermarket_walk_m,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Load suburbs from `melbourne.db::suburbs` (returns empty if table has 0 rows).
    pub fn load_from_db(conn: &Connection) -> Result<Self> {
        let mut stmt = conn.prepare(
            r#"
            SELECT suburb_id, name, postcode, lga, centroid_lat, centroid_lon,
                   median_rent_2br, median_rent_3br, crime_per_100k, walkability_idx,
                   canopy_pct, avg_noise_db, amenity_density, school_score,
                   flood_exposure, geom_json, figures_from, samples_json, supermarket_walk_m
            FROM suburbs
            ORDER BY name ASC
            "#,
        )?;
        let rows = stmt.query_map([], |row| {
            let geom_json: String = row.get(15)?;
            let polygon: Vec<LatLon> = serde_json::from_str(&geom_json).unwrap_or_default();
            let name: String = row.get(1)?;
            let centroid = LatLon::new(row.get(4)?, row.get(5)?);
            // Rows from before real outlines were stored have no samples, and all had figures.
            let samples: Option<Vec<LatLon>> =
                row.get::<_, Option<String>>(17)?.and_then(|j| serde_json::from_str(&j).ok());
            let mut rec = SuburbRecord {
                id: row.get(0)?,
                figures_from: if samples.is_some() { row.get(16)? } else { Some(name.clone()) },
                samples: samples.unwrap_or_else(|| vec![centroid]),
                supermarket_walk_m: row.get(18)?,
                name,
                postcode: row.get(2)?,
                lga: row.get(3)?,
                centroid,
                median_rent_2br: row.get(6)?,
                median_rent_3br: row.get(7)?,
                crime_per_100k: row.get(8)?,
                walkability_idx: row.get(9)?,
                canopy_pct: row.get(10)?,
                avg_noise_db: row.get(11)?,
                amenity_density: row.get(12)?,
                school_score: row.get(13)?,
                flood_exposure: row.get(14)?,
                polygon,
                world_polygon: Vec::new(),
                tri_indices: Vec::new(),
                bbox: BoundingBox {
                    min_lat: 0.0,
                    max_lat: 0.0,
                    min_lon: 0.0,
                    max_lon: 0.0,
                },
            };
            rec.rebuild_geometry();
            Ok(rec)
        })?;
        let mut suburbs = Vec::new();
        for r in rows {
            suburbs.push(r?);
        }
        Ok(Self { suburbs })
    }
}

/// The suburbs the built-in figures were written for, used as they are until real outlines have been
/// read from OpenStreetMap and as the source of figures after that.
///
/// Build a tightly-fitted Voronoi-clipped organic polygon around each Melbourne suburb centroid
/// so adjacent Greater Melbourne suburbs tile cleanly with crisp shared borders and open Port Phillip Bay!
pub fn build_melbourne_suburbs() -> SuburbLayer {
    struct Seed {
        id: &'static str,
        name: &'static str,
        postcode: &'static str,
        lga: &'static str,
        lat: f64,
        lon: f64,
        rent_2br: f32,
        rent_3br: f32,
        crime: f32,
        walk: f32,
        canopy: f32,
        noise: f32,
        amenity: f32,
        school: f32,
        flood: f32,
    }

    let seeds = [
        // Inner Core
        Seed { id: "melbourne_cbd", name: "Melbourne CBD", postcode: "3000", lga: "Melbourne", lat: -37.8136, lon: 144.9631, rent_2br: 720.0, rent_3br: 980.0, crime: 14200.0, walk: 99.0, canopy: 14.0, noise: 68.0, amenity: 99.0, school: 74.0, flood: 0.05 },
        Seed { id: "docklands", name: "Docklands", postcode: "3008", lga: "Melbourne", lat: -37.8155, lon: 144.9435, rent_2br: 690.0, rent_3br: 920.0, crime: 8600.0, walk: 86.0, canopy: 9.0, noise: 64.0, amenity: 78.0, school: 72.0, flood: 0.25 },
        Seed { id: "west_melbourne", name: "West Melbourne", postcode: "3003", lga: "Melbourne", lat: -37.8075, lon: 144.9465, rent_2br: 630.0, rent_3br: 840.0, crime: 7200.0, walk: 88.0, canopy: 16.0, noise: 63.0, amenity: 80.0, school: 76.0, flood: 0.12 },
        Seed { id: "north_melbourne", name: "North Melbourne", postcode: "3051", lga: "Melbourne", lat: -37.7985, lon: 144.9480, rent_2br: 620.0, rent_3br: 860.0, crime: 6800.0, walk: 92.0, canopy: 22.0, noise: 60.0, amenity: 86.0, school: 85.0, flood: 0.18 },
        Seed { id: "parkville", name: "Parkville", postcode: "3052", lga: "Melbourne", lat: -37.7880, lon: 144.9530, rent_2br: 640.0, rent_3br: 890.0, crime: 5100.0, walk: 86.0, canopy: 38.0, noise: 56.0, amenity: 78.0, school: 92.0, flood: 0.04 },
        Seed { id: "carlton", name: "Carlton", postcode: "3053", lga: "Melbourne", lat: -37.8000, lon: 144.9668, rent_2br: 650.0, rent_3br: 890.0, crime: 7800.0, walk: 96.0, canopy: 24.0, noise: 61.0, amenity: 95.0, school: 88.0, flood: 0.02 },
        Seed { id: "carlton_north", name: "Carlton North", postcode: "3054", lga: "Yarra", lat: -37.7845, lon: 144.9695, rent_2br: 680.0, rent_3br: 960.0, crime: 4900.0, walk: 93.0, canopy: 32.0, noise: 53.0, amenity: 90.0, school: 90.0, flood: 0.02 },
        Seed { id: "fitzroy", name: "Fitzroy", postcode: "3065", lga: "Yarra", lat: -37.8012, lon: 144.9788, rent_2br: 675.0, rent_3br: 950.0, crime: 8100.0, walk: 97.0, canopy: 24.0, noise: 59.0, amenity: 96.0, school: 84.0, flood: 0.02 },
        Seed { id: "fitzroy_north", name: "Fitzroy North", postcode: "3068", lga: "Yarra", lat: -37.7845, lon: 144.9850, rent_2br: 670.0, rent_3br: 950.0, crime: 4700.0, walk: 92.0, canopy: 31.0, noise: 53.0, amenity: 90.0, school: 89.0, flood: 0.03 },
        Seed { id: "collingwood", name: "Collingwood", postcode: "3066", lga: "Yarra", lat: -37.8025, lon: 144.9895, rent_2br: 660.0, rent_3br: 920.0, crime: 8900.0, walk: 95.0, canopy: 18.0, noise: 63.0, amenity: 94.0, school: 80.0, flood: 0.04 },
        Seed { id: "abbotsford", name: "Abbotsford", postcode: "3067", lga: "Yarra", lat: -37.8030, lon: 145.0010, rent_2br: 640.0, rent_3br: 890.0, crime: 6900.0, walk: 90.0, canopy: 28.0, noise: 58.0, amenity: 88.0, school: 82.0, flood: 0.14 },
        Seed { id: "clifton_hill", name: "Clifton Hill", postcode: "3068", lga: "Yarra", lat: -37.7885, lon: 144.9975, rent_2br: 650.0, rent_3br: 930.0, crime: 4600.0, walk: 88.0, canopy: 33.0, noise: 57.0, amenity: 84.0, school: 88.0, flood: 0.08 },
        Seed { id: "east_melbourne", name: "East Melbourne", postcode: "3002", lga: "Melbourne", lat: -37.8145, lon: 144.9855, rent_2br: 740.0, rent_3br: 1080.0, crime: 5600.0, walk: 95.0, canopy: 36.0, noise: 57.0, amenity: 91.0, school: 87.0, flood: 0.02 },
        Seed { id: "richmond", name: "Richmond", postcode: "3121", lga: "Yarra", lat: -37.8195, lon: 145.0015, rent_2br: 660.0, rent_3br: 940.0, crime: 7900.0, walk: 94.0, canopy: 21.0, noise: 62.0, amenity: 95.0, school: 83.0, flood: 0.06 },
        Seed { id: "cremorne", name: "Cremorne", postcode: "3121", lga: "Yarra", lat: -37.8285, lon: 144.9945, rent_2br: 685.0, rent_3br: 960.0, crime: 6400.0, walk: 91.0, canopy: 17.0, noise: 64.0, amenity: 89.0, school: 82.0, flood: 0.10 },

        // South & Bayside
        Seed { id: "southbank", name: "Southbank", postcode: "3006", lga: "Melbourne", lat: -37.8245, lon: 144.9635, rent_2br: 710.0, rent_3br: 970.0, crime: 8300.0, walk: 94.0, canopy: 15.0, noise: 66.0, amenity: 92.0, school: 75.0, flood: 0.35 },
        Seed { id: "south_melbourne", name: "South Melbourne", postcode: "3205", lga: "Port Phillip", lat: -37.8335, lon: 144.9590, rent_2br: 690.0, rent_3br: 980.0, crime: 6700.0, walk: 94.0, canopy: 24.0, noise: 58.0, amenity: 94.0, school: 84.0, flood: 0.16 },
        Seed { id: "port_melbourne", name: "Port Melbourne", postcode: "3207", lga: "Port Phillip", lat: -37.8385, lon: 144.9380, rent_2br: 700.0, rent_3br: 990.0, crime: 6100.0, walk: 85.0, canopy: 18.0, noise: 59.0, amenity: 85.0, school: 83.0, flood: 0.22 },
        Seed { id: "albert_park", name: "Albert Park", postcode: "3206", lga: "Port Phillip", lat: -37.8445, lon: 144.9585, rent_2br: 740.0, rent_3br: 1120.0, crime: 4500.0, walk: 90.0, canopy: 30.0, noise: 52.0, amenity: 89.0, school: 92.0, flood: 0.10 },
        Seed { id: "south_yarra", name: "South Yarra", postcode: "3141", lga: "Stonnington", lat: -37.8395, lon: 144.9920, rent_2br: 690.0, rent_3br: 1020.0, crime: 7600.0, walk: 95.0, canopy: 29.0, noise: 60.0, amenity: 96.0, school: 87.0, flood: 0.05 },
        Seed { id: "prahran", name: "Prahran", postcode: "3181", lga: "Stonnington", lat: -37.8520, lon: 144.9945, rent_2br: 660.0, rent_3br: 960.0, crime: 7400.0, walk: 95.0, canopy: 23.0, noise: 60.0, amenity: 96.0, school: 85.0, flood: 0.02 },
        Seed { id: "st_kilda", name: "St Kilda", postcode: "3182", lga: "Port Phillip", lat: -37.8645, lon: 144.9805, rent_2br: 620.0, rent_3br: 890.0, crime: 9200.0, walk: 93.0, canopy: 22.0, noise: 61.0, amenity: 94.0, school: 80.0, flood: 0.14 },
        Seed { id: "st_kilda_east", name: "St Kilda East", postcode: "3183", lga: "Port Phillip", lat: -37.8640, lon: 145.0020, rent_2br: 580.0, rent_3br: 840.0, crime: 5800.0, walk: 87.0, canopy: 27.0, noise: 55.0, amenity: 84.0, school: 84.0, flood: 0.04 },
        Seed { id: "elwood", name: "Elwood", postcode: "3184", lga: "Port Phillip", lat: -37.8825, lon: 144.9865, rent_2br: 635.0, rent_3br: 940.0, crime: 4800.0, walk: 86.0, canopy: 31.0, noise: 51.0, amenity: 86.0, school: 87.0, flood: 0.30 },
        Seed { id: "brighton", name: "Brighton", postcode: "3186", lga: "Bayside", lat: -37.9080, lon: 145.0020, rent_2br: 720.0, rent_3br: 1150.0, crime: 4200.0, walk: 76.0, canopy: 35.0, noise: 50.0, amenity: 83.0, school: 94.0, flood: 0.08 },

        // Inner & Middle North
        Seed { id: "brunswick", name: "Brunswick", postcode: "3056", lga: "Merri-bek", lat: -37.7670, lon: 144.9620, rent_2br: 580.0, rent_3br: 820.0, crime: 6500.0, walk: 91.0, canopy: 19.0, noise: 60.0, amenity: 92.0, school: 81.0, flood: 0.04 },
        Seed { id: "brunswick_east", name: "Brunswick East", postcode: "3057", lga: "Merri-bek", lat: -37.7690, lon: 144.9795, rent_2br: 590.0, rent_3br: 830.0, crime: 5400.0, walk: 89.0, canopy: 24.0, noise: 56.0, amenity: 89.0, school: 83.0, flood: 0.06 },
        Seed { id: "northcote", name: "Northcote", postcode: "3070", lga: "Darebin", lat: -37.7705, lon: 145.0010, rent_2br: 600.0, rent_3br: 860.0, crime: 5600.0, walk: 89.0, canopy: 28.0, noise: 56.0, amenity: 91.0, school: 89.0, flood: 0.08 },
        Seed { id: "thornbury", name: "Thornbury", postcode: "3071", lga: "Darebin", lat: -37.7545, lon: 145.0030, rent_2br: 550.0, rent_3br: 790.0, crime: 5500.0, walk: 84.0, canopy: 25.0, noise: 56.0, amenity: 86.0, school: 85.0, flood: 0.06 },
        Seed { id: "coburg", name: "Coburg", postcode: "3058", lga: "Merri-bek", lat: -37.7435, lon: 144.9655, rent_2br: 530.0, rent_3br: 740.0, crime: 6100.0, walk: 82.0, canopy: 22.0, noise: 58.0, amenity: 84.0, school: 80.0, flood: 0.08 },

        // Inner & Middle East
        Seed { id: "kew", name: "Kew", postcode: "3101", lga: "Boroondara", lat: -37.8050, lon: 145.0345, rent_2br: 620.0, rent_3br: 960.0, crime: 3900.0, walk: 79.0, canopy: 41.0, noise: 52.0, amenity: 84.0, school: 95.0, flood: 0.05 },
        Seed { id: "hawthorn", name: "Hawthorn", postcode: "3122", lga: "Boroondara", lat: -37.8235, lon: 145.0315, rent_2br: 610.0, rent_3br: 940.0, crime: 4800.0, walk: 87.0, canopy: 36.0, noise: 55.0, amenity: 90.0, school: 94.0, flood: 0.04 },
        Seed { id: "camberwell", name: "Camberwell", postcode: "3124", lga: "Boroondara", lat: -37.8375, lon: 145.0640, rent_2br: 600.0, rent_3br: 930.0, crime: 3600.0, walk: 80.0, canopy: 40.0, noise: 51.0, amenity: 86.0, school: 96.0, flood: 0.02 },
        Seed { id: "toorak", name: "Toorak", postcode: "3142", lga: "Stonnington", lat: -37.8425, lon: 145.0165, rent_2br: 720.0, rent_3br: 1180.0, crime: 4100.0, walk: 82.0, canopy: 42.0, noise: 50.0, amenity: 85.0, school: 93.0, flood: 0.03 },
        Seed { id: "malvern", name: "Malvern", postcode: "3144", lga: "Stonnington", lat: -37.8590, lon: 145.0320, rent_2br: 620.0, rent_3br: 960.0, crime: 4300.0, walk: 84.0, canopy: 37.0, noise: 53.0, amenity: 88.0, school: 93.0, flood: 0.02 },
        Seed { id: "caulfield", name: "Caulfield", postcode: "3162", lga: "Glen Eira", lat: -37.8780, lon: 145.0255, rent_2br: 580.0, rent_3br: 860.0, crime: 4400.0, walk: 80.0, canopy: 30.0, noise: 54.0, amenity: 84.0, school: 91.0, flood: 0.03 },

        // Inner West
        Seed { id: "footscray", name: "Footscray", postcode: "3011", lga: "Maribyrnong", lat: -37.8005, lon: 144.8995, rent_2br: 510.0, rent_3br: 710.0, crime: 9100.0, walk: 86.0, canopy: 15.0, noise: 63.0, amenity: 88.0, school: 76.0, flood: 0.24 },
        Seed { id: "yarraville", name: "Yarraville", postcode: "3013", lga: "Maribyrnong", lat: -37.8170, lon: 144.8895, rent_2br: 560.0, rent_3br: 790.0, crime: 5200.0, walk: 84.0, canopy: 21.0, noise: 58.0, amenity: 87.0, school: 85.0, flood: 0.08 },
        Seed { id: "williamstown", name: "Williamstown", postcode: "3016", lga: "Hobsons Bay", lat: -37.8615, lon: 144.8960, rent_2br: 600.0, rent_3br: 860.0, crime: 4100.0, walk: 79.0, canopy: 26.0, noise: 51.0, amenity: 83.0, school: 89.0, flood: 0.14 },
        Seed { id: "essendon", name: "Essendon", postcode: "3040", lga: "Moonee Valley", lat: -37.7525, lon: 144.9165, rent_2br: 540.0, rent_3br: 780.0, crime: 4900.0, walk: 81.0, canopy: 27.0, noise: 57.0, amenity: 84.0, school: 89.0, flood: 0.04 },
    ];

    let centers: Vec<(f64, f64)> = seeds.iter().map(|s| (s.lon, s.lat)).collect();
    let mut suburbs = Vec::with_capacity(seeds.len());

    for (idx, s) in seeds.iter().enumerate() {
        // Start with a 24-vertex bounding disk around the suburb centroid (radius ~2.8 km),
        // then clip against the perpendicular bisector of every neighboring suburb (exact Voronoi cell)
        // AND clip against the Port Phillip Bay coastline so bayside suburbs follow the water cleanly.
        let radius_lat = 0.022;
        let radius_lon = 0.028;
        let mut poly: Vec<(f64, f64)> = (0..20)
            .map(|k| {
                let a = std::f64::consts::TAU * (k as f64) / 20.0;
                (s.lon + radius_lon * a.cos(), s.lat + radius_lat * a.sin())
            })
            .collect();

        // Scale coordinates isotropically around Melbourne latitude for clean bisectors.
        let cos_lat = (-37.81f64).to_radians().cos();
        let px = s.lon * cos_lat;
        let py = s.lat;

        for (j, &(olon, olat)) in centers.iter().enumerate() {
            if j == idx {
                continue;
            }
            let qx = olon * cos_lat;
            let qy = olat;
            let dx = qx - px;
            let dy = qy - py;
            if dx * dx + dy * dy > 0.008 {
                continue;
            }
            let mx = 0.5 * (px + qx);
            let my = 0.5 * (py + qy);
            // Keep half-plane where (x - m) . (q - p) <= 0.
            poly = clip_half_plane(&poly, |lon, lat| {
                let x = lon * cos_lat;
                let y = lat;
                (x - mx) * dx + (y - my) * dy <= 0.0
            }, |a, b| {
                let ax = a.0 * cos_lat;
                let ay = a.1;
                let bx = b.0 * cos_lat;
                let by = b.1;
                let da = (ax - mx) * dx + (ay - my) * dy;
                let db = (bx - mx) * dx + (by - my) * dy;
                let t = (da / (da - db + 1e-15)).clamp(0.0, 1.0);
                (a.0 + t * (b.0 - a.0), a.1 + t * (b.1 - a.1))
            });
        }

        // Clip east-side Port Phillip Bay coastline (St Kilda -> Elwood -> Brighton) for eastern suburbs
        if s.lon > 144.92 && s.lat < -37.83 {
            // Line from Port Melbourne (-37.844, 144.930) to Brighton (-37.920, 144.985)
            let ax = 144.930;
            let ay = -37.844;
            let bx = 144.988;
            let by = -37.925;
            // Land is east/north of this line -> cross product >= 0
            poly = clip_half_plane(
                &poly,
                |lon, lat| (bx - ax) * (lat - ay) - (by - ay) * (lon - ax) >= 0.0,
                |p, q| {
                    let dp = (bx - ax) * (p.1 - ay) - (by - ay) * (p.0 - ax);
                    let dq = (bx - ax) * (q.1 - ay) - (by - ay) * (q.0 - ax);
                    let t = (dp / (dp - dq + 1e-15)).clamp(0.0, 1.0);
                    (p.0 + t * (q.0 - p.0), p.1 + t * (q.1 - p.1))
                },
            );
        }

        let polygon: Vec<LatLon> = poly
            .into_iter()
            .map(|(lon, lat)| LatLon::new(lat, lon))
            .collect();

        let mut rec = SuburbRecord {
            id: s.id.to_string(),
            name: s.name.to_string(),
            postcode: s.postcode.to_string(),
            lga: s.lga.to_string(),
            centroid: LatLon::new(s.lat, s.lon),
            median_rent_2br: s.rent_2br,
            median_rent_3br: s.rent_3br,
            crime_per_100k: s.crime,
            walkability_idx: s.walk,
            canopy_pct: s.canopy,
            avg_noise_db: s.noise,
            amenity_density: s.amenity,
            school_score: s.school,
            flood_exposure: s.flood,
            figures_from: Some(s.name.to_string()),
            samples: vec![LatLon::new(s.lat, s.lon)],
            supermarket_walk_m: None,
            polygon,
            world_polygon: Vec::new(),
            tri_indices: Vec::new(),
            bbox: BoundingBox {
                min_lat: 0.0,
                max_lat: 0.0,
                min_lon: 0.0,
                max_lon: 0.0,
            },
        };
        rec.rebuild_geometry();
        suburbs.push(rec);
    }

    SuburbLayer { suburbs }
}

fn clip_half_plane<F, I>(poly: &[(f64, f64)], inside: F, intersect: I) -> Vec<(f64, f64)>
where
    F: Fn(f64, f64) -> bool,
    I: Fn((f64, f64), (f64, f64)) -> (f64, f64),
{
    if poly.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(poly.len() + 2);
    let n = poly.len();
    for i in 0..n {
        let cur = poly[i];
        let prev = poly[(i + n - 1) % n];
        let cur_in = inside(cur.0, cur.1);
        let prev_in = inside(prev.0, prev.1);
        if cur_in {
            if !prev_in {
                out.push(intersect(prev, cur));
            }
            out.push(cur);
        } else if prev_in {
            out.push(intersect(prev, cur));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn melbourne_suburbs_build_and_hit_test() {
        let layer = build_melbourne_suburbs();
        assert!(layer.len() >= 35);
        for s in &layer.suburbs {
            assert!(s.polygon.len() >= 3, "suburb {} has too few verts", s.name);
            assert!(
                !s.tri_indices.is_empty(),
                "suburb {} failed triangulation",
                s.name
            );
            assert!(
                s.contains_point(s.centroid),
                "suburb {} does not contain its own centroid",
                s.name
            );
        }
        let fitzroy_idx = layer.find_at(LatLon::new(-37.8012, 144.9788));
        assert!(fitzroy_idx.is_some());
        assert_eq!(layer.suburbs[fitzroy_idx.unwrap()].name, "Fitzroy");
    }
}
