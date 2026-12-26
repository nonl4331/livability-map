//! Flood and bushfire overlays from the planning scheme.

use crate::sources::areas::Areas;
use crate::{Module, Values, inputs::Inputs};
use anyhow::Result;
use livability_engine::metrics::{MetricSpec, Pillar, Role};
use livability_engine::scoring::ResponseCurve;

const PLANNING: &str = "https://plan-gis.mapshare.vic.gov.au/arcgis/rest/services/Planning/Vicplan_PlanningSchemeOverlays/MapServer";
const SOURCE: &str = "Victorian planning scheme";
const CLEAR_OR_NOT: ResponseCurve = ResponseCurve::LinearClamped { min: 0.0, max: 1.0, invert: true };

pub static MODULE: Module = Module {
    id: "hazards",
    name: "Flood and bushfire zones",
    about: "The official overlays, replacing the hand-drawn flood outlines.",
    metrics: &[
        MetricSpec {
            id: "flood_zone",
            name: "Flood Overlay",
            unit: "zone",
            pillar: Pillar::Safety,
            role: Role::Flood,
            curve: CLEAR_OR_NOT,
            weight: 0.08,
            limit: None,
            about: "Inside a Floodway, Land Subject to Inundation or Special Building Overlay. The last covers streets that flood when drains are full. Being outside does not mean that water never comes.",
            source: SOURCE,
            plain: |v| if v > 0.5 { "inside a flood overlay: check insurance".into() } else { "outside the flood overlays".into() },
        },
        MetricSpec {
            id: "bushfire_zone",
            name: "Bushfire Overlay",
            unit: "zone",
            pillar: Pillar::Safety,
            role: Role::Extra,
            curve: CLEAR_OR_NOT,
            weight: 0.06,
            limit: None,
            about: "Inside the Bushfire Management Overlay, where new buildings need special protection.",
            source: SOURCE,
            plain: |v| if v > 0.5 { "inside the bushfire overlay".into() } else { "outside the bushfire overlay".into() },
        },
    ],
    compute,
};

fn compute(inputs: &Inputs) -> Result<Vec<Values>> {
    let layers = |ids: &[u32]| -> Result<Vec<Areas>> {
        ids.iter().map(|id| Areas::from_service(inputs, &format!("{PLANNING}/{id}"), "ZONE_CODE", 180)).collect()
    };
    let (flood, fire) = (layers(&[14, 15, 16])?, layers(&[19])?);
    let outlines = flood.iter().flat_map(|a| &a.list).map(|a| a.rings.clone());
    inputs.draw("flood_zone", outlines.collect());
    let inside = |areas: &[Areas], p| f32::from(u8::from(areas.iter().any(|a| a.at(p).next().is_some())));
    Ok(vec![
        inputs.measure_mean("flood_zone", "current", |s| inside(&flood, s.at)),
        inputs.measure_mean("bushfire_zone", "current", |s| inside(&fire, s.at)),
    ])
}
