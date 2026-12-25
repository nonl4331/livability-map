use crate::geo::{BoundingBox, LatLon, TileCoord, WorldPoint, lat_lon_to_world, world_to_lat_lon};

pub const MIN_ZOOM: f64 = 2.0;
pub const MAX_ZOOM: f64 = 19.0;
pub const DEFAULT_TILE_SIZE: f64 = 256.0;

/// Inertial Web Mercator slippy-map camera.
#[derive(Debug, Clone)]
pub struct MapCamera {
    pub center: WorldPoint,
    pub zoom: f64,
    pub tile_size: f64,
    /// Panning velocity in normalized world units per second.
    pub velocity: [f64; 2],
}

impl MapCamera {
    pub fn new(center_lat_lon: LatLon, zoom: f64) -> Self {
        Self {
            center: lat_lon_to_world(center_lat_lon),
            zoom: zoom.clamp(MIN_ZOOM, MAX_ZOOM),
            tile_size: DEFAULT_TILE_SIZE,
            velocity: [0.0, 0.0],
        }
    }

    pub fn center_lat_lon(&self) -> LatLon {
        world_to_lat_lon(self.center)
    }

    pub fn jump_to(&mut self, center_lat_lon: LatLon, zoom: f64) {
        self.center = lat_lon_to_world(center_lat_lon);
        self.zoom = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        self.velocity = [0.0, 0.0];
    }

    /// Total pixel width/height of the whole Web Mercator world at the current zoom.
    pub fn world_pixels(&self) -> f64 {
        self.tile_size * 2.0f64.powf(self.zoom)
    }

    /// Approximate ground resolution in meters per screen pixel at the current center latitude.
    pub fn meters_per_pixel(&self) -> f64 {
        let lat = self.center_lat_lon().lat.to_radians();
        156_543.03392 * lat.cos().abs() / 2.0f64.powf(self.zoom)
    }

    /// Cartographic scale denominator (e.g. `30_000` for `1:30,000`) assuming ~96 DPI (~0.000264 m/px).
    pub fn scale_denominator(&self) -> u32 {
        let raw = self.meters_per_pixel() / 0.000_264_58;
        let rounded = if raw >= 10_000.0 {
            (raw / 500.0).round() * 500.0
        } else if raw >= 1_000.0 {
            (raw / 100.0).round() * 100.0
        } else {
            (raw / 50.0).round() * 50.0
        };
        (rounded as u32).max(100)
    }

    pub fn visible_bbox(&self, viewport_size: [f32; 2]) -> BoundingBox {
        let tl = self.screen_to_lat_lon([0.0, 0.0], viewport_size);
        let br = self.screen_to_lat_lon(viewport_size, viewport_size);
        BoundingBox {
            min_lat: br.lat.min(tl.lat),
            max_lat: tl.lat.max(br.lat),
            min_lon: tl.lon.min(br.lon),
            max_lon: br.lon.max(tl.lon),
        }
    }

    pub fn screen_to_world(&self, screen_px: [f32; 2], viewport_size: [f32; 2]) -> WorldPoint {
        let wp = self.world_pixels();
        let dx = (screen_px[0] as f64 - viewport_size[0] as f64 * 0.5) / wp;
        let dy = (screen_px[1] as f64 - viewport_size[1] as f64 * 0.5) / wp;
        WorldPoint::new(
            (self.center.x + dx).clamp(0.0, 1.0),
            (self.center.y + dy).clamp(0.0, 1.0),
        )
    }

    pub fn world_to_screen(&self, world: WorldPoint, viewport_size: [f32; 2]) -> [f32; 2] {
        let wp = self.world_pixels();
        let x = (world.x - self.center.x) * wp + viewport_size[0] as f64 * 0.5;
        let y = (world.y - self.center.y) * wp + viewport_size[1] as f64 * 0.5;
        [x as f32, y as f32]
    }

    pub fn screen_to_lat_lon(&self, screen_px: [f32; 2], viewport_size: [f32; 2]) -> LatLon {
        world_to_lat_lon(self.screen_to_world(screen_px, viewport_size))
    }

    pub fn lat_lon_to_screen(&self, ll: LatLon, viewport_size: [f32; 2]) -> [f32; 2] {
        self.world_to_screen(lat_lon_to_world(ll), viewport_size)
    }

    /// Pan by a screen-space pointer delta (positive dx drags map right -> moves camera left).
    pub fn pan_by_pixels(&mut self, delta_px: [f32; 2], dt_secs: f64) {
        let wp = self.world_pixels();
        let dx = -(delta_px[0] as f64) / wp;
        let dy = -(delta_px[1] as f64) / wp;
        self.center.x = (self.center.x + dx).clamp(0.0, 1.0);
        self.center.y = (self.center.y + dy).clamp(0.0, 1.0);
        if dt_secs > 1e-4 {
            let vx = dx / dt_secs;
            let vy = dy / dt_secs;
            self.velocity[0] = self.velocity[0] * 0.4 + vx * 0.6;
            self.velocity[1] = self.velocity[1] * 0.4 + vy * 0.6;
        }
    }

    /// Apply inertial decay when not actively dragging. Returns true if camera moved.
    pub fn step_inertia(&mut self, dt_secs: f64) -> bool {
        let speed_sq = self.velocity[0].powi(2) + self.velocity[1].powi(2);
        let pixel_speed = speed_sq.sqrt() * self.world_pixels();
        if pixel_speed < 4.0 {
            self.velocity = [0.0, 0.0];
            return false;
        }
        let dt = dt_secs.min(0.05);
        self.center.x = (self.center.x + self.velocity[0] * dt).clamp(0.0, 1.0);
        self.center.y = (self.center.y + self.velocity[1] * dt).clamp(0.0, 1.0);
        let damping = (-8.5 * dt).exp();
        self.velocity[0] *= damping;
        self.velocity[1] *= damping;
        true
    }

    /// Zoom smoothly while keeping the geographic point under `cursor_px` stationary.
    pub fn zoom_around_screen_point(
        &mut self,
        delta_zoom: f64,
        cursor_px: [f32; 2],
        viewport_size: [f32; 2],
    ) {
        let anchor_before = self.screen_to_world(cursor_px, viewport_size);
        let new_zoom = (self.zoom + delta_zoom).clamp(MIN_ZOOM, MAX_ZOOM);
        if (new_zoom - self.zoom).abs() < 1e-6 {
            return;
        }
        self.zoom = new_zoom;
        let wp = self.world_pixels();
        let dx = (cursor_px[0] as f64 - viewport_size[0] as f64 * 0.5) / wp;
        let dy = (cursor_px[1] as f64 - viewport_size[1] as f64 * 0.5) / wp;
        self.center.x = (anchor_before.x - dx).clamp(0.0, 1.0);
        self.center.y = (anchor_before.y - dy).clamp(0.0, 1.0);
        self.velocity = [0.0, 0.0];
    }

    /// Integer tile zoom level accounting for HiDPI display scale (`pixels_per_point`),
    /// using `ceil` so crisp high-resolution tiles are slightly downsampled rather than upscaled/blurry.
    pub fn tile_zoom_for_dpi(&self, pixels_per_point: f32, max_tile_zoom: u8) -> u8 {
        // `ceil` keeps every tile between 50% and 100% of native size: never upscaled (blurry),
        // never shrunk so far that basemap street names become unreadable.
        let dpi_boost = (pixels_per_point.max(1.0) as f64).log2().clamp(0.0, 1.0);
        (self.zoom + dpi_boost)
            .ceil()
            .clamp(0.0, max_tile_zoom as f64) as u8
    }

    /// Integer tile zoom level matching the current fractional zoom (1x default).
    pub fn tile_zoom(&self) -> u8 {
        self.tile_zoom_for_dpi(1.0, 19)
    }

    /// Enumerate all visible tiles covering `viewport_size` at the given HiDPI scale.
    pub fn visible_tiles_for_dpi(
        &self,
        viewport_size: [f32; 2],
        pixels_per_point: f32,
        max_tile_zoom: u8,
    ) -> Vec<TileCoord> {
        let mut z = self.tile_zoom_for_dpi(pixels_per_point, max_tile_zoom);
        loop {
            let n = (1u32 << z) as i64;
            let top_left = self.screen_to_world([0.0, 0.0], viewport_size);
            let bottom_right = self.screen_to_world(viewport_size, viewport_size);

            let min_x = ((top_left.x * n as f64).floor() as i64).clamp(0, n - 1);
            let max_x = ((bottom_right.x * n as f64).floor() as i64).clamp(0, n - 1);
            let min_y = ((top_left.y * n as f64).floor() as i64).clamp(0, n - 1);
            let max_y = ((bottom_right.y * n as f64).floor() as i64).clamp(0, n - 1);

            let count = ((max_x - min_x + 1) * (max_y - min_y + 1)) as usize;
            // Safety cap for huge viewports so we never stall on hundreds of tiles.
            // 200 covers a 1920px-wide map at the crisp zoom; a lower cap silently blurred large windows.
            if count <= 200 || z <= 1 {
                let mut tiles = Vec::with_capacity(count);
                for y in min_y..=max_y {
                    for x in min_x..=max_x {
                        tiles.push(TileCoord::new(z, x as u32, y as u32));
                    }
                }
                return tiles;
            }
            z -= 1;
        }
    }

    /// Enumerate all visible tiles at `self.tile_zoom()` covering `viewport_size`.
    pub fn visible_tiles(&self, viewport_size: [f32; 2]) -> Vec<TileCoord> {
        self.visible_tiles_for_dpi(viewport_size, 1.0, 19)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geo::MELBOURNE_CENTER;

    #[test]
    fn zoom_around_cursor_keeps_anchor_fixed() {
        let mut cam = MapCamera::new(MELBOURNE_CENTER, 11.5);
        let viewport = [1280.0, 800.0];
        let cursor = [420.0, 290.0];
        let before = cam.screen_to_world(cursor, viewport);
        cam.zoom_around_screen_point(1.25, cursor, viewport);
        let after = cam.screen_to_world(cursor, viewport);
        assert!((before.x - after.x).abs() < 1e-9);
        assert!((before.y - after.y).abs() < 1e-9);
    }

    #[test]
    fn visible_tiles_non_empty() {
        let cam = MapCamera::new(MELBOURNE_CENTER, 11.5);
        let tiles = cam.visible_tiles([1280.0, 800.0]);
        assert!(!tiles.is_empty());
        assert!(tiles.len() <= 64);
    }
}
