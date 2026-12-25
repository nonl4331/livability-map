use crate::geo::{LatLon, point_in_polygon};
use crate::scoring::ScoringProfile;
use crate::storage::init_user_db;
use anyhow::Result;
use chrono::Utc;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserPin {
    pub id: String,
    pub region_id: String,
    pub title: String,
    pub coord: LatLon,
    /// Optional 1..=5 personal star rating.
    pub rating: Option<u8>,
    pub tags: Vec<String>,
    pub notes: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UserPolygonRole {
    /// Visual bookmark only (0 score impact).
    Bookmark,
    /// Preferred pocket: adds `+score_delta` (e.g. +8 pts) to locations inside.
    PreferredBonus,
    /// Avoid zone: subtracts or hard-excludes locations inside.
    AvoidExclude,
}

impl UserPolygonRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Bookmark => "bookmark",
            Self::PreferredBonus => "preferred_bonus",
            Self::AvoidExclude => "avoid_exclude",
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s {
            "preferred_bonus" => Self::PreferredBonus,
            "avoid_exclude" => Self::AvoidExclude,
            _ => Self::Bookmark,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Bookmark => "Bookmark Area",
            Self::PreferredBonus => "Preferred Pocket (+Bonus)",
            Self::AvoidExclude => "Avoid Zone (Exclude)",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserPolygon {
    pub id: String,
    pub region_id: String,
    pub name: String,
    pub role: UserPolygonRole,
    /// Score delta on `0..100` scale (e.g., `+8.0` for PreferredBonus, `-20.0` for soft avoid).
    pub score_delta: f32,
    pub polygon: Vec<LatLon>,
    pub notes: String,
}

impl UserPolygon {
    pub fn contains(&self, pt: LatLon) -> bool {
        point_in_polygon(pt, &self.polygon)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CompareItemKind {
    Suburb,
    Building,
}

impl CompareItemKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Suburb => "suburb",
            Self::Building => "building",
        }
    }

    pub fn from_str(s: &str) -> Self {
        if s == "building" {
            Self::Building
        } else {
            Self::Suburb
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PinnedCompareItem {
    pub key: String,
    pub region_id: String,
    pub kind: CompareItemKind,
    pub ref_id: String,
    pub label: String,
    pub coord: LatLon,
    pub pinned_at: i64,
}

/// Persistent SQLite repository wrapping `user.db`.
pub struct UserStore {
    conn: Connection,
}

impl UserStore {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = init_user_db(path)?;
        Ok(Self { conn })
    }

    pub fn list_profiles(&self, region_id: &str) -> Result<Vec<ScoringProfile>> {
        let mut stmt = self.conn.prepare(
            "SELECT profile_json FROM profiles WHERE region_id = ?1 ORDER BY updated_at DESC",
        )?;
        let rows = stmt.query_map(params![region_id], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            if let Ok(p) = import_profile_json(&r?) {
                out.push(p);
            }
        }
        Ok(out)
    }

    pub fn save_profile(&self, region_id: &str, profile: &ScoringProfile) -> Result<()> {
        let json = serde_json::to_string_pretty(profile)?;
        let now = Utc::now().timestamp();
        self.conn.execute(
            "INSERT OR REPLACE INTO profiles (profile_id, name, region_id, updated_at, profile_json) VALUES (?1,?2,?3,?4,?5)",
            params![profile.id, profile.name, region_id, now, json],
        )?;
        Ok(())
    }

    pub fn delete_profile(&self, profile_id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM profiles WHERE profile_id = ?1", params![profile_id])?;
        Ok(())
    }

    pub fn list_pins(&self, region_id: &str) -> Result<Vec<UserPin>> {
        let mut stmt = self.conn.prepare(
            "SELECT pin_id, region_id, title, lat, lon, rating, tags_json, notes, created_at FROM user_pins WHERE region_id = ?1 ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map(params![region_id], |row| {
            let tags_json: String = row.get(6)?;
            let tags: Vec<String> = serde_json::from_str(&tags_json).unwrap_or_default();
            let rating_opt: Option<i64> = row.get(5)?;
            Ok(UserPin {
                id: row.get(0)?,
                region_id: row.get(1)?,
                title: row.get(2)?,
                coord: LatLon::new(row.get(3)?, row.get(4)?),
                rating: rating_opt.map(|v| v.clamp(1, 5) as u8),
                tags,
                notes: row.get(7)?,
                created_at: row.get(8)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn upsert_pin(&self, pin: &UserPin) -> Result<()> {
        let tags_json = serde_json::to_string(&pin.tags)?;
        self.conn.execute(
            "INSERT OR REPLACE INTO user_pins (pin_id, region_id, title, lat, lon, rating, tags_json, notes, created_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                pin.id,
                pin.region_id,
                pin.title,
                pin.coord.lat,
                pin.coord.lon,
                pin.rating.map(|r| r as i64),
                tags_json,
                pin.notes,
                pin.created_at,
            ],
        )?;
        Ok(())
    }

    pub fn delete_pin(&self, pin_id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM user_pins WHERE pin_id = ?1", params![pin_id])?;
        Ok(())
    }

    pub fn list_polygons(&self, region_id: &str) -> Result<Vec<UserPolygon>> {
        let mut stmt = self.conn.prepare(
            "SELECT polygon_id, region_id, name, role, score_delta, geom_geojson, notes FROM user_polygons WHERE region_id = ?1",
        )?;
        let rows = stmt.query_map(params![region_id], |row| {
            let role_s: String = row.get(3)?;
            let geom_s: String = row.get(5)?;
            let polygon: Vec<LatLon> = serde_json::from_str(&geom_s).unwrap_or_default();
            Ok(UserPolygon {
                id: row.get(0)?,
                region_id: row.get(1)?,
                name: row.get(2)?,
                role: UserPolygonRole::from_str(&role_s),
                score_delta: row.get(4)?,
                polygon,
                notes: row.get(6)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn upsert_polygon(&self, poly: &UserPolygon) -> Result<()> {
        let geom = serde_json::to_string(&poly.polygon)?;
        self.conn.execute(
            "INSERT OR REPLACE INTO user_polygons (polygon_id, region_id, name, role, score_delta, geom_geojson, notes) VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![
                poly.id,
                poly.region_id,
                poly.name,
                poly.role.as_str(),
                poly.score_delta,
                geom,
                poly.notes,
            ],
        )?;
        Ok(())
    }

    pub fn delete_polygon(&self, polygon_id: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM user_polygons WHERE polygon_id = ?1",
            params![polygon_id],
        )?;
        Ok(())
    }

    pub fn list_pinned_compare(&self, region_id: &str) -> Result<Vec<PinnedCompareItem>> {
        let mut stmt = self.conn.prepare(
            "SELECT item_key, region_id, kind, ref_id, label, lat, lon, pinned_at FROM pinned_compare WHERE region_id = ?1 ORDER BY pinned_at ASC",
        )?;
        let rows = stmt.query_map(params![region_id], |row| {
            let kind_s: String = row.get(2)?;
            Ok(PinnedCompareItem {
                key: row.get(0)?,
                region_id: row.get(1)?,
                kind: CompareItemKind::from_str(&kind_s),
                ref_id: row.get(3)?,
                label: row.get(4)?,
                coord: LatLon::new(row.get(5)?, row.get(6)?),
                pinned_at: row.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn upsert_pinned_compare(&self, item: &PinnedCompareItem) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO pinned_compare (item_key, region_id, kind, ref_id, label, lat, lon, pinned_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![
                item.key,
                item.region_id,
                item.kind.as_str(),
                item.ref_id,
                item.label,
                item.coord.lat,
                item.coord.lon,
                item.pinned_at,
            ],
        )?;
        Ok(())
    }

    pub fn get_setting(&self, key: &str) -> Option<String> {
        self.conn
            .query_row("SELECT value FROM app_settings WHERE key = ?1", params![key], |r| r.get(0))
            .ok()
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO app_settings (key, value) VALUES (?1, ?2)",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn delete_pinned_compare(&self, key: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM pinned_compare WHERE item_key = ?1", params![key])?;
        Ok(())
    }
}

/// Export a scoring profile to `.livability.json`, optionally stripping personal anchor coordinates
/// ("Anonymize Anchors") for safe sharing.
pub fn export_profile_json(profile: &ScoringProfile, anonymize_anchors: bool) -> Result<String> {
    let mut clone = profile.clone();
    if anonymize_anchors {
        clone.anchors.clear();
    }
    Ok(serde_json::to_string_pretty(&clone)?)
}

pub fn import_profile_json(json_str: &str) -> Result<ScoringProfile> {
    let mut p: ScoringProfile = serde_json::from_str(json_str)?;
    p.upgrade();
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_store_roundtrip_and_anonymize() {
        let tmp = std::env::temp_dir().join("livability_user_store_test.db");
        let _ = std::fs::remove_file(&tmp);
        let store = UserStore::open(&tmp).unwrap();

        let profile = ScoringProfile::melbourne_balanced();
        assert!(!profile.anchors.is_empty());
        store.save_profile("melbourne", &profile).unwrap();
        let loaded = store.list_profiles("melbourne").unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].name, profile.name);

        let anon_json = export_profile_json(&profile, true).unwrap();
        let parsed = import_profile_json(&anon_json).unwrap();
        assert!(parsed.anchors.is_empty());

        let pin = UserPin {
            id: "pin_1".into(),
            region_id: "melbourne".into(),
            title: "42 Napier St inspection".into(),
            coord: LatLon::new(-37.8042, 144.9794),
            rating: Some(5),
            tags: vec!["quiet".into(), "tram".into()],
            notes: "Great north courtyard".into(),
            created_at: 1_700_000_000,
        };
        assert_eq!(store.get_setting("ui"), None);
        store.set_setting("ui", "a").unwrap();
        store.set_setting("ui", "b").unwrap();
        assert_eq!(store.get_setting("ui").as_deref(), Some("b"));

        store.upsert_pin(&pin).unwrap();
        assert_eq!(store.list_pins("melbourne").unwrap().len(), 1);

        let _ = std::fs::remove_file(&tmp);
    }
}
