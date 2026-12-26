//! Downloads the map kept on this computer. Protomaps publishes the world's OpenStreetMap as one
//! file meant for cutting out the part one needs; only that part is read, with range requests.

use anyhow::{Context, Result, bail, ensure};
use flate2::read::GzDecoder;
use livability_engine::geo::TileCoord;
use livability_engine::offline_map::{create, describe, store_tile, wanted_tiles};
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

const BUILDS: &str = "https://build-metadata.protomaps.dev/builds.json";
const HOST: &str = "https://build.protomaps.com";
/// Read across gaps up to this size rather than ask again, and at most this much at once.
const GAP: u64 = 256 * 1024;
const CHUNK: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entry {
    id: u64,
    /// Tiles in a row that share this data. Zero for a pointer to another directory.
    run: u64,
    len: u64,
    at: u64,
}

/// Position on the Hilbert curve that orders a PMTiles file.
fn tile_id(c: TileCoord) -> u64 {
    let before = ((1u64 << (2 * c.z)) - 1) / 3;
    let (mut x, mut y) = (i64::from(c.x), i64::from(c.y));
    let (mut d, mut s) = (0u64, (1i64 << c.z) / 2);
    while s > 0 {
        let (rx, ry) = (u64::from(x & s != 0), u64::from(y & s != 0));
        d += (s * s) as u64 * ((3 * rx) ^ ry);
        if ry == 0 {
            if rx == 1 {
                (x, y) = (s - 1 - x, s - 1 - y);
            }
            (x, y) = (y, x);
        }
        s /= 2;
    }
    before + d
}

fn varint(b: &mut &[u8]) -> Result<u64> {
    let mut out = 0u64;
    for shift in (0..64).step_by(7) {
        let (&first, rest) = b.split_first().context("the map's index ends early")?;
        *b = rest;
        out |= u64::from(first & 0x7f) << shift;
        if first < 0x80 {
            return Ok(out);
        }
    }
    bail!("the map's index is damaged")
}

fn directory(gz: &[u8]) -> Result<Vec<Entry>> {
    let mut raw = Vec::new();
    GzDecoder::new(gz).read_to_end(&mut raw).context("unpacking the map's index")?;
    let b = &mut raw.as_slice();
    let n = varint(b)? as usize;
    ensure!(n <= raw.len(), "the map's index is damaged");
    let mut list = vec![Entry { id: 0, run: 0, len: 0, at: 0 }; n];
    let mut id = 0u64;
    for e in &mut list {
        id = id.saturating_add(varint(b)?);
        e.id = id;
    }
    for e in &mut list {
        e.run = varint(b)?;
    }
    for e in &mut list {
        e.len = varint(b)?;
    }
    for i in 0..n {
        let v = varint(b)?;
        list[i].at = match (v, i) {
            (0, 1..) => list[i - 1].at.saturating_add(list[i - 1].len),
            _ => v.checked_sub(1).context("the map's index is damaged")?,
        };
    }
    Ok(list)
}

fn find(dir: &[Entry], id: u64) -> Option<Entry> {
    let e = *dir.get(dir.partition_point(|e| e.id <= id).checked_sub(1)?)?;
    (e.run == 0 || id < e.id + e.run).then_some(e)
}

struct Remote {
    client: reqwest::blocking::Client,
    url: String,
}

impl Remote {
    fn read(&self, at: u64, len: u64) -> Result<Vec<u8>> {
        let mut last = None;
        for wait in [0, 2, 8] {
            std::thread::sleep(Duration::from_secs(wait));
            let ask = || -> Result<Vec<u8>> {
                let range = format!("bytes={at}-{}", at + len - 1);
                let resp = self.client.get(&self.url).header("Range", range).send()?.error_for_status()?;
                // A server that ignores the range would send the whole planet.
                ensure!(resp.status().as_u16() == 206, "the map server does not send parts of a file");
                let bytes = resp.bytes()?.to_vec();
                ensure!(bytes.len() as u64 == len, "the map server sent {} of {len} bytes", bytes.len());
                Ok(bytes)
            };
            match ask() {
                Ok(b) => return Ok(b),
                Err(e) => last = Some(e),
            }
        }
        Err(last.expect("three tries were made"))
    }
}

/// Fetch the newest map into `path`, replacing one that is there once the new one is complete.
/// `progress` gets the bytes done and to do.
pub fn download_offline_map(path: &Path, progress: &dyn Fn(u64, u64)) -> Result<String> {
    let client = reqwest::blocking::Client::builder()
        .user_agent("LivabilityMap/0.1 (+local-offline-personal-tool)")
        .timeout(Duration::from_secs(300))
        .build()?;
    let builds: serde_json::Value = client.get(BUILDS).send()?.error_for_status()?.json()?;
    let build = builds.as_array().and_then(|l| l.iter().filter_map(|b| b["key"].as_str()).max());
    let build = build.context("no map edition is listed")?.to_owned();
    let remote = Remote { client, url: format!("{HOST}/{build}") };

    let head = remote.read(0, 16_384)?;
    ensure!(head.starts_with(b"PMTiles\x03"), "{build} is not a map file this version can read");
    ensure!(head[97..100] == [2, 2, 1], "{build} is packed in an unknown way");
    let number = |i: usize| u64::from_le_bytes(head[i..i + 8].try_into().expect("eight bytes"));
    let (root_at, root_len, leaves_at, data_at) = (number(8), number(16), number(40), number(56));
    let root = directory(head.get(root_at as usize..(root_at + root_len) as usize).context("the index is too long")?)?;

    // Look every tile up, a directory at a time.
    let mut leaves: HashMap<u64, Vec<Entry>> = HashMap::new();
    let mut parts: Vec<(u64, u64, TileCoord)> = Vec::new();
    for c in wanted_tiles() {
        let id = tile_id(c);
        let mut entry = find(&root, id);
        while let Some(e) = entry.filter(|e| e.run == 0) {
            if let std::collections::hash_map::Entry::Vacant(slot) = leaves.entry(e.at) {
                slot.insert(directory(&remote.read(leaves_at + e.at, e.len)?)?);
            }
            entry = find(&leaves[&e.at], id);
        }
        // Empty sea far out has no tile of its own.
        parts.extend(entry.map(|e| (e.at, e.len, c)));
    }
    parts.sort_by_key(|p| (p.0, p.2.z, p.2.x, p.2.y));
    let mut groups: Vec<(u64, u64, Vec<(u64, u64, TileCoord)>)> = Vec::new();
    for p in parts {
        match groups.last_mut() {
            Some((from, to, list)) if p.0 <= *to + GAP && p.0 + p.1 - *from <= CHUNK => {
                *to = (*to).max(p.0 + p.1);
                list.push(p);
            }
            _ => groups.push((p.0, p.0 + p.1, vec![p])),
        }
    }
    let total: u64 = groups.iter().map(|g| g.1 - g.0).sum();

    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let part = path.with_extension("part");
    let _ = std::fs::remove_file(&part);
    let conn = create(&part)?;
    conn.execute_batch("BEGIN")?;
    let (mut done, mut count) = (0, 0);
    for (from, to, list) in groups {
        progress(done, total);
        let bytes = remote.read(data_at + from, to - from)?;
        for (at, len, c) in list {
            store_tile(&conn, c, &bytes[(at - from) as usize..(at - from + len) as usize])?;
            count += 1;
        }
        done += to - from;
    }
    describe(&conn, "source", &format!("Protomaps basemap {build}, © OpenStreetMap contributors, ODbL"))?;
    conn.execute_batch("COMMIT")?;
    drop(conn);
    std::fs::rename(&part, path).with_context(|| format!("putting the map in place at {}", path.display()))?;
    progress(total, total);
    Ok(format!("Stored map: {count} tiles from {build}, {} MB read", total / 1_000_000))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiles_are_numbered_along_the_curve() {
        let ids = [(0, 0, 0), (1, 0, 0), (1, 0, 1), (1, 1, 1), (1, 1, 0), (2, 0, 0)].map(|(z, x, y)| tile_id(TileCoord::new(z, x, y)));
        assert_eq!(ids, [0, 1, 2, 3, 4, 5]);
        assert_eq!(tile_id(TileCoord::new(12, 3423, 1763)), 19_078_479);
    }

    #[test]
    fn the_index_is_read_and_searched() {
        // Two entries: tiles 5 to 7 at 0, and a pointer from tile 9 on, right behind.
        let raw = [2u8, 5, 4, 3, 0, 10, 20, 1, 0];
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut gz, &raw).unwrap();
        let dir = directory(&gz.finish().unwrap()).unwrap();
        assert_eq!(dir[1], Entry { id: 9, run: 0, len: 20, at: 10 });
        assert_eq!((find(&dir, 7), find(&dir, 8), find(&dir, 4)), (Some(dir[0]), None, None));
        assert_eq!(find(&dir, 400), Some(dir[1]));
        assert!(directory(b"nonsense").is_err());
    }
}
