use crate::geo::TileCoord;
use crate::offline_map::{CONTEXT_ZOOM, OfflineMap, in_region};
use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MapTheme {
    Dark,
    Light,
}

/// What to draw under the overlays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum BasemapStyle {
    /// OpenStreetMap drawn here from the file on this computer: the world roughly, Melbourne in detail.
    /// (Also opens settings saved with map styles that are gone.)
    #[default]
    #[serde(alias = "VicMap", alias = "OsmDetailed", alias = "MinimalGray")]
    Offline,
    /// Official Victorian Government High-Res Aerial Photography PNG (z0–20, real Melbourne rooftops).
    Aerial,
}

impl BasemapStyle {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Offline => "Offline",
            Self::Aerial => "Aerial",
        }
    }

    pub fn max_zoom(&self) -> u8 {
        20
    }

    /// Light-only cartography: the renderer inverts its lightness under the dark theme, which
    /// keeps street names and full zoom depth.
    pub fn inverts_in_dark(&self) -> bool {
        *self == Self::Offline
    }

    pub fn all() -> [Self; 2] {
        [Self::Offline, Self::Aerial]
    }
}

#[derive(Debug, Clone)]
pub struct DecodedTile {
    pub coord: TileCoord,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    /// Stand-in for a tile that could not be fetched (enlarged ancestor or procedural preview).
    /// The loader shows it but keeps retrying for the real one.
    pub provisional: bool,
}

/// Offline & write-through cached tile backend trait.
pub trait TileSource: Send + Sync {
    fn name(&self) -> &str;
    fn load_tile(&self, coord: TileCoord, theme: MapTheme, style: BasemapStyle) -> Option<DecodedTile>;
}

/// Offline MBTiles (SQLite) raster tile reader.
pub struct MbtilesTileSource {
    label: String,
    conn: Mutex<Connection>,
}

impl MbtilesTileSource {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("failed to open mbtiles at {}", path.display()))?;
        let label = format!(
            "MBTiles ({})",
            path.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("offline.mbtiles")
        );
        Ok(Self {
            label,
            conn: Mutex::new(conn),
        })
    }
}

impl TileSource for MbtilesTileSource {
    fn name(&self) -> &str {
        &self.label
    }

    fn load_tile(&self, coord: TileCoord, _theme: MapTheme, _style: BasemapStyle) -> Option<DecodedTile> {
        let conn = self.conn.lock().ok()?;
        let tms_y = coord.tms_y();
        let bytes: Vec<u8> = conn
            .query_row(
                "SELECT tile_data FROM tiles WHERE zoom_level = ?1 AND tile_column = ?2 AND tile_row = ?3",
                rusqlite::params![coord.z as i64, coord.x as i64, tms_y as i64],
                |row| row.get(0),
            )
            .ok()?;
        decode_image_bytes(coord, &bytes)
    }
}

/// How aerial photos are filed in the cache.
const AERIAL_KEY: &str = "vicmap_aerial_png";

/// The map kept on this computer, and aerial photos: fetched politely, one at a time, and kept in
/// `basemap_cache.sqlite`. Photos are only fetched for Melbourne up close; the stored map shows the rest.
pub struct CachedBasemapSource {
    cache_conn: Mutex<Connection>,
    client: reqwest::blocking::Client,
    offline_mode: Arc<AtomicBool>,
    last_fetch: Mutex<Instant>,
    offline_map: OfflineMap,
    fallback: ProceduralBasemapSource,
}

impl CachedBasemapSource {
    pub fn open(cache_db_path: impl AsRef<Path>, offline_map: OfflineMap, offline_mode: Arc<AtomicBool>) -> Result<Self> {
        let path = cache_db_path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            r#"
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            CREATE TABLE IF NOT EXISTS cached_tiles (
                theme TEXT NOT NULL,
                z INTEGER NOT NULL,
                x INTEGER NOT NULL,
                y INTEGER NOT NULL,
                fetched_at INTEGER NOT NULL,
                tile_data BLOB NOT NULL,
                PRIMARY KEY (theme, z, x, y)
            );
            "#,
        )?;

        let client = reqwest::blocking::Client::builder()
            .user_agent("LivabilityMapDesktop/0.1 (personal-offline-cache)")
            .timeout(Duration::from_secs(8))
            .build()?;

        Ok(Self {
            cache_conn: Mutex::new(conn),
            client,
            offline_mode,
            last_fetch: Mutex::new(Instant::now() - Duration::from_secs(1)),
            offline_map,
            fallback: ProceduralBasemapSource,
        })
    }

    fn aerial_url(coord: TileCoord) -> String {
        format!(
            "https://base.maps.vic.gov.au/service?SERVICE=WMTS&REQUEST=GetTile&VERSION=1.0.0&LAYER=AERIAL_WM_256&STYLE=default&FORMAT=image/png&TILEMATRIXSET=EPSG:3857:256&TILEMATRIX={:02}&TILEROW={}&TILECOL={}",
            coord.z, coord.y, coord.x
        )
    }

    fn cached_bytes(&self, coord: TileCoord) -> Option<Vec<u8>> {
        self.cache_conn
            .lock()
            .ok()?
            .query_row(
                "SELECT tile_data FROM cached_tiles WHERE theme = ?1 AND z = ?2 AND x = ?3 AND y = ?4",
                rusqlite::params![AERIAL_KEY, coord.z as i64, coord.x as i64, coord.y as i64],
                |row| row.get(0),
            )
            .ok()
    }

    /// Best stand-in when the real tile is unavailable: enlarge the nearest cached ancestor, and
    /// only fall back to the procedural preview when nothing nearby was ever cached.
    fn stand_in(&self, coord: TileCoord, theme: MapTheme, style: BasemapStyle) -> Option<DecodedTile> {
        for up in 1..=8u8.min(coord.z) {
            let parent = TileCoord::new(coord.z - up, coord.x >> up, coord.y >> up);
            if let Some(tile) = self
                .cached_bytes(parent)
                .and_then(|b| decode_image_bytes(parent, &b))
                .and_then(|t| enlarge_from_ancestor(&t, coord, up))
            {
                return Some(tile);
            }
        }
        self.fallback.load_tile(coord, theme, style)
    }
}

/// Crop the part of `ancestor` covering `coord` (`up` zoom levels deeper) and scale it to 256px.
fn enlarge_from_ancestor(ancestor: &DecodedTile, coord: TileCoord, up: u8) -> Option<DecodedTile> {
    let n = 1u32 << up;
    let (w, h) = (ancestor.width / n, ancestor.height / n);
    if w == 0 || h == 0 {
        return None;
    }
    let img = image::RgbaImage::from_raw(ancestor.width, ancestor.height, ancestor.rgba.clone())?;
    let crop = image::imageops::crop_imm(&img, (coord.x % n) * w, (coord.y % n) * h, w, h).to_image();
    let scaled = image::imageops::resize(&crop, 256, 256, image::imageops::FilterType::Triangle);
    Some(DecodedTile {
        coord,
        width: 256,
        height: 256,
        rgba: scaled.into_raw(),
        provisional: true,
    })
}

impl TileSource for CachedBasemapSource {
    fn name(&self) -> &str {
        if self.offline_mode.load(Ordering::Relaxed) {
            "Stored map © OpenStreetMap contributors, Vicmap"
        } else {
            "Map © OpenStreetMap contributors, Vicmap"
        }
    }

    fn load_tile(&self, coord: TileCoord, theme: MapTheme, style: BasemapStyle) -> Option<DecodedTile> {
        // 0. The map kept here: when chosen, and for photos outside Melbourne and zoomed out.
        let overview = coord.z <= CONTEXT_ZOOM || !in_region(coord);
        if (style == BasemapStyle::Offline || overview)
            && let Some(tile) = self.offline_map.tile(coord)
        {
            return Some(tile);
        }
        // Not downloaded yet. Any real tile is a stand-in until it is, so it is asked for again.
        if style == BasemapStyle::Offline {
            return self.fallback.load_tile(coord, theme, style);
        }
        // 1. Always check local SQLite tile cache first.
        if let Some(bytes) = self.cached_bytes(coord)
            && let Some(decoded) = decode_image_bytes(coord, &bytes)
        {
            return Some(decoded);
        }

        // 2. Hard Offline Mode check — zero outbound sockets when offline.
        if self.offline_mode.load(Ordering::Relaxed) || coord.z > style.max_zoom() || (overview && coord.z > CONTEXT_ZOOM) {
            return self.stand_in(coord, theme, style);
        }

        // 3. Polite interactive rate limit (~20 req/s max across viewport tiles, cached forever after).
        if let Ok(mut last) = self.last_fetch.lock() {
            let min_gap = Duration::from_millis(45);
            let elapsed = last.elapsed();
            if elapsed < min_gap {
                std::thread::sleep(min_gap - elapsed);
            }
            *last = Instant::now();
        }

        let url = Self::aerial_url(coord);
        if let Ok(resp) = self.client.get(&url).send()
            && resp.status().is_success()
            && resp.headers().get("x-blocked").is_none()
            && let Ok(bytes) = resp.bytes()
            && let Some(decoded) = decode_image_bytes(coord, &bytes)
        {
            let now_epoch = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            if let Ok(conn) = self.cache_conn.lock() {
                let _ = conn.execute(
                    "INSERT OR REPLACE INTO cached_tiles (theme, z, x, y, fetched_at, tile_data) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    rusqlite::params![
                        AERIAL_KEY,
                        coord.z as i64,
                        coord.x as i64,
                        coord.y as i64,
                        now_epoch,
                        bytes.as_ref()
                    ],
                );
            }
            return Some(decoded);
        }

        // 4. Clean offline fallback if network is unavailable.
        self.stand_in(coord, theme, style)
    }
}

/// Offline directory tile reader (`{root}/{z}/{x}/{y}.{png|webp|jpg}`).
pub struct DirTileSource {
    label: String,
    root: PathBuf,
}

impl DirTileSource {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let label = format!("TileDir ({})", root.display());
        Self { label, root }
    }
}

impl TileSource for DirTileSource {
    fn name(&self) -> &str {
        &self.label
    }

    fn load_tile(&self, coord: TileCoord, _theme: MapTheme, _style: BasemapStyle) -> Option<DecodedTile> {
        for ext in ["png", "webp", "jpg"] {
            let p = self
                .root
                .join(coord.z.to_string())
                .join(coord.x.to_string())
                .join(format!("{}.{ext}", coord.y));
            if let Ok(bytes) = std::fs::read(p) {
                return decode_image_bytes(coord, &bytes);
            }
        }
        None
    }
}

/// Zero-dependency offline procedural cartographic tile generator used as an instant fallback
/// when offline and a tile has not yet been cached.
pub struct ProceduralBasemapSource;

impl TileSource for ProceduralBasemapSource {
    fn name(&self) -> &str {
        "Offline Procedural Basemap (Melbourne Preview)"
    }

    fn load_tile(&self, coord: TileCoord, theme: MapTheme, style: BasemapStyle) -> Option<DecodedTile> {
        // Styles the renderer inverts must always hand it the light version.
        let theme = if style.inverts_in_dark() { MapTheme::Light } else { theme };
        let size = 256u32;
        let mut rgba = vec![0u8; (size * size * 4) as usize];
        // Deliberately blank apart from a faint grid: no invented roads or rivers.
        let (land, grid) = match theme {
            MapTheme::Dark => ([24u8, 28, 36, 255], [30u8, 35, 45, 255]),
            MapTheme::Light => ([241u8, 240, 236, 255], [229u8, 228, 224, 255]),
        };
        for (i, px) in rgba.chunks_exact_mut(4).enumerate() {
            let (x, y) = (i as u32 % size, i as u32 / size);
            px.copy_from_slice(if x % 128 == 0 || y % 128 == 0 { &grid } else { &land });
        }

        Some(DecodedTile {
            coord,
            width: size,
            height: size,
            rgba,
            provisional: true,
        })
    }
}

fn decode_image_bytes(coord: TileCoord, bytes: &[u8]) -> Option<DecodedTile> {
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let (width, height) = img.dimensions();
    Some(DecodedTile {
        coord,
        width,
        height,
        rgba: img.into_raw(),
        provisional: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_saved_with_removed_styles_still_open() {
        for old in ["VicMap", "OsmDetailed", "MinimalGray"] {
            let style: BasemapStyle = serde_json::from_str(&format!("\"{old}\"")).unwrap();
            assert_eq!(style, BasemapStyle::Offline);
        }
        assert_eq!(serde_json::to_string(&BasemapStyle::Offline).unwrap(), "\"Offline\"");
    }

    #[test]
    fn enlarging_an_ancestor_picks_the_matching_quadrant() {
        let mut rgba = Vec::new();
        for y in 0..256u32 {
            for x in 0..256u32 {
                let hit = x >= 128 && y < 128;
                rgba.extend_from_slice(&[if hit { 200 } else { 10 }, 0, 0, 255]);
            }
        }
        let parent = DecodedTile {
            coord: TileCoord::new(3, 1, 1),
            width: 256,
            height: 256,
            rgba,
            provisional: false,
        };
        let t = enlarge_from_ancestor(&parent, TileCoord::new(4, 3, 2), 1).unwrap();
        assert!(t.provisional);
        assert_eq!(t.rgba[(128 * 256 + 128) * 4], 200);
    }
}
