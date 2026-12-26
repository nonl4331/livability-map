//! Values that optional modules add to suburbs and buildings.
//!
//! The engine knows nothing about any particular metric. A module describes each of its metrics
//! with a [`MetricSpec`] and stores one number per suburb and per building; scoring, the Inspector
//! and the map then treat them all alike. A metric that is switched off, deleted from the code or
//! not yet downloaded simply has no column here, and every factor that wanted it is skipped.

use crate::buildings::BuildingLayer;
use crate::freshness::FreshnessStatus;
use crate::geo::LatLon;
use crate::scoring::{FactorConfig, FactorMetric, LimitScale, ResponseCurve, SpatialScale};
use crate::storage::{load_compressed_blob, save_compressed_blob};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::fmt;

/// Short name of a metric, stored inline so that [`FactorMetric`] stays cheap to copy.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct MetricId([u8; 24]);

impl MetricId {
    /// Longer names are cut; the registry test in the modules crate rejects them.
    pub fn new(name: &str) -> Self {
        let mut bytes = [0; 24];
        let n = name.len().min(24);
        bytes[..n].copy_from_slice(&name.as_bytes()[..n]);
        Self(bytes)
    }

    pub fn as_str(&self) -> &str {
        let n = self.0.iter().position(|&b| b == 0).unwrap_or(24);
        std::str::from_utf8(&self.0[..n]).unwrap_or("")
    }
}

impl fmt::Debug for MetricId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for MetricId {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for MetricId {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Self::new(&String::deserialize(d)?))
    }
}

/// The independent themes a balanced score should cover. Factors in the same pillar overlap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Pillar {
    Mobility,
    Housing,
    DailyLife,
    Environment,
    Safety,
    Senses,
}

impl Pillar {
    pub const ALL: [Self; 6] =
        [Self::Mobility, Self::Housing, Self::DailyLife, Self::Environment, Self::Safety, Self::Senses];

    pub fn label(self) -> &'static str {
        match self {
            Self::Mobility => "Getting Around",
            Self::Housing => "Housing & Cost",
            Self::DailyLife => "Daily Life",
            Self::Environment => "Green & Climate",
            Self::Safety => "Safety & Hazards",
            Self::Senses => "Quiet & Views",
        }
    }
}

/// What a metric does beyond being an extra factor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Offered as an additional factor.
    Extra,
    /// Real data for a factor that otherwise shows built-in estimates.
    Supplies(FactorMetric),
    /// Share of the place inside a flood overlay, in place of the built-in outlines.
    Flood,
}

/// A suggested dealbreaker.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LimitHint {
    pub start: f32,
    /// True for "no more than", false for "at least".
    pub is_max: bool,
}

/// Everything the app needs to know about one metric.
#[derive(Debug)]
pub struct MetricSpec {
    pub id: &'static str,
    pub name: &'static str,
    /// See [`format_value`].
    pub unit: &'static str,
    pub pillar: Pillar,
    pub role: Role,
    pub curve: ResponseCurve,
    /// Weight when switched on, next to the built-in factors' 0.08 to 0.18.
    pub weight: f32,
    pub limit: Option<LimitHint>,
    /// One or two sentences: what it measures and what it leaves out.
    pub about: &'static str,
    /// Who published the data.
    pub source: &'static str,
    /// The value in everyday words.
    pub plain: fn(f32) -> String,
}

impl MetricSpec {
    /// What limits on this metric are set in.
    pub fn scale(&self) -> LimitScale {
        LimitScale { unit: self.unit.into(), curve: self.curve }
    }

    pub fn metric(&self) -> FactorMetric {
        match self.role {
            Role::Supplies(m) => m,
            _ => FactorMetric::Extra(MetricId::new(self.id)),
        }
    }

    /// A new factor for this metric, switched off.
    pub fn factor(&self) -> FactorConfig {
        FactorConfig {
            id: self.id.into(),
            metric: self.metric(),
            dataset_id: dataset_id(self.id),
            name: self.name.into(),
            category: self.pillar.label().into(),
            unit: self.unit.into(),
            native_scale: SpatialScale::Dynamic,
            weight: self.weight,
            enabled: false,
            curve: self.curve,
            hard_min: None,
            hard_max: None,
            limit_scale: None,
            freshness: FreshnessStatus::Fresh,
        }
    }

    pub fn show(&self, value: f32) -> String {
        format_value(self.unit, value)
    }

    /// 0 to 1, higher is better.
    pub fn utility(&self, value: f32) -> f32 {
        self.curve.evaluate(value)
    }
}

/// Key of a metric's row in `dataset_freshness`.
pub fn dataset_id(metric: &str) -> String {
    format!("module_{metric}")
}

pub fn format_value(unit: &str, v: f32) -> String {
    match unit {
        "$/wk" => format!("${v:.0}/wk"),
        "/100k" => format!("{v:.0}/100k"),
        "%" => format!("{v:.0}%"),
        "of 10" => format!("{v:.1} of 10"),
        "zone" if v <= 0.005 => "Clear".into(),
        "zone" if v >= 0.995 => "In zone".into(),
        "zone" => format!("{:.0}% in zone", v * 100.0),
        "% grade" => format!("{v:.1}% grade"),
        "/yr" => format!("{v:.1}/yr"),
        "AI" => format!("{v:.1} AI"),
        "pctile" => format!("top {:.0}%", (100.0 - v).max(1.0)),
        "" => format!("{v:.0}"),
        _ => format!("{v:.0} {unit}"),
    }
}

/// One metric's numbers. `NaN` marks a place without a value.
#[derive(Debug, Clone)]
pub struct MetricColumn {
    pub spec: &'static MetricSpec,
    /// Date or edition of the data, such as `Jun 2026`.
    pub vintage: String,
    pub suburbs: Vec<f32>,
    /// What to know about single suburbs' values, such as whose they really are.
    pub remarks: Vec<(u32, String)>,
    /// Empty when the data only exists per suburb.
    pub buildings: Vec<f32>,
}

impl MetricColumn {
    pub fn at_suburb(&self, i: usize) -> Option<f32> {
        self.suburbs.get(i).copied().filter(|v| v.is_finite())
    }

    pub fn at_building(&self, i: usize) -> Option<f32> {
        self.buildings.get(i).copied().filter(|v| v.is_finite())
    }

    /// A building's value: its own or, for data that only exists per suburb, its suburb's. A gap in
    /// data about buildings stays a gap.
    pub fn at_home(&self, i: usize, suburb: Option<usize>) -> Option<f32> {
        if self.buildings.is_empty() { self.at_suburb(suburb?) } else { self.at_building(i) }
    }

    /// The source, with any remark about this suburb's value.
    pub fn provenance_in(&self, suburb: Option<usize>) -> String {
        self.remark(suburb).map_or(self.provenance(), |r| format!("{r} · {}", self.provenance()))
    }

    /// What to know about this suburb's value.
    pub fn remark(&self, suburb: Option<usize>) -> Option<String> {
        let list: Vec<&str> =
            self.remarks.iter().filter(|r| Some(r.0 as usize) == suburb).map(|r| r.1.as_str()).collect();
        (!list.is_empty()).then(|| list.join(", "))
    }

    pub fn provenance(&self) -> String {
        if self.vintage.is_empty() { self.spec.source.into() } else { format!("{}, {}", self.spec.source, self.vintage) }
    }
}

const BLOB_VERSION: u32 = 2;

fn blob_key(id: &str) -> String {
    format!("metric/{id}")
}

/// Changes whenever the buildings or their order do, so that stale columns are never misread.
pub fn layout_stamp(buildings: &BuildingLayer, suburbs: usize) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64 ^ suburbs as u64;
    for b in &buildings.buildings {
        for bits in [b.centroid.lat.to_bits(), b.centroid.lon.to_bits()] {
            h = (h ^ bits).wrapping_mul(0x0100_0000_01b3).rotate_left(23);
        }
    }
    h
}

/// One area on the map: its edge and the edges of any holes or further parts.
pub type Outline = Vec<Vec<LatLon>>;

/// Keep areas a module wants drawn on the map.
pub fn save_shapes(conn: &Connection, id: &str, shapes: &[Outline]) -> Result<()> {
    let mut raw = Vec::new();
    for (i, ring) in shapes.iter().enumerate().flat_map(|(i, area)| area.iter().map(move |r| (i, r))) {
        raw.extend((i as u32).to_le_bytes());
        raw.extend((ring.len() as u32).to_le_bytes());
        for p in ring {
            raw.extend(((p.lat * 1e6).round() as i32).to_le_bytes());
            raw.extend(((p.lon * 1e6).round() as i32).to_le_bytes());
        }
    }
    save_compressed_blob(conn, &format!("shapes/{id}"), BLOB_VERSION, &raw)
}

/// Empty if there are none.
pub fn load_shapes(conn: &Connection, id: &str) -> Result<Vec<Outline>> {
    let raw = load_compressed_blob(conn, &format!("shapes/{id}"))?.unwrap_or_default();
    ensure!(raw.len() % 4 == 0, "outlines are damaged");
    let mut words = raw.chunks_exact(4).map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let mut out: Vec<Outline> = Vec::new();
    let mut last = -1;
    while let Some(area) = words.next() {
        let n = words.next().unwrap_or(0);
        let mut ring = Vec::new();
        for _ in 0..n {
            let (Some(lat), Some(lon)) = (words.next(), words.next()) else { anyhow::bail!("outlines are cut short") };
            ring.push(LatLon::new(f64::from(lat) / 1e6, f64::from(lon) / 1e6));
        }
        if area != last {
            out.push(Outline::new());
            last = area;
        }
        out.last_mut().expect("pushed above").push(ring);
    }
    Ok(out)
}

#[derive(Debug, Clone, Default)]
pub struct MetricStore {
    /// Shared, because each holds a number for every building.
    columns: Vec<Arc<MetricColumn>>,
}

impl MetricStore {
    pub fn new(columns: Vec<MetricColumn>) -> Self {
        Self { columns: columns.into_iter().map(Arc::new).collect() }
    }

    /// This store with some columns added or replaced.
    pub fn with(&self, new: Vec<MetricColumn>) -> Self {
        let kept = self.columns.iter().filter(|c| !new.iter().any(|n| n.spec.id == c.spec.id)).cloned();
        let mut columns: Vec<_> = kept.collect();
        columns.extend(new.into_iter().map(Arc::new));
        Self { columns }
    }

    pub fn columns(&self) -> &[Arc<MetricColumn>] {
        &self.columns
    }

    pub fn get(&self, id: &str) -> Option<&MetricColumn> {
        self.columns.iter().find(|c| c.spec.id == id).map(|c| &**c)
    }

    /// The column that feeds a factor, whether an extra one or a built-in one with real data.
    pub fn for_factor(&self, metric: FactorMetric) -> Option<&MetricColumn> {
        self.columns.iter().find(|c| match c.spec.role {
            Role::Supplies(m) => m == metric,
            Role::Extra => matches!(metric, FactorMetric::Extra(id) if id.as_str() == c.spec.id),
            Role::Flood => matches!(metric, FactorMetric::Extra(id) if id.as_str() == c.spec.id),
        }).map(|c| &**c)
    }

    pub fn flood(&self) -> Option<&MetricColumn> {
        self.columns.iter().find(|c| c.spec.role == Role::Flood).map(|c| &**c)
    }

    /// Without the metrics of switched-off modules.
    pub fn without(&self, off: &BTreeSet<&str>) -> Self {
        Self { columns: self.columns.iter().filter(|c| !off.contains(c.spec.id)).cloned().collect() }
    }

    pub fn save_column(conn: &Connection, column: &MetricColumn, stamp: u64) -> Result<()> {
        // The remarks travel in front of the vintage, each part ended by a zero byte.
        let mut text = serde_json::to_vec(&column.remarks)?;
        text.push(0);
        text.extend(column.vintage.as_bytes());
        let mut raw = stamp.to_le_bytes().to_vec();
        for n in [text.len(), column.suburbs.len(), column.buildings.len()] {
            raw.extend((n as u64).to_le_bytes());
        }
        raw.extend(text);
        for v in column.suburbs.iter().chain(&column.buildings) {
            raw.extend(v.to_le_bytes());
        }
        save_compressed_blob(conn, &blob_key(column.spec.id), BLOB_VERSION, &raw)
    }

    pub fn delete_column(conn: &Connection, id: &str) -> Result<()> {
        conn.execute(
            "DELETE FROM binary_blobs WHERE blob_key IN (?1, ?2)",
            [blob_key(id), format!("shapes/{id}")],
        )?;
        conn.execute("DELETE FROM dataset_freshness WHERE dataset_id = ?1", [dataset_id(id)])?;
        Ok(())
    }

    /// Drop everything stored for metrics that no longer exist in the code.
    pub fn prune(conn: &Connection, known: &[&str]) -> Result<usize> {
        let mut stmt = conn.prepare("SELECT blob_key FROM binary_blobs WHERE blob_key LIKE 'metric/%'")?;
        let keys: Vec<String> = stmt.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        let gone: Vec<&str> =
            keys.iter().filter_map(|k| k.strip_prefix("metric/")).filter(|k| !known.contains(k)).collect();
        for id in &gone {
            Self::delete_column(conn, id)?;
        }
        Ok(gone.len())
    }

    /// Read the columns of `specs`. Missing, damaged or outdated ones are left out.
    pub fn load(
        conn: &Connection,
        specs: impl IntoIterator<Item = &'static MetricSpec>,
        buildings: &BuildingLayer,
        suburbs: usize,
    ) -> Self {
        let stamp = layout_stamp(buildings, suburbs);
        let read = |spec: &'static MetricSpec| -> Result<Option<MetricColumn>> {
            let Some(raw) = load_compressed_blob(conn, &blob_key(spec.id))? else { return Ok(None) };
            let word = |i: usize| -> Result<u64> {
                ensure!(raw.len() >= (i + 1) * 8, "cut short");
                Ok(u64::from_le_bytes(raw[i * 8..(i + 1) * 8].try_into()?))
            };
            if word(0)? != stamp {
                return Ok(None);
            }
            let [text, n, m] = [word(1)?, word(2)?, word(3)?].map(|v| v as usize);
            let body = &raw[32..];
            ensure!(
                n == suburbs && (m == 0 || m == buildings.len()) && body.len() == text + (n + m) * 4,
                "wrong length"
            );
            let (remarks, vintage) = std::str::from_utf8(&body[..text])?.split_once('\0').context("no remarks")?;
            let (remarks, vintage) = (serde_json::from_str(remarks)?, vintage.to_owned());
            let mut values = body[text..].chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]));
            let first: Vec<f32> = values.by_ref().take(n).collect();
            Ok(Some(MetricColumn { spec, vintage, suburbs: first, remarks, buildings: values.collect() }))
        };
        Self { columns: specs.into_iter().filter_map(|s| read(s).ok().flatten()).map(Arc::new).collect() }
    }

    /// Note when a column's data was fetched, for Data Manager.
    pub fn record_freshness(conn: &Connection, column: &MetricColumn, fetched_at: i64) -> Result<()> {
        let known = column.suburbs.iter().chain(&column.buildings).filter(|v| v.is_finite()).count();
        conn.execute(
            "INSERT OR REPLACE INTO dataset_freshness (dataset_id, name, fetched_at, record_count) VALUES (?1, ?2, ?3, ?4)",
            params![dataset_id(column.spec.id), column.spec.name, fetched_at, known as i64],
        )?;
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::buildings::generate_melbourne_baseline_buildings;
    use crate::routing::TransitNetwork;
    use crate::storage::init_region_db;
    use crate::suburbs::build_melbourne_suburbs;

    pub static VIEW: MetricSpec = MetricSpec {
        id: "test_view",
        name: "Test View",
        unit: "%",
        pillar: Pillar::Senses,
        role: Role::Extra,
        curve: ResponseCurve::LinearClamped { min: 0.0, max: 100.0, invert: false },
        weight: 0.2,
        limit: None,
        about: "",
        source: "Tests",
        plain: |v| format!("{v}"),
    };

    pub static RENT: MetricSpec = MetricSpec {
        id: "test_rent",
        name: "Test Rent",
        unit: "$/wk",
        role: Role::Supplies(FactorMetric::MedianRent2Br),
        curve: ResponseCurve::LinearClamped { min: 400.0, max: 800.0, invert: true },
        ..VIEW_BASE
    };

    pub const VIEW_BASE: MetricSpec = MetricSpec {
        id: "",
        name: "",
        unit: "",
        pillar: Pillar::Senses,
        role: Role::Extra,
        curve: ResponseCurve::LinearClamped { min: 0.0, max: 1.0, invert: false },
        weight: 0.2,
        limit: None,
        about: "",
        source: "Tests",
        plain: |v| format!("{v}"),
    };

    #[test]
    fn columns_survive_storage_and_are_ignored_once_buildings_change() {
        let dir = std::env::temp_dir().join(format!("livability_metrics_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let conn = init_region_db(&dir.join("m.db")).unwrap();
        let suburbs = build_melbourne_suburbs();
        let mut blds = generate_melbourne_baseline_buildings(&suburbs, &TransitNetwork::build_melbourne_default());
        let mut values: Vec<f32> = (0..blds.len()).map(|i| i as f32).collect();
        values[3] = f32::NAN;
        let col = MetricColumn {
            spec: &VIEW,
            vintage: "Jun 2026".into(),
            remarks: Vec::new(),
            suburbs: vec![5.0; suburbs.len()],
            buildings: values,
        };
        MetricStore::save_column(&conn, &col, layout_stamp(&blds, suburbs.len())).unwrap();
        MetricStore::record_freshness(&conn, &col, 7).unwrap();

        let store = MetricStore::load(&conn, [&VIEW, &RENT], &blds, suburbs.len());
        assert_eq!(store.columns().len(), 1, "a metric without data is left out");
        let got = store.get("test_view").unwrap();
        assert_eq!((got.at_building(2), got.at_building(3), got.at_suburb(0)), (Some(2.0), None, Some(5.0)));
        assert_eq!(got.provenance(), "Tests, Jun 2026");
        assert!(store.without(&BTreeSet::from(["test_view"])).columns().is_empty());

        blds.buildings.swap(0, 1);
        assert!(MetricStore::load(&conn, [&VIEW], &blds, suburbs.len()).columns().is_empty());
        blds.buildings.swap(0, 1);
        assert_eq!(MetricStore::prune(&conn, &["other"]).unwrap(), 1);
        assert!(MetricStore::load(&conn, [&VIEW], &blds, suburbs.len()).columns().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn outlines_survive_storage() {
        let dir = std::env::temp_dir().join(format!("livability_shapes_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let conn = init_region_db(&dir.join("m.db")).unwrap();
        assert!(load_shapes(&conn, "x").unwrap().is_empty());
        let ring = |n: usize| vec![LatLon::new(-37.123456, 144.654321); n];
        let shapes = vec![vec![ring(2), ring(3)], vec![ring(4)]];
        save_shapes(&conn, "x", &shapes).unwrap();
        assert_eq!(load_shapes(&conn, "x").unwrap(), shapes);
        save_compressed_blob(&conn, "shapes/x", 1, &[0, 0, 0, 0, 9, 0, 0, 0]).unwrap();
        assert!(load_shapes(&conn, "x").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn damaged_columns_are_skipped() {
        let dir = std::env::temp_dir().join(format!("livability_metrics_bad_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let conn = init_region_db(&dir.join("m.db")).unwrap();
        for raw in [&b""[..], &[0; 20], &[0xFF; 64]] {
            save_compressed_blob(&conn, "metric/test_view", 1, raw).unwrap();
            assert!(MetricStore::load(&conn, [&VIEW], &BuildingLayer::new(Vec::new()), 0).columns().is_empty());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ids_are_stored_by_name() {
        let id = FactorMetric::Extra(MetricId::new("ptal"));
        let json = serde_json::to_string(&id).unwrap();
        assert_eq!(json, r#"{"Extra":"ptal"}"#);
        assert_eq!(serde_json::from_str::<FactorMetric>(&json).unwrap(), id);
    }
}
