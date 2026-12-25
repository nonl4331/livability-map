use serde::{Deserialize, Serialize};

const SECS_PER_DAY: i64 = 86_400;

/// Canonical staleness & data-quality state propagated across ingest, storage, and UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FreshnessStatus {
    Fresh,
    /// Not a download: a fixed figure built into the app, so it has no age.
    Estimate,
    Aging { age_days: u32 },
    UpstreamNewer { upstream_modified: i64 },
    Stale { overdue_days: u32 },
    Expired { expired_on: i64 },
    Degraded { reason: String, last_good_at: i64 },
}

impl FreshnessStatus {
    pub fn is_flagged(&self) -> bool {
        !matches!(self, Self::Fresh | Self::Estimate)
    }

    /// Numeric severity (`0` = fresh, `1` = aging/upstream, `2` = stale, `3` = expired/degraded).
    pub fn severity(&self) -> u8 {
        match self {
            Self::Fresh | Self::Estimate => 0,
            Self::Aging { .. } | Self::UpstreamNewer { .. } => 1,
            Self::Stale { .. } => 2,
            Self::Expired { .. } | Self::Degraded { .. } => 3,
        }
    }

    pub fn short_tag(&self) -> &'static str {
        match self {
            Self::Fresh => "FRESH",
            Self::Estimate => "ESTIMATE",
            Self::Aging { .. } => "AGING",
            Self::UpstreamNewer { .. } => "UPDATE",
            Self::Stale { .. } => "STALE",
            Self::Expired { .. } => "EXPIRED",
            Self::Degraded { .. } => "DEGRADED",
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::Fresh => "Fresh".to_string(),
            Self::Estimate => "Built-in estimate, not downloaded".to_string(),
            Self::Aging { age_days } => format!("Aging ({age_days}d old)"),
            Self::UpstreamNewer { .. } => "Update available".to_string(),
            Self::Stale { overdue_days } => format!("Stale (+{overdue_days}d overdue)"),
            Self::Expired { .. } => "Expired".to_string(),
            Self::Degraded { reason, .. } => format!("Degraded: {reason}"),
        }
    }
}

/// Datasets that hold constants from this app unless they carry a download's hash.
pub const ESTIMATED_DATASETS: [&str; 5] =
    ["ptv_gtfs", "abs_census", "dffh_rents", "csa_crime", "deeca_canopy"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FreshnessPolicy {
    pub fresh_days: u32,
    pub aging_days: u32,
    pub stale_days: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum StaleMitigationPolicy {
    /// Default locked v1 policy: keep scoring with last-known-good data and surface UI/map flags.
    #[default]
    WarnOnly,
    /// Smoothly decay effective weight based on overdue age.
    ConfidenceDownWeight,
    /// Automatically exclude Expired or Degraded layers until refreshed.
    AutoExclude,
}

impl StaleMitigationPolicy {
    pub fn label(&self) -> &'static str {
        match self {
            Self::WarnOnly => "Warn Only (keep last good)",
            Self::ConfidenceDownWeight => "Confidence Down-Weight",
            Self::AutoExclude => "Auto-Exclude Expired/Degraded",
        }
    }
}

/// Persisted dataset metadata row from `melbourne.db::dataset_freshness`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatasetFreshnessRecord {
    pub dataset_id: String,
    pub name: String,
    pub fetched_at: i64,
    pub embedded_expiry: Option<i64>,
    pub upstream_modified: Option<i64>,
    pub record_count: u64,
    pub degraded_reason: Option<String>,
    pub payload_sha256: Option<String>,
    pub status: FreshnessStatus,
}

/// Evaluate canonical freshness status for a dataset given current epoch time.
pub fn evaluate_freshness(
    now_epoch: i64,
    fetched_at_epoch: i64,
    policy: FreshnessPolicy,
    embedded_expiry_epoch: Option<i64>,
    upstream_modified_epoch: Option<i64>,
    degraded_reason: Option<String>,
) -> FreshnessStatus {
    if let Some(reason) = degraded_reason {
        return FreshnessStatus::Degraded {
            reason,
            last_good_at: fetched_at_epoch,
        };
    }

    if let Some(expiry) = embedded_expiry_epoch
        && now_epoch > expiry
    {
        return FreshnessStatus::Expired { expired_on: expiry };
    }

    let age_secs = (now_epoch - fetched_at_epoch).max(0);
    let age_days = (age_secs / SECS_PER_DAY) as u32;

    if age_days >= policy.stale_days {
        return FreshnessStatus::Stale {
            overdue_days: age_days.saturating_sub(policy.stale_days),
        };
    }

    if let Some(upstream_mod) = upstream_modified_epoch
        && upstream_mod > fetched_at_epoch
    {
        return FreshnessStatus::UpstreamNewer {
            upstream_modified: upstream_mod,
        };
    }

    if age_days >= policy.fresh_days {
        return FreshnessStatus::Aging { age_days };
    }

    FreshnessStatus::Fresh
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gtfs_embedded_expiry_triggers_before_ttl() {
        let policy = FreshnessPolicy {
            fresh_days: 14,
            aging_days: 21,
            stale_days: 30,
        };
        let fetched = 1_700_000_000;
        let now = fetched + 5 * SECS_PER_DAY;
        let expiry = fetched + 3 * SECS_PER_DAY;
        let status = evaluate_freshness(now, fetched, policy, Some(expiry), None, None);
        assert!(matches!(status, FreshnessStatus::Expired { .. }));
        assert_eq!(status.severity(), 3);
    }

    #[test]
    fn degraded_takes_priority() {
        let policy = FreshnessPolicy {
            fresh_days: 30,
            aging_days: 45,
            stale_days: 60,
        };
        let status = evaluate_freshness(
            1_700_000_100,
            1_700_000_000,
            policy,
            None,
            None,
            Some("row count dropped 42%".into()),
        );
        assert!(matches!(status, FreshnessStatus::Degraded { .. }));
    }
}
