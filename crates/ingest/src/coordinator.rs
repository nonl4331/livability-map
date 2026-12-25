use crate::cache::{init_cache_index_db, sha256_hex};
use anyhow::{Context, Result, anyhow};
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const MAX_ATTEMPTS: i64 = 3;
const LEASE_TTL_SECS: i64 = 120;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaimRequest {
    pub worker_id: String,
    pub region_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaseGrant {
    pub shard_key: String,
    pub region_id: String,
    pub dataset_id: String,
    pub host: String,
    pub lease_expires_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaimResponse {
    pub grant: Option<LeaseGrant>,
    pub retry_after_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeartbeatRequest {
    pub worker_id: String,
    pub shard_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommitRequest {
    pub worker_id: String,
    pub shard_key: String,
    pub success: bool,
    pub artifact_sha256: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackFileEntry {
    pub name: String,
    pub sha256: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegionPackManifest {
    pub region_id: String,
    pub generated_at: i64,
    pub files: Vec<PackFileEntry>,
}

#[derive(Clone)]
pub struct CoordinatorState {
    pub conn: Arc<Mutex<Connection>>,
    pub pack_dir: PathBuf,
    pub region_id: String,
}

impl CoordinatorState {
    pub fn open(db_path: &Path, pack_dir: impl Into<PathBuf>, region_id: String) -> Result<Self> {
        let conn = init_cache_index_db(db_path)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            pack_dir: pack_dir.into(),
            region_id,
        })
    }

    /// Seed default Melbourne ingest shards with strict global per-host rate budgets.
    pub fn seed_default_shards(&self) -> Result<()> {
        let now = Utc::now().timestamp();
        let conn = self.conn.lock().map_err(|_| anyhow!("db lock"))?;
        let shards = [
            ("melbourne:osm_buildings_fitzroy", "osm_melbourne", "overpass-api.de", 2000i64),
            ("melbourne:ptv_gtfs_metro", "ptv_gtfs", "data.ptv.vic.gov.au", 2000i64),
            ("melbourne:dffh_rental_report", "dffh_rents", "discover.data.vic.gov.au", 1500i64),
            ("melbourne:csa_crime_stats", "csa_crime", "crimestatistics.vic.gov.au", 1500i64),
        ];
        for (key, ds, host, min_interval_ms) in shards {
            conn.execute(
                r#"
                INSERT OR IGNORE INTO shard_leases
                    (shard_key, region_id, dataset_id, host, state, attempts, updated_at)
                VALUES (?1, ?2, ?3, ?4, 'PENDING', 0, ?5)
                "#,
                params![key, self.region_id, ds, host, now],
            )?;
            conn.execute(
                r#"
                INSERT OR IGNORE INTO host_rate_ledger (host, last_grant_ms, min_interval_ms)
                VALUES (?1, 0, ?2)
                "#,
                params![host, min_interval_ms],
            )?;
        }
        Ok(())
    }
}

/// Build the single-binary `axum` cooperative coordinator router (`4` JSON endpoints + static files).
pub fn build_coordinator_router(state: CoordinatorState) -> Router {
    Router::new()
        .route("/leases/claim", post(handle_claim))
        .route("/leases/heartbeat", post(handle_heartbeat))
        .route("/leases/commit", post(handle_commit))
        .route("/manifest.json", get(handle_manifest))
        .route("/files/{name}", get(handle_file))
        .with_state(state)
}

async fn handle_claim(
    State(state): State<CoordinatorState>,
    Json(req): Json<ClaimRequest>,
) -> Result<Json<ClaimResponse>, StatusCode> {
    let now = Utc::now().timestamp();
    let now_ms = Utc::now().timestamp_millis();
    let conn = state.conn.lock().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    // 1. Reclaim expired leases and move exhausted ones to DLQ.
    let _ = conn.execute(
        "UPDATE shard_leases SET state = 'DLQ', updated_at = ?1 WHERE state = 'LEASED' AND lease_expires_at < ?1 AND attempts >= ?2",
        params![now, MAX_ATTEMPTS],
    );
    let _ = conn.execute(
        "UPDATE shard_leases SET state = 'PENDING', leased_by = NULL, lease_expires_at = NULL, updated_at = ?1 WHERE state = 'LEASED' AND lease_expires_at < ?1 AND attempts < ?2",
        params![now, MAX_ATTEMPTS],
    );

    // 2. Find an eligible PENDING shard whose upstream host global rate budget is open.
    let mut stmt = conn
        .prepare(
            r#"
            SELECT s.shard_key, s.region_id, s.dataset_id, s.host,
                   COALESCE(h.last_grant_ms, 0), COALESCE(h.min_interval_ms, 1000)
            FROM shard_leases s
            LEFT JOIN host_rate_ledger h ON h.host = s.host
            WHERE s.region_id = ?1 AND s.state = 'PENDING'
            ORDER BY s.updated_at ASC
            "#,
        )
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    let candidates: Vec<(String, String, String, String, i64, i64)> = stmt
        .query_map(params![req.region_id], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .filter_map(Result::ok)
        .collect();

    let mut min_wait_ms = 2_000u64;
    for (shard_key, region_id, dataset_id, host, last_grant_ms, min_interval_ms) in candidates {
        let elapsed = now_ms - last_grant_ms;
        if elapsed < min_interval_ms {
            min_wait_ms = min_wait_ms.min((min_interval_ms - elapsed) as u64);
            continue;
        }
        let expires = now + LEASE_TTL_SECS;
        conn.execute(
            "UPDATE shard_leases SET state = 'LEASED', leased_by = ?1, lease_expires_at = ?2, attempts = attempts + 1, updated_at = ?3 WHERE shard_key = ?4",
            params![req.worker_id, expires, now, shard_key],
        )
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        conn.execute(
            "INSERT OR REPLACE INTO host_rate_ledger (host, last_grant_ms, min_interval_ms) VALUES (?1, ?2, ?3)",
            params![host, now_ms, min_interval_ms],
        )
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

        return Ok(Json(ClaimResponse {
            grant: Some(LeaseGrant {
                shard_key,
                region_id,
                dataset_id,
                host,
                lease_expires_at: expires,
            }),
            retry_after_ms: 0,
        }));
    }

    Ok(Json(ClaimResponse {
        grant: None,
        retry_after_ms: min_wait_ms,
    }))
}

async fn handle_heartbeat(
    State(state): State<CoordinatorState>,
    Json(req): Json<HeartbeatRequest>,
) -> StatusCode {
    let now = Utc::now().timestamp();
    let Ok(conn) = state.conn.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR;
    };
    let updated = conn
        .execute(
            "UPDATE shard_leases SET lease_expires_at = ?1, updated_at = ?2 WHERE shard_key = ?3 AND leased_by = ?4 AND state = 'LEASED'",
            params![now + LEASE_TTL_SECS, now, req.shard_key, req.worker_id],
        )
        .unwrap_or(0);
    if updated > 0 {
        StatusCode::OK
    } else {
        StatusCode::CONFLICT
    }
}

async fn handle_commit(
    State(state): State<CoordinatorState>,
    Json(req): Json<CommitRequest>,
) -> StatusCode {
    let now = Utc::now().timestamp();
    let Ok(conn) = state.conn.lock() else {
        return StatusCode::INTERNAL_SERVER_ERROR;
    };
    let attempts: Option<i64> = conn
        .query_row(
            "SELECT attempts FROM shard_leases WHERE shard_key = ?1",
            params![req.shard_key],
            |r| r.get(0),
        )
        .optional()
        .unwrap_or(None);

    let next_state = if req.success {
        "COMPLETED"
    } else if attempts.unwrap_or(MAX_ATTEMPTS) >= MAX_ATTEMPTS {
        "DLQ"
    } else {
        "PENDING"
    };

    let updated = conn
        .execute(
            "UPDATE shard_leases SET state = ?1, artifact_sha256 = ?2, last_error = ?3, leased_by = NULL, lease_expires_at = NULL, updated_at = ?4 WHERE shard_key = ?5 AND leased_by = ?6 AND state = 'LEASED'",
            params![next_state, req.artifact_sha256, req.error, now, req.shard_key, req.worker_id],
        )
        .unwrap_or(0);

    if updated > 0 {
        StatusCode::OK
    } else if attempts.is_some() {
        // The lease expired or now belongs to another worker.
        StatusCode::CONFLICT
    } else {
        StatusCode::NOT_FOUND
    }
}

fn is_pack_file(name: &str) -> bool {
    [".db", ".sqlite", ".mbtiles"].iter().any(|ext| name.ends_with(ext))
}

/// Read a pack file, first folding any SQLite write-ahead log into it so the copy is complete.
fn read_pack_file(path: &std::path::Path) -> std::io::Result<Vec<u8>> {
    if path.is_file()
        && let Ok(conn) = Connection::open(path)
    {
        let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
    }
    std::fs::read(path)
}

async fn handle_manifest(
    State(state): State<CoordinatorState>,
) -> Result<Json<RegionPackManifest>, StatusCode> {
    let mut files = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&state.pack_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file()
                && let Some(name) = path.file_name().and_then(|s| s.to_str())
                && is_pack_file(name)
                && let Ok(bytes) = read_pack_file(&path)
            {
                files.push(PackFileEntry {
                    name: name.to_string(),
                    sha256: sha256_hex(&bytes),
                    bytes: bytes.len() as u64,
                });
            }
        }
    }
    Ok(Json(RegionPackManifest {
        region_id: state.region_id.clone(),
        generated_at: Utc::now().timestamp(),
        files,
    }))
}

async fn handle_file(
    State(state): State<CoordinatorState>,
    AxumPath(name): AxumPath<String>,
) -> Result<Vec<u8>, StatusCode> {
    // Prevent path traversal
    if name.contains('/') || name.contains('\\') || name.contains("..") {
        return Err(StatusCode::BAD_REQUEST);
    }
    if !is_pack_file(&name) {
        return Err(StatusCode::NOT_FOUND);
    }
    read_pack_file(&state.pack_dir.join(&name)).map_err(|_| StatusCode::NOT_FOUND)
}

/// Start the cooperative coordinator HTTP server until Ctrl-C.
pub async fn serve_coordinator(bind_addr: &str, state: CoordinatorState) -> Result<()> {
    state.seed_default_shards()?;
    let app = build_coordinator_router(state);
    let listener = tokio::net::TcpListener::bind(bind_addr)
        .await
        .with_context(|| format!("binding coordinator on {bind_addr}"))?;
    tracing::info!("Cooperative coordinator listening on http://{bind_addr}");
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

/// Stateless cooperative worker pass: claim one shard and report the outcome. Returns `Ok(None)`
/// when nothing is claimable. No shard task exists yet, so a claimed shard is reported as failed.
pub fn run_worker_once(coordinator_url: &str, worker_id: &str, region_id: &str) -> Result<Option<String>> {
    let base = coordinator_url.trim_end_matches('/');
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()?;

    let claim: ClaimResponse = client
        .post(format!("{base}/leases/claim"))
        .json(&ClaimRequest {
            worker_id: worker_id.to_string(),
            region_id: region_id.to_string(),
        })
        .send()?
        .error_for_status()?
        .json()?;

    let Some(grant) = claim.grant else {
        return Ok(None);
    };

    let _ = client
        .post(format!("{base}/leases/heartbeat"))
        .json(&HeartbeatRequest {
            worker_id: worker_id.to_string(),
            shard_key: grant.shard_key.clone(),
        })
        .send();

    // Building a shard is not implemented yet. Report that instead of claiming success, so the
    // coordinator never records an artifact that does not exist.
    let reason = format!("no worker task implemented for shard {}", grant.shard_key);
    client
        .post(format!("{base}/leases/commit"))
        .json(&CommitRequest {
            worker_id: worker_id.to_string(),
            shard_key: grant.shard_key.clone(),
            success: false,
            artifact_sha256: None,
            error: Some(reason.clone()),
        })
        .send()?
        .error_for_status()?;

    anyhow::bail!(reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn coordinator_claim_commit_and_manifest_flow() {
        let tmp = std::env::temp_dir().join("livability_coordinator_test");
        let _ = std::fs::remove_dir_all(&tmp);
        let pack_dir = tmp.join("pack");
        std::fs::create_dir_all(&pack_dir).unwrap();
        std::fs::write(pack_dir.join("melbourne.db"), b"sqlite-placeholder").unwrap();
        std::fs::write(pack_dir.join("melbourne.db-wal"), b"wal").unwrap();

        let state = CoordinatorState::open(
            &tmp.join("coord.sqlite"),
            &pack_dir,
            "melbourne".to_string(),
        )
        .unwrap();
        state.seed_default_shards().unwrap();

        let app = build_coordinator_router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base = format!("http://{addr}");
        let claimed = tokio::task::spawn_blocking(move || {
            let first = run_worker_once(&base, "worker-a", "melbourne");
            let http = reqwest::blocking::Client::new();
            let claim: ClaimResponse = http
                .post(format!("{base}/leases/claim"))
                .json(&ClaimRequest { worker_id: "worker-b".into(), region_id: "melbourne".into() })
                .send()
                .unwrap()
                .json()
                .unwrap();
            let shard_key = claim.grant.expect("second shard").shard_key;
            let commit = |worker: &str| {
                http.post(format!("{base}/leases/commit"))
                    .json(&CommitRequest {
                        worker_id: worker.into(),
                        shard_key: shard_key.clone(),
                        success: true,
                        artifact_sha256: None,
                        error: None,
                    })
                    .send()
                    .unwrap()
                    .status()
                    .as_u16()
            };
            assert_eq!(commit("worker-stale"), 409);
            assert_eq!(commit("worker-b"), 200);
            assert_eq!(commit("worker-b"), 409);
            let wal = http.get(format!("{base}/files/melbourne.db-wal")).send().unwrap();
            assert_eq!(wal.status().as_u16(), 404);
            let manifest: RegionPackManifest = reqwest::blocking::get(format!("{base}/manifest.json"))
                .unwrap()
                .json()
                .unwrap();
            (first, manifest)
        })
        .await
        .unwrap();

        assert!(claimed.0.unwrap_err().to_string().contains("no worker task implemented"));
        assert_eq!(claimed.1.region_id, "melbourne");
        assert_eq!(claimed.1.files.len(), 1);
        assert_eq!(claimed.1.files[0].name, "melbourne.db");

        server.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
