use anyhow::{Context, Result, anyhow};
use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Polite HTTP client configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PoliteClientConfig {
    pub user_agent: String,
    pub offline_mode: bool,
    pub default_max_requests_per_sec: f64,
    pub max_concurrent_per_host: usize,
    pub respect_robots_txt: bool,
    pub timeout_secs: u64,
    pub max_retries: u32,
}

impl Default for PoliteClientConfig {
    fn default() -> Self {
        Self {
            user_agent: "LivabilityMap/0.1 (+local-offline-personal-tool)".to_string(),
            offline_mode: true,
            default_max_requests_per_sec: 1.0,
            max_concurrent_per_host: 1,
            respect_robots_txt: true,
            timeout_secs: 20,
            max_retries: 2,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CachedResponse {
    pub bytes: Vec<u8>,
    pub sha256: String,
    pub from_cache: bool,
    pub revalidated_304: bool,
    pub fetched_at: i64,
}

#[derive(Debug, Clone)]
pub struct UpstreamProbe {
    pub etag: Option<String>,
    pub last_modified_epoch: Option<i64>,
    pub content_length: Option<u64>,
}

/// Initialize the Tier-1 polite cache index + cooperative shard lease tables.
pub fn init_cache_index_db(path: &Path) -> Result<Connection> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let conn = Connection::open(path)?;
    conn.execute_batch(
        r#"
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;

        CREATE TABLE IF NOT EXISTS http_cache (
            url TEXT PRIMARY KEY,
            host TEXT NOT NULL,
            etag TEXT,
            last_modified TEXT,
            sha256 TEXT NOT NULL,
            status_code INTEGER NOT NULL,
            fetched_at INTEGER NOT NULL,
            fresh_until INTEGER NOT NULL,
            byte_len INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS robots_cache (
            host TEXT PRIMARY KEY,
            fetched_at INTEGER NOT NULL,
            disallowed_prefixes_json TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS shard_leases (
            shard_key TEXT PRIMARY KEY,
            region_id TEXT NOT NULL,
            dataset_id TEXT NOT NULL,
            host TEXT NOT NULL,
            state TEXT NOT NULL,
            leased_by TEXT,
            lease_expires_at INTEGER,
            attempts INTEGER NOT NULL DEFAULT 0,
            last_error TEXT,
            artifact_sha256 TEXT,
            updated_at INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS host_rate_ledger (
            host TEXT PRIMARY KEY,
            last_grant_ms INTEGER NOT NULL,
            min_interval_ms INTEGER NOT NULL
        );
        "#,
    )?;
    Ok(conn)
}

/// Cache-first, polite, rate-limited HTTP client backed by SQLite + content-addressed raw files.
pub struct PoliteHttpClient {
    config: PoliteClientConfig,
    conn: Mutex<Connection>,
    raw_dir: PathBuf,
    client: reqwest::blocking::Client,
    last_host_hit: Mutex<HashMap<String, Instant>>,
}

impl PoliteHttpClient {
    pub fn open(
        cache_index_db: &Path,
        raw_dir: impl Into<PathBuf>,
        config: PoliteClientConfig,
    ) -> Result<Self> {
        let raw_dir = raw_dir.into();
        std::fs::create_dir_all(&raw_dir)?;
        let conn = init_cache_index_db(cache_index_db)?;
        let client = reqwest::blocking::Client::builder()
            .user_agent(&config.user_agent)
            .timeout(Duration::from_secs(config.timeout_secs))
            .build()?;

        Ok(Self {
            config,
            conn: Mutex::new(conn),
            raw_dir,
            client,
            last_host_hit: Mutex::new(HashMap::new()),
        })
    }

    pub fn is_offline(&self) -> bool {
        self.config.offline_mode
    }

    fn extract_host(url: &str) -> String {
        let without_scheme = url
            .split_once("://")
            .map(|(_, rest)| rest)
            .unwrap_or(url);
        without_scheme
            .split('/')
            .next()
            .unwrap_or("unknown")
            .to_lowercase()
    }

    fn extract_path(url: &str) -> String {
        let without_scheme = url
            .split_once("://")
            .map(|(_, rest)| rest)
            .unwrap_or(url);
        match without_scheme.find('/') {
            Some(i) => without_scheme[i..].to_string(),
            None => "/".to_string(),
        }
    }

    fn wait_for_host_budget(&self, host: &str) {
        let min_gap = Duration::from_secs_f64(
            (1.0 / self.config.default_max_requests_per_sec.max(0.1)).max(0.05),
        );
        if let Ok(mut map) = self.last_host_hit.lock() {
            if let Some(prev) = map.get(host) {
                let elapsed = prev.elapsed();
                if elapsed < min_gap {
                    std::thread::sleep(min_gap - elapsed);
                }
            }
            map.insert(host.to_string(), Instant::now());
        }
    }

    fn check_robots_allowed(&self, url: &str, host: &str) -> Result<bool> {
        if !self.config.respect_robots_txt {
            return Ok(true);
        }
        let path = Self::extract_path(url);
        let now = Utc::now().timestamp();

        let cached_disallows: Option<Vec<String>> = {
            let conn = self.conn.lock().map_err(|_| anyhow!("db lock poisoned"))?;
            conn.query_row(
                "SELECT fetched_at, disallowed_prefixes_json FROM robots_cache WHERE host = ?1",
                params![host],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?
            .and_then(|(fetched_at, json)| {
                if now - fetched_at < 7 * 86_400 {
                    serde_json::from_str(&json).ok()
                } else {
                    None
                }
            })
        };

        let disallows = if let Some(list) = cached_disallows {
            list
        } else if self.config.offline_mode {
            Vec::new()
        } else {
            let scheme = url.split_once("://").map(|(s, _)| s).unwrap_or("https");
            let robots_url = format!("{scheme}://{host}/robots.txt");
            self.wait_for_host_budget(host);
            let parsed = match self.client.get(&robots_url).send() {
                Ok(resp) if resp.status().is_success() => {
                    parse_robots_disallow(&resp.text().unwrap_or_default())
                }
                _ => Vec::new(),
            };
            if let Ok(conn) = self.conn.lock() {
                let _ = conn.execute(
                    "INSERT OR REPLACE INTO robots_cache (host, fetched_at, disallowed_prefixes_json) VALUES (?1, ?2, ?3)",
                    params![host, now, serde_json::to_string(&parsed).unwrap_or_else(|_| "[]".into())],
                );
            }
            parsed
        };

        for prefix in &disallows {
            if !prefix.is_empty() && path.starts_with(prefix) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Cache-first GET (or POST with cache key) with conditional ETag/Last-Modified revalidation
    /// and strict Hard Offline Mode enforcement.
    pub fn fetch_cached(&self, cache_key_url: &str, post_body: Option<&str>, ttl_secs: i64) -> Result<CachedResponse> {
        self.request(cache_key_url, post_body, ttl_secs, &|_| Ok(()))
    }

    /// The same, for answers that can be told from error pages. A bad answer is never kept, one kept
    /// earlier is asked for again, and when nothing better comes the last good copy is used, however
    /// old. The second value then says what went wrong.
    pub fn fetch_checked(
        &self,
        cache_key_url: &str,
        post_body: Option<&str>,
        ttl_secs: i64,
        check: &dyn Fn(&[u8]) -> Result<()>,
    ) -> Result<(CachedResponse, Option<String>)> {
        if let Some(kept) = self.kept(cache_key_url)?
            && check(&kept.bytes).is_err()
        {
            let conn = self.conn.lock().map_err(|_| anyhow!("db lock poisoned"))?;
            conn.execute("DELETE FROM http_cache WHERE url = ?1", params![cache_key_url])?;
        }
        match self.request(cache_key_url, post_body, ttl_secs, check) {
            Ok(r) => Ok((r, None)),
            Err(e) => match self.kept(cache_key_url)? {
                Some(old) => Ok((old, Some(format!("{e:#}")))),
                None => Err(e),
            },
        }
    }

    /// The stored answer, whatever its age.
    fn kept(&self, cache_key_url: &str) -> Result<Option<CachedResponse>> {
        let row: Option<(String, i64)> = {
            let conn = self.conn.lock().map_err(|_| anyhow!("db lock poisoned"))?;
            conn.query_row("SELECT sha256, fetched_at FROM http_cache WHERE url = ?1", params![cache_key_url], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?
        };
        let Some((sha256, fetched_at)) = row else { return Ok(None) };
        let bytes = std::fs::read(self.raw_dir.join(&sha256)).ok();
        Ok(bytes.map(|bytes| CachedResponse { bytes, sha256, from_cache: true, revalidated_304: false, fetched_at }))
    }

    fn request(
        &self,
        cache_key_url: &str,
        post_body: Option<&str>,
        ttl_secs: i64,
        check: &dyn Fn(&[u8]) -> Result<()>,
    ) -> Result<CachedResponse> {
        let now = Utc::now().timestamp();
        let host = Self::extract_host(cache_key_url);

        // 1. Check Tier-1 SQLite cache first.
        let cached_row: Option<(Option<String>, Option<String>, String, i64, i64)> = {
            let conn = self.conn.lock().map_err(|_| anyhow!("db lock poisoned"))?;
            conn.query_row(
                "SELECT etag, last_modified, sha256, fetched_at, fresh_until FROM http_cache WHERE url = ?1",
                params![cache_key_url],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?
        };

        if let Some((ref _etag, ref _lm, ref sha, fetched_at, fresh_until)) = cached_row {
            let raw_path = self.raw_dir.join(sha);
            if fresh_until > now && raw_path.exists() {
                let bytes = std::fs::read(&raw_path)?;
                return Ok(CachedResponse {
                    bytes,
                    sha256: sha.clone(),
                    from_cache: true,
                    revalidated_304: false,
                    fetched_at,
                });
            }
        }

        // 2. Hard Offline Mode guard — never open any outbound socket!
        if self.config.offline_mode {
            if let Some((_, _, sha, fetched_at, _)) = cached_row {
                let raw_path = self.raw_dir.join(&sha);
                if raw_path.exists() {
                    let bytes = std::fs::read(&raw_path)?;
                    return Ok(CachedResponse {
                        bytes,
                        sha256: sha,
                        from_cache: true,
                        revalidated_304: false,
                        fetched_at,
                    });
                }
            }
            return Err(anyhow!(
                "Hard Offline Mode is ON and no cached entry exists for {cache_key_url}"
            ));
        }

        // 3. Respect robots.txt
        if !self.check_robots_allowed(cache_key_url, &host)? {
            return Err(anyhow!("robots.txt disallows fetching {cache_key_url}"));
        }

        // Without the old file, "not modified" would leave us with nothing.
        let cached_row = cached_row.filter(|r| self.raw_dir.join(&r.2).exists());

        // 4. Perform polite conditional request with exponential backoff on 429/503.
        let mut backoff_ms = 600u64;
        for attempt in 0..=self.config.max_retries {
            self.wait_for_host_budget(&host);
            let mut req = if let Some(body) = post_body {
                self.client
                    .post(cache_key_url)
                    .header("Content-Type", "application/x-www-form-urlencoded")
                    .body(body.to_string())
            } else {
                self.client.get(cache_key_url)
            };

            if let Some((Some(etag), _, _, _, _)) = &cached_row {
                req = req.header("If-None-Match", etag);
            }
            if let Some((_, Some(lm), _, _, _)) = &cached_row {
                req = req.header("If-Modified-Since", lm);
            }

            let resp = match req.send() {
                Ok(r) => r,
                Err(e) => {
                    if attempt == self.config.max_retries {
                        return Err(e.into());
                    }
                    std::thread::sleep(Duration::from_millis(backoff_ms));
                    backoff_ms *= 2;
                    continue;
                }
            };

            let status = resp.status();
            if status.as_u16() == 304
                && let Some((_, _, sha, _, _)) = &cached_row
            {
                let raw_path = self.raw_dir.join(sha);
                if raw_path.exists() {
                    let bytes = std::fs::read(&raw_path)?;
                    if let Ok(conn) = self.conn.lock() {
                        let _ = conn.execute(
                            "UPDATE http_cache SET fetched_at = ?1, fresh_until = ?2 WHERE url = ?3",
                            params![now, now + ttl_secs, cache_key_url],
                        );
                    }
                    return Ok(CachedResponse {
                        bytes,
                        sha256: sha.clone(),
                        from_cache: true,
                        revalidated_304: true,
                        fetched_at: now,
                    });
                }
            }

            if (status.as_u16() == 429 || status.as_u16() == 503)
                && attempt < self.config.max_retries
            {
                let retry_wait = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok())
                    .map(|s| s.min(10) * 1000)
                    .unwrap_or(backoff_ms);
                std::thread::sleep(Duration::from_millis(retry_wait));
                backoff_ms *= 2;
                continue;
            }

            if !status.is_success() {
                return Err(anyhow!("HTTP {} fetching {cache_key_url}", status));
            }

            let etag = resp
                .headers()
                .get("etag")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string());
            let last_modified = resp
                .headers()
                .get("last-modified")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string());
            let bytes = resp.bytes()?.to_vec();
            check(&bytes).with_context(|| format!("unusable answer from {host}"))?;
            let sha256 = sha256_hex(&bytes);
            let raw_path = self.raw_dir.join(&sha256);
            std::fs::write(&raw_path, &bytes)
                .with_context(|| format!("writing cache payload {}", raw_path.display()))?;

            {
                let conn = self.conn.lock().map_err(|_| anyhow!("db lock poisoned"))?;
                conn.execute(
                    r#"
                    INSERT OR REPLACE INTO http_cache
                        (url, host, etag, last_modified, sha256, status_code, fetched_at, fresh_until, byte_len)
                    VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
                    "#,
                    params![
                        cache_key_url,
                        host,
                        etag,
                        last_modified,
                        sha256,
                        status.as_u16() as i64,
                        now,
                        now + ttl_secs,
                        bytes.len() as i64,
                    ],
                )?;
            }

            // Extracts are large, so do not keep the version this one replaced.
            if let Some((_, _, old, _, _)) = &cached_row
                && *old != sha256
                && let Ok(conn) = self.conn.lock()
                && !conn
                    .query_row("SELECT EXISTS(SELECT 1 FROM http_cache WHERE sha256 = ?1)", params![old], |r| {
                        r.get::<_, bool>(0)
                    })
                    .unwrap_or(true)
            {
                let _ = std::fs::remove_file(self.raw_dir.join(old));
            }

            return Ok(CachedResponse {
                bytes,
                sha256,
                from_cache: false,
                revalidated_304: false,
                fetched_at: now,
            });
        }

        Err(anyhow!("exhausted retries fetching {cache_key_url}"))
    }

    /// Lightweight HEAD probe to check if an upstream resource changed without downloading payload.
    pub fn head_probe(&self, url: &str) -> Result<UpstreamProbe> {
        if self.config.offline_mode {
            return Err(anyhow!("Offline Mode enabled; skipping HEAD probe"));
        }
        let host = Self::extract_host(url);
        self.wait_for_host_budget(&host);
        let resp = self.client.head(url).send()?;
        let etag = resp
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let last_modified_epoch = resp
            .headers()
            .get("last-modified")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| chrono::DateTime::parse_from_rfc2822(s).ok())
            .map(|dt| dt.timestamp());
        let content_length = resp
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok());
        Ok(UpstreamProbe {
            etag,
            last_modified_epoch,
            content_length,
        })
    }

    /// Seed a synthetic cache entry (useful for unit tests and local file mirroring).
    pub fn put_local_cache_entry(
        &self,
        url: &str,
        bytes: &[u8],
        etag: Option<&str>,
        ttl_secs: i64,
    ) -> Result<String> {
        let now = Utc::now().timestamp();
        let host = Self::extract_host(url);
        let sha256 = sha256_hex(bytes);
        std::fs::write(self.raw_dir.join(&sha256), bytes)?;
        let conn = self.conn.lock().map_err(|_| anyhow!("db lock poisoned"))?;
        conn.execute(
            r#"
            INSERT OR REPLACE INTO http_cache
                (url, host, etag, last_modified, sha256, status_code, fetched_at, fresh_until, byte_len)
            VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
            "#,
            params![
                url,
                host,
                etag,
                Option::<String>::None,
                sha256,
                200i64,
                now,
                now + ttl_secs,
                bytes.len() as i64,
            ],
        )?;
        Ok(sha256)
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn parse_robots_disallow(txt: &str) -> Vec<String> {
    let mut in_wildcard = false;
    let mut disallows = Vec::new();
    for raw_line in txt.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_lowercase();
            let val = v.trim();
            if key == "user-agent" {
                in_wildcard = val == "*" || val.to_lowercase().contains("livabilitymap");
            } else if key == "disallow" && in_wildcard && !val.is_empty() {
                disallows.push(val.to_string());
            }
        }
    }
    disallows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn polite_client_offline_mode_serves_cache_and_blocks_uncached() {
        let tmp = std::env::temp_dir().join("livability_polite_cache_test");
        let _ = std::fs::remove_dir_all(&tmp);
        let client = PoliteHttpClient::open(
            &tmp.join("cache_index.sqlite"),
            tmp.join("raw"),
            PoliteClientConfig {
                offline_mode: true,
                ..Default::default()
            },
        )
        .unwrap();

        let url = "https://example.invalid/melbourne/rents.json";
        assert!(client.fetch_cached(url, None, 3600).is_err());

        client
            .put_local_cache_entry(url, b"{\"ok\":true}", Some("\"v1\""), 3600)
            .unwrap();
        let resp = client.fetch_cached(url, None, 3600).unwrap();
        assert!(resp.from_cache);
        assert_eq!(resp.bytes, b"{\"ok\":true}");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn error_pages_are_dropped_and_old_copies_kept() {
        let tmp = std::env::temp_dir().join(format!("livability_checked_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let config = PoliteClientConfig { offline_mode: true, ..Default::default() };
        let client = PoliteHttpClient::open(&tmp.join("c.sqlite"), tmp.join("raw"), config).unwrap();
        let check = |b: &[u8]| if b.starts_with(b"<") { Err(anyhow!("a web page")) } else { Ok(()) };
        client.put_local_cache_entry("https://a.invalid/bad", b"<html>busy", None, 3600).unwrap();
        assert!(client.fetch_checked("https://a.invalid/bad", None, 3600, &check).is_err());
        assert!(client.kept("https://a.invalid/bad").unwrap().is_none(), "forgotten, so the next sync asks again");
        client.put_local_cache_entry("https://a.invalid/good", b"data", None, -5).unwrap();
        assert_eq!(client.fetch_checked("https://a.invalid/good", None, 3600, &check).unwrap().0.bytes, b"data");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn robots_parser_extracts_wildcard_disallows() {
        let sample = "User-agent: *\nDisallow: /private/\nDisallow: /admin\nUser-agent: OtherBot\nDisallow: /other\n";
        let d = parse_robots_disallow(sample);
        assert_eq!(d, vec!["/private/".to_string(), "/admin".to_string()]);
    }
}
