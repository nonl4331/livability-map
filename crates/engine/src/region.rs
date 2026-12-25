use crate::freshness::FreshnessPolicy;
use crate::geo::{BoundingBox, LatLon};
use anyhow::Result;
use serde::{Deserialize, Serialize};

pub const MELBOURNE_MANIFEST_TOML: &str =
    include_str!("../../../regions/melbourne/manifest.toml");

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegionManifest {
    pub region: RegionInfo,
    pub bounds: RegionBounds,
    pub landmarks: Vec<LandmarkDef>,
    pub datasets: Vec<DatasetPolicyDef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegionInfo {
    pub id: String,
    pub name: String,
    pub country: String,
    pub state: String,
    pub schema_version: u32,
    pub h3_resolution: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegionBounds {
    pub min_lat: f64,
    pub max_lat: f64,
    pub min_lon: f64,
    pub max_lon: f64,
    pub default_center_lat: f64,
    pub default_center_lon: f64,
    pub default_zoom: f64,
}

impl RegionBounds {
    pub fn bbox(&self) -> BoundingBox {
        BoundingBox {
            min_lat: self.min_lat,
            max_lat: self.max_lat,
            min_lon: self.min_lon,
            max_lon: self.max_lon,
        }
    }

    pub fn default_center(&self) -> LatLon {
        LatLon::new(self.default_center_lat, self.default_center_lon)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LandmarkDef {
    pub id: String,
    pub name: String,
    pub category: String,
    pub lat: f64,
    pub lon: f64,
}

impl LandmarkDef {
    pub fn coord(&self) -> LatLon {
        LatLon::new(self.lat, self.lon)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatasetPolicyDef {
    pub id: String,
    pub name: String,
    pub fresh_days: u32,
    pub aging_days: u32,
    pub stale_days: u32,
    pub probe_method: String,
}

impl DatasetPolicyDef {
    pub fn policy(&self) -> FreshnessPolicy {
        FreshnessPolicy {
            fresh_days: self.fresh_days,
            aging_days: self.aging_days,
            stale_days: self.stale_days,
        }
    }
}

impl RegionManifest {
    pub fn melbourne_default() -> Result<Self> {
        Ok(toml::from_str(MELBOURNE_MANIFEST_TOML)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn melbourne_manifest_parses() {
        let m = RegionManifest::melbourne_default().expect("manifest should parse");
        assert_eq!(m.region.id, "melbourne");
        assert_eq!(m.region.h3_resolution, 9);
        assert!(m.landmarks.len() >= 5);
        assert!(m.datasets.len() >= 6);
    }
}
