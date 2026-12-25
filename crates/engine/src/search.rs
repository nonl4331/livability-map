use crate::buildings::BuildingLayer;
use crate::geo::LatLon;
use crate::region::LandmarkDef;
use crate::routing::TransitNetwork;
use crate::suburbs::SuburbLayer;
use crate::user_store::UserPin;
use anyhow::Result;
use rayon::prelude::*;
use rusqlite::{Connection, params};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchResultKind {
    Suburb,
    Building,
    TransitStop,
    TransitLine,
    Landmark,
    UserPin,
}

impl SearchResultKind {
    pub fn tag(&self) -> &'static str {
        match self {
            Self::Suburb => "SUBURB",
            Self::Building => "BLDG",
            Self::TransitStop => "STOP",
            Self::TransitLine => "LINE",
            Self::Landmark => "LANDMARK",
            Self::UserPin => "PIN",
        }
    }

    pub fn recommended_zoom(&self) -> f64 {
        match self {
            Self::Suburb => 13.6,
            Self::Building => 16.8,
            Self::TransitStop => 15.2,
            Self::TransitLine => 12.6,
            Self::Landmark => 14.2,
            Self::UserPin => 15.8,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SearchHit {
    pub kind: SearchResultKind,
    pub ref_id: String,
    pub title: String,
    pub subtitle: String,
    pub coord: LatLon,
}

/// Populate `melbourne.db::search_fts` so CLI and offline FTS5 search are instant.
pub fn rebuild_search_fts(
    conn: &Connection,
    suburbs: &SuburbLayer,
    buildings: &BuildingLayer,
    transit: &TransitNetwork,
    landmarks: &[LandmarkDef],
) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute("DELETE FROM search_fts", [])?;
    {
        let mut stmt = tx.prepare(
            "INSERT INTO search_fts (kind, ref_id, title, subtitle, lat, lon) VALUES (?1,?2,?3,?4,?5,?6)",
        )?;
        for s in &suburbs.suburbs {
            stmt.execute(params![
                "suburb",
                s.id,
                s.name,
                s.place_line(),
                s.centroid.lat,
                s.centroid.lon,
            ])?;
        }
        for b in &buildings.buildings {
            stmt.execute(params![
                "building",
                b.id.to_string(),
                b.address,
                format!("{} · {}", b.suburb, b.building_type.label()),
                b.centroid.lat,
                b.centroid.lon,
            ])?;
        }
        for st in &transit.stops {
            stmt.execute(params![
                "transit",
                st.id,
                st.name,
                transit.line_names(st),
                st.coord.lat,
                st.coord.lon,
            ])?;
        }
        for (i, l) in transit.lines.iter().enumerate() {
            let at = l.midpoint();
            stmt.execute(params!["line", i.to_string(), l.label(), l.description, at.lat, at.lon])?;
        }
        for lm in landmarks {
            stmt.execute(params![
                "landmark",
                lm.id,
                lm.name,
                lm.category,
                lm.lat,
                lm.lon,
            ])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// Fast in-memory offline search across suburbs, buildings, transit stops, landmarks, and user pins.
pub fn search_in_memory(
    query: &str,
    suburbs: &SuburbLayer,
    buildings: &BuildingLayer,
    transit: &TransitNetwork,
    landmarks: &[LandmarkDef],
    pins: &[UserPin],
    limit: usize,
) -> Vec<SearchHit> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Vec::new();
    }

    let mut scored: Vec<(u8, SearchHit)> = Vec::new();
    let tokens: Vec<&str> = q.split_whitespace().collect();
    // Weakest match: every word appears somewhere, in any order ("42 napier fitzroy").
    let has_all_words = |haystack: String| -> Option<u8> {
        let lower = haystack.to_lowercase();
        (tokens.len() > 1 && tokens.iter().all(|t| lower.contains(t))).then_some(3)
    };

    let rank = |haystack: &str| -> Option<u8> {
        let lower = haystack.to_lowercase();
        if lower == q {
            Some(0)
        } else if lower.starts_with(&q) {
            Some(1)
        } else if lower.contains(&q) {
            Some(2)
        } else {
            None
        }
    };

    for s in &suburbs.suburbs {
        let hay = format!("{} {} {}", s.name, s.postcode, s.lga);
        if let Some(r) = rank(&s.name)
            .or_else(|| rank(&hay).map(|v| v + 2))
            .or_else(|| has_all_words(hay))
        {
            scored.push((
                r,
                SearchHit {
                    kind: SearchResultKind::Suburb,
                    ref_id: s.id.clone(),
                    title: s.name.clone(),
                    subtitle: s.place_line(),
                    coord: s.centroid,
                },
            ));
        }
    }

    for lm in landmarks {
        if let Some(r) = rank(&lm.name).or_else(|| has_all_words(format!("{} {}", lm.name, lm.category))) {
            scored.push((
                r + 1,
                SearchHit {
                    kind: SearchResultKind::Landmark,
                    ref_id: lm.id.clone(),
                    title: lm.name.clone(),
                    subtitle: lm.category.clone(),
                    coord: lm.coord(),
                },
            ));
        }
    }

    for (i, l) in transit.lines.iter().enumerate() {
        // "246", "bus 246" and "clifton hill bus" all find the line; numbers match from the start.
        let label = l.label();
        let by_number = rank(&l.short).filter(|r| *r < 2);
        if let Some(r) = by_number
            .or_else(|| rank(&label))
            .or_else(|| rank(&l.description).map(|r| r + 1))
            .or_else(|| has_all_words(format!("{label} {}", l.description)))
        {
            scored.push((
                r,
                SearchHit {
                    kind: SearchResultKind::TransitLine,
                    ref_id: i.to_string(),
                    title: label,
                    subtitle: l.description.clone(),
                    coord: l.midpoint(),
                },
            ));
        }
    }

    for st in &transit.stops {
        if let Some(r) = rank(&st.name).or_else(|| has_all_words(format!("{} {}", st.name, transit.line_names(st)))) {
            scored.push((
                r + 1,
                SearchHit {
                    kind: SearchResultKind::TransitStop,
                    ref_id: st.id.clone(),
                    title: st.name.clone(),
                    subtitle: transit.line_names(st),
                    coord: st.coord,
                },
            ));
        }
    }

    for p in pins {
        if let Some(r) = rank(&p.title).or_else(|| has_all_words(format!("{} {}", p.title, p.notes))) {
            scored.push((
                r,
                SearchHit {
                    kind: SearchResultKind::UserPin,
                    ref_id: p.id.clone(),
                    title: p.title.clone(),
                    subtitle: p.notes.clone(),
                    coord: p.coord,
                },
            ));
        }
    }

    let mut found: Vec<(u8, usize)> = buildings
        .buildings
        .par_iter()
        .enumerate()
        .filter_map(|(i, b)| {
            rank(&b.address)
                .or_else(|| has_all_words(format!("{} {}", b.address, b.suburb)))
                .map(|r| (r, i))
        })
        .collect();
    found.sort_unstable();
    for (r, i) in found.into_iter().take(limit) {
        let b = &buildings.buildings[i];
        scored.push((
            r + 2,
            SearchHit {
                kind: SearchResultKind::Building,
                ref_id: b.id.to_string(),
                title: b.address.clone(),
                subtitle: format!("{} · {}", b.suburb, b.building_type.label()),
                coord: b.centroid,
            },
        ));
    }

    scored.sort_by_key(|(r, _)| *r);
    scored.into_iter().take(limit).map(|(_, h)| h).collect()
}

/// Query SQLite FTS5 index directly when available.
pub fn search_fts_db(conn: &Connection, query: &str, limit: usize) -> Result<Vec<SearchHit>> {
    let clean: String = query
        .chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace())
        .collect();
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let fts_query = trimmed
        .split_whitespace()
        .map(|tok| format!("{tok}*"))
        .collect::<Vec<_>>()
        .join(" ");

    let mut stmt = conn.prepare(
        "SELECT kind, ref_id, title, subtitle, lat, lon FROM search_fts WHERE search_fts MATCH ?1 LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![fts_query, limit as i64], |r| {
        let kind_s: String = r.get(0)?;
        let kind = match kind_s.as_str() {
            "suburb" => SearchResultKind::Suburb,
            "building" => SearchResultKind::Building,
            "transit" => SearchResultKind::TransitStop,
            "line" => SearchResultKind::TransitLine,
            "landmark" => SearchResultKind::Landmark,
            _ => SearchResultKind::UserPin,
        };
        Ok(SearchHit {
            kind,
            ref_id: r.get(1)?,
            title: r.get(2)?,
            subtitle: r.get(3)?,
            coord: LatLon::new(r.get(4)?, r.get(5)?),
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buildings::generate_melbourne_baseline_buildings;
    use crate::suburbs::build_melbourne_suburbs;

    #[test]
    fn words_match_in_any_order_and_across_fields() {
        let suburbs = build_melbourne_suburbs();
        let transit = TransitNetwork::build_melbourne_default();
        let mut buildings = generate_melbourne_baseline_buildings(&suburbs, &transit);
        buildings.buildings[0].address = "42 Napier Street".into();
        buildings.buildings[0].suburb = "Fitzroy".into();
        let find = |q: &str| search_in_memory(q, &suburbs, &buildings, &transit, &[], &[], 50);
        for q in ["42 napier fitzroy", "fitzroy napier 42"] {
            assert!(find(q).iter().any(|h| h.title == "42 Napier Street"), "{q}");
        }
        assert!(find("napier zzz").is_empty());
        assert_eq!(find("fitzroy")[0].title, "Fitzroy");
    }
}
