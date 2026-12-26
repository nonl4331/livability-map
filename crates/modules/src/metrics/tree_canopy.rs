//! Shade: tree crowns measured from aerial imagery.

use crate::{Module, Values, inputs::Inputs};
use anyhow::{Context, Result};
use livability_engine::geo::{LatLon, polygon_area_sqm};
use livability_engine::metrics::{LimitHint, MetricSpec, Pillar, Role};
use livability_engine::scoring::{FactorMetric, ResponseCurve};
use serde_json::{Value, json};

const LAYER: &str = "https://services-ap1.arcgis.com/P744lA0wf4LlBZ84/ArcGIS/rest/services/Vicmap_Vegetation_Tree_Urban/FeatureServer/0";

pub static MODULE: Module = Module {
    id: "tree_canopy",
    name: "Greenery",
    about: "Share of each suburb under trees, from the state's map of single trees, replacing the built-in guesses.",
    metrics: &[MetricSpec {
        id: "tree_canopy",
        name: "Greenery",
        unit: "%",
        pillar: Pillar::Environment,
        role: Role::Supplies(FactorMetric::TreeCanopy),
        curve: ResponseCurve::LinearClamped { min: 3.0, max: 25.0, invert: false },
        weight: 0.10,
        limit: Some(LimitHint { start: 10.0, is_max: false }),
        about: "Measured as tree cover: ground under tree crowns across the whole suburb, parks and private gardens included, from 2019 imagery. A single street can be far leafier or barer.",
        source: "Vicmap Vegetation",
        plain: |v| format!("trees shade about {v:.0}% of the suburb"),
    }],
    compute,
};

/// Crowns overlap, so their summed area overstates the ground they cover. For trees placed at
/// random this is the expected share.
fn covered_pct(sum_radius_sq: f64, area_sqm: f64) -> f32 {
    (100.0 * (1.0 - (-std::f64::consts::PI * sum_radius_sq / area_sqm.max(1.0)).exp())) as f32
}

/// At most about `count` corners, enough for a total over a whole suburb.
fn thinned(ring: &[LatLon], count: usize) -> Vec<LatLon> {
    ring.iter().copied().step_by(ring.len().div_ceil(count).max(1)).collect()
}

fn compute(inputs: &Inputs) -> Result<Vec<Values>> {
    let suburb = |id: &str, polygon: &[LatLon]| -> Result<f32> {
        let ring = thinned(polygon, 90);
        let corners: Vec<Value> = ring.iter().chain(ring.first()).map(|p| json!([round(p.lon), round(p.lat)])).collect();
        let body = format!(
            "where=1%3D1&f=json&geometryType=esriGeometryPolygon&inSR=4326&geometry={}&outStatistics={}",
            escape(&json!({"rings": [corners], "spatialReference": {"wkid": 4326}}).to_string()),
            escape(r#"[{"statisticType":"sum","onStatisticField":"canopy_radius_m*canopy_radius_m","outStatisticFieldName":"r2"}]"#),
        );
        let resp = inputs.post(&format!("{LAYER}/query?area={id}"), &body, 720, "\"features\"")?;
        let json: Value = serde_json::from_slice(&resp.bytes)?;
        let attributes = &json["features"][0]["attributes"];
        // No trees at all comes back as null.
        let sum = attributes.get("r2").with_context(|| format!("no total in the answer: {}", json["error"]["message"]))?;
        Ok(covered_pct(sum.as_f64().unwrap_or(0.0), f64::from(polygon_area_sqm(&ring).abs())))
    };
    let mut suburbs = Vec::with_capacity(inputs.suburbs.len());
    let mut failed = 0;
    for s in &inputs.suburbs.suburbs {
        suburbs.push(suburb(&s.id, &s.polygon).or_else(|e| {
            failed += 1;
            // Give up early when offline or refused, rather than asking hundreds of times.
            if failed > 5 { Err(e) } else { Ok(f32::NAN) }
        })?);
    }
    Ok(vec![Values { id: "tree_canopy", vintage: "2019 imagery".into(), suburbs, buildings: Vec::new(), remarks: Vec::new() }])
}

fn round(v: f64) -> f64 {
    (v * 1e5).round() / 1e5
}

fn escape(s: &str) -> String {
    s.bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-_.".contains(&b) { char::from(b).to_string() } else { format!("%{b:02X}") })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_crowns_never_cover_more_than_everything() {
        assert_eq!(covered_pct(0.0, 1e6), 0.0);
        let sparse = covered_pct(1e6 * 0.05 / std::f64::consts::PI, 1e6);
        assert!((4.8..5.0).contains(&sparse), "{sparse}");
        assert!(covered_pct(1e7, 1e6) <= 100.0);
    }

    #[test]
    fn request_text_is_escaped() {
        assert_eq!(escape("[1.5, a]"), "%5B1.5%2C%20a%5D");
    }
}
