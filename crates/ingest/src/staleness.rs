use anyhow::Result;
use chrono::{NaiveDate, Utc};
use livability_engine::freshness::{
    DatasetFreshnessRecord, ESTIMATED_DATASETS, FreshnessPolicy, FreshnessStatus, evaluate_freshness,
};
use livability_engine::region::RegionManifest;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Deterministic post-ingest sanity gate.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct SanityGateConfig {
    pub min_row_ratio_vs_prev: f64,
    pub min_non_null_rate: f64,
}

impl Default for SanityGateConfig {
    fn default() -> Self {
        Self {
            min_row_ratio_vs_prev: 0.85,
            min_non_null_rate: 0.90,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SanityGateOutcome {
    Passed,
    Quarantined { reason: String },
}

pub fn evaluate_sanity_gate(
    cfg: SanityGateConfig,
    prev_rows: Option<u64>,
    new_rows: u64,
    required_columns_present: bool,
    non_null_rate: f64,
    missing_sectors: usize,
) -> SanityGateOutcome {
    if !required_columns_present {
        return SanityGateOutcome::Quarantined {
            reason: "missing required schema columns".into(),
        };
    }
    if new_rows == 0 {
        return SanityGateOutcome::Quarantined {
            reason: "dataset returned 0 rows".into(),
        };
    }
    if non_null_rate < cfg.min_non_null_rate {
        return SanityGateOutcome::Quarantined {
            reason: format!("non-null rate {:.1}% below threshold", non_null_rate * 100.0),
        };
    }
    if missing_sectors > 0 {
        return SanityGateOutcome::Quarantined {
            reason: format!("{missing_sectors} previously populated sectors became empty"),
        };
    }
    if let Some(prev) = prev_rows
        && prev > 0
        && (new_rows as f64) < (prev as f64 * cfg.min_row_ratio_vs_prev)
    {
        return SanityGateOutcome::Quarantined {
            reason: format!("row count dropped from {prev} to {new_rows}"),
        };
    }
    SanityGateOutcome::Passed
}

/// Parse GTFS `feed_info.txt` (`feed_end_date` in `YYYYMMDD`) into a Unix epoch timestamp.
pub fn parse_gtfs_feed_end_date(feed_info_csv: &str) -> Option<i64> {
    let mut lines = feed_info_csv.lines();
    let header = lines.next()?;
    let col_idx = header
        .split(',')
        .map(|s| s.trim().trim_matches('"'))
        .position(|h| h == "feed_end_date")?;
    let row = lines.next()?;
    let date_str = row.split(',').nth(col_idx)?.trim().trim_matches('"');
    let date = NaiveDate::parse_from_str(date_str, "%Y%m%d").ok()?;
    let dt = date.and_hms_opt(23, 59, 59)?;
    Some(dt.and_utc().timestamp())
}

/// Upsert a dataset freshness row into `melbourne.db::dataset_freshness`.
#[allow(clippy::too_many_arguments)]
pub fn upsert_dataset_freshness(
    conn: &Connection,
    dataset_id: &str,
    name: &str,
    fetched_at: i64,
    embedded_expiry: Option<i64>,
    upstream_modified: Option<i64>,
    record_count: u64,
    degraded_reason: Option<&str>,
    payload_sha256: Option<&str>,
) -> Result<()> {
    conn.execute(
        r#"
        INSERT OR REPLACE INTO dataset_freshness (
            dataset_id, name, fetched_at, embedded_expiry, upstream_modified,
            record_count, degraded_reason, payload_sha256
        ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
        "#,
        params![
            dataset_id,
            name,
            fetched_at,
            embedded_expiry,
            upstream_modified,
            record_count as i64,
            degraded_reason,
            payload_sha256,
        ],
    )?;
    Ok(())
}

/// Quarantine a failed ingest without overwriting last-known-good geometry/scores:
/// records `degraded_reason` on `dataset_freshness` so the UI immediately flags the dataset.
pub fn mark_dataset_degraded(conn: &Connection, dataset_id: &str, reason: &str) -> Result<()> {
    conn.execute(
        "UPDATE dataset_freshness SET degraded_reason = ?1 WHERE dataset_id = ?2",
        params![reason, dataset_id],
    )?;
    Ok(())
}

/// Read all dataset freshness records from `melbourne.db` and evaluate canonical `FreshnessStatus`
/// against `RegionManifest` policies using the current wall clock.
pub fn load_region_freshness(
    conn: &Connection,
    manifest: &RegionManifest,
) -> Result<Vec<DatasetFreshnessRecord>> {
    let now = Utc::now().timestamp();
    let policy_map: HashMap<&str, FreshnessPolicy> = manifest
        .datasets
        .iter()
        .map(|d| (d.id.as_str(), d.policy()))
        .collect();

    let mut stmt = conn.prepare(
        r#"
        SELECT dataset_id, name, fetched_at, embedded_expiry, upstream_modified,
               record_count, degraded_reason, payload_sha256
        FROM dataset_freshness
        ORDER BY dataset_id ASC
        "#,
    )?;

    let rows = stmt.query_map([], |row| {
        let dataset_id: String = row.get(0)?;
        let name: String = row.get(1)?;
        let fetched_at: i64 = row.get(2)?;
        let embedded_expiry: Option<i64> = row.get(3)?;
        let upstream_modified: Option<i64> = row.get(4)?;
        let record_count = row.get::<_, i64>(5)?.max(0) as u64;
        let degraded_reason: Option<String> = row.get(6)?;
        let payload_sha256: Option<String> = row.get(7)?;

        let policy = policy_map
            .get(dataset_id.as_str())
            .copied()
            // Optional measurements come from yearly publications.
            .or(dataset_id.starts_with("module_").then_some(FreshnessPolicy {
                fresh_days: 200,
                aging_days: 300,
                stale_days: 400,
            }))
            .unwrap_or(FreshnessPolicy {
                fresh_days: 30,
                aging_days: 45,
                stale_days: 60,
            });
        let status = if payload_sha256.is_none() && ESTIMATED_DATASETS.contains(&dataset_id.as_str()) {
            FreshnessStatus::Estimate
        } else {
            evaluate_freshness(
                now,
                fetched_at,
                policy,
                embedded_expiry,
                upstream_modified,
                degraded_reason.clone(),
            )
        };

        Ok(DatasetFreshnessRecord {
            dataset_id,
            name,
            fetched_at,
            embedded_expiry,
            upstream_modified,
            record_count,
            degraded_reason,
            payload_sha256,
            status,
        })
    })?;

    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

pub fn freshness_map(records: &[DatasetFreshnessRecord]) -> HashMap<String, FreshnessStatus> {
    records
        .iter()
        .map(|r| (r.dataset_id.clone(), r.status.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanity_gate_quarantines_sharp_row_drop() {
        let res = evaluate_sanity_gate(
            SanityGateConfig::default(),
            Some(10_000),
            6_000,
            true,
            0.99,
            0,
        );
        assert!(matches!(res, SanityGateOutcome::Quarantined { .. }));
    }

    #[test]
    fn parses_gtfs_feed_end_date() {
        let csv = "feed_publisher_name,feed_start_date,feed_end_date\nPTV,20261101,20261231\n";
        let ts = parse_gtfs_feed_end_date(csv).unwrap();
        assert!(ts > 1_790_000_000);
    }
}
