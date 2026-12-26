//! Reads the published PTV timetable (GTFS) into the compact form the app routes on.
//!
//! The download is one zip holding a zip per mode. Every stop time in Victoria is in there, so the
//! big tables are streamed and only each line's trips on one normal weekday near Melbourne are kept.

use anyhow::{Context, Result, bail};
use chrono::{Datelike, Days, NaiveDate, Weekday};
use livability_engine::geo::LatLon;
use livability_engine::routing::{TransitMode, TransitStop};
use livability_engine::timetable::{Timetable, TransitLine, TripPattern, WINDOW_TICKS, build_patterns};
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Cursor, Read};

pub const GTFS_URL: &str = "https://data.ptv.vic.gov.au/downloads/gtfs.zip";
/// Stops and lines are kept inside this box, which is the area of the OpenStreetMap extract.
fn in_area(p: LatLon) -> bool {
    (-38.03..=-37.52).contains(&p.lat) && (144.67..=145.31).contains(&p.lon)
}

const FEEDS: [(&str, TransitMode); 3] =
    [("2", TransitMode::Train), ("3", TransitMode::Tram), ("4", TransitMode::Bus)];
/// Drawn paths may be this many metres off the published one.
const SHAPE_TOLERANCE_M: f64 = 12.0;

type Feed<'a> = zip::ZipArchive<Cursor<&'a [u8]>>;

/// One table, with columns looked up by name.
struct Table<R: Read> {
    reader: csv::Reader<R>,
    columns: Vec<String>,
    row: csv::StringRecord,
}

impl<R: Read> Table<R> {
    fn new(source: R) -> Result<Self> {
        let mut reader = csv::ReaderBuilder::new().buffer_capacity(1 << 18).flexible(true).from_reader(source);
        let columns = reader
            .headers()?
            .iter()
            .map(|h| h.trim_start_matches('\u{feff}').trim_matches('"').to_string())
            .collect();
        Ok(Self { reader, columns, row: csv::StringRecord::new() })
    }

    fn col(&self, name: &str) -> Result<usize> {
        self.columns.iter().position(|c| c == name).with_context(|| format!("timetable column {name} is missing"))
    }

    fn next(&mut self) -> Result<Option<&csv::StringRecord>> {
        Ok(if self.reader.read_record(&mut self.row)? { Some(&self.row) } else { None })
    }
}

/// Rows of a small table as `[value; N]` for the named columns.
fn rows<const N: usize>(feed: &mut Feed, file: &str, columns: [&str; N]) -> Result<Vec<[String; N]>> {
    let mut table = Table::new(feed.by_name(file).with_context(|| format!("{file} is missing"))?)?;
    let mut idx = [0; N];
    for (slot, name) in idx.iter_mut().zip(columns) {
        *slot = table.col(name)?;
    }
    let mut out = Vec::new();
    while let Some(r) = table.next()? {
        out.push(idx.map(|i| r.get(i).unwrap_or("").to_string()));
    }
    Ok(out)
}

struct Trip {
    id: String,
    route: String,
    service: String,
    shape: String,
    direction: bool,
}

/// The small tables of one mode's feed.
struct Index {
    trips: Vec<Trip>,
    /// Route id -> number (the name for trains) and description. Bus routes are listed once per
    /// operator, so several ids can share a number.
    routes: HashMap<String, (String, String)>,
    /// Service id, weekdays run (Monday first), first and last day.
    calendar: Vec<(String, [bool; 7], NaiveDate, NaiveDate)>,
    /// Date -> service id -> added or removed.
    exceptions: HashMap<NaiveDate, HashMap<String, bool>>,
}

fn date(s: &str) -> Result<NaiveDate> {
    NaiveDate::parse_from_str(s.trim(), "%Y%m%d").with_context(|| format!("bad date {s:?} in the timetable"))
}

impl Index {
    fn read(feed: &mut Feed, mode: TransitMode) -> Result<Self> {
        let trips = rows(feed, "trips.txt", ["trip_id", "route_id", "service_id", "shape_id", "direction_id"])?
            .into_iter()
            // Buses standing in for trains during works are listed as train routes ending "-R:".
            .filter(|[_, route, ..]| !route.ends_with("-R:"))
            .map(|[id, route, service, shape, dir]| Trip { id, route, service, shape, direction: dir == "1" })
            .collect();
        let calendar = rows(
            feed,
            "calendar.txt",
            [
                "service_id", "monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday",
                "start_date", "end_date",
            ],
        )?
        .into_iter()
        .map(|r| {
            let days = std::array::from_fn(|i| r[i + 1] == "1");
            Ok((r[0].clone(), days, date(&r[8])?, date(&r[9])?))
        })
        .collect::<Result<_>>()?;
        let mut exceptions: HashMap<NaiveDate, HashMap<String, bool>> = HashMap::new();
        for [service, day, kind] in rows(feed, "calendar_dates.txt", ["service_id", "date", "exception_type"])? {
            exceptions.entry(date(&day)?).or_default().insert(service, kind == "1");
        }
        let routes = rows(feed, "routes.txt", ["route_id", "route_short_name", "route_long_name"])?
            .into_iter()
            .map(|[id, short, long]| {
                let (short, long) = (short.trim().to_string(), long.trim().to_string());
                let short = if mode == TransitMode::Train || short.is_empty() { long.clone() } else { short };
                (id, (short, long))
            })
            .collect();
        Ok(Self { trips, routes, calendar, exceptions })
    }

    fn last_day(&self) -> Option<NaiveDate> {
        self.calendar.iter().map(|c| c.3).max()
    }

    fn services_on(&self, day: NaiveDate) -> HashSet<&str> {
        let weekday = day.weekday().num_days_from_monday() as usize;
        let mut on: HashSet<&str> = self
            .calendar
            .iter()
            .filter(|(_, days, from, to)| days[weekday] && (*from..=*to).contains(&day))
            .map(|(id, ..)| id.as_str())
            .collect();
        for (id, added) in self.exceptions.get(&day).into_iter().flatten() {
            if *added { on.insert(id) } else { on.remove(id.as_str()) };
        }
        on
    }
}

/// A normal midweek day for each line of a feed, by the line's short name.
///
/// Lines are judged one by one because a published timetable is rarely complete on any single day:
/// when operators change, one drops out before the next one's trips are listed, and school holidays
/// thin out others. So for each line: take the Tuesdays to Thursdays on which the most operators
/// are listed (on at least three days), and of those the one with the median number of trips.
fn typical_days(index: &Index) -> HashMap<&str, NaiveDate> {
    let first = index.calendar.iter().map(|c| c.2).min();
    let last = index.last_day();
    let days: Vec<NaiveDate> = first
        .into_iter()
        .flat_map(|d| d.iter_days())
        .take_while(|d| last.is_some_and(|l| *d <= l))
        .take(400)
        .filter(|d| matches!(d.weekday(), Weekday::Tue | Weekday::Wed | Weekday::Thu))
        .collect();
    let mut trips: HashMap<(&str, &str), usize> = HashMap::new();
    for t in &index.trips {
        *trips.entry((&t.route, &t.service)).or_default() += 1;
    }
    // Line -> (operators listed, trips, day) for each day it runs.
    let mut seen: HashMap<&str, Vec<(usize, usize, NaiveDate)>> = HashMap::new();
    for &day in &days {
        let on = index.services_on(day);
        let mut today: HashMap<&str, (HashSet<&str>, usize)> = HashMap::new();
        for ((route, service), n) in &trips {
            if on.contains(service)
                && let Some((short, _)) = index.routes.get(*route)
            {
                let entry = today.entry(short).or_default();
                entry.0.insert(route);
                entry.1 += n;
            }
        }
        for (short, (operators, n)) in today {
            seen.entry(short).or_default().push((operators.len(), n, day));
        }
    }
    seen.into_iter()
        .map(|(short, mut list)| {
            list.sort_unstable();
            let common = |n: usize| list.iter().filter(|d| d.0 == n).count() >= 3;
            let most = list.iter().map(|d| d.0).filter(|&n| common(n)).max();
            if let Some(most) = most {
                list.retain(|d| d.0 == most);
            }
            let median = list[(list.len() - 1) / 2].1;
            (short, list.iter().find(|d| d.1 == median).expect("median comes from the list").2)
        })
        .collect()
}

/// `HH:MM:SS` in tenths of a minute; hours may pass 24.
fn ticks(s: &str) -> Option<u16> {
    let mut parts = s.trim().splitn(3, ':').map(|p| p.parse::<u32>().ok());
    let (h, m, sec) = (parts.next()??, parts.next()??, parts.next()??);
    u16::try_from(h * 600 + m * 10 + sec / 6).ok()
}

#[derive(Clone, Copy)]
struct Call {
    seq: u32,
    stop: u32,
    arr: u16,
    dep: u16,
    board: bool,
    alight: bool,
}

struct ModeData {
    stops: Vec<TransitStop>,
    lines: Vec<TransitLine>,
    patterns: Vec<TripPattern>,
}

fn read_mode(feed: &mut Feed, index: &Index, mode: TransitMode) -> Result<ModeData> {
    // --- Stops: platforms are folded into their station.
    let columns = ["stop_id", "stop_name", "stop_lat", "stop_lon", "parent_station"];
    let raw = rows(feed, "stops.txt", columns)?;
    // Optional in the format, so a feed without it is still read.
    let boarding: HashMap<String, String> = rows(feed, "stops.txt", ["stop_id", "wheelchair_boarding"])
        .map(|r| r.into_iter().map(|[id, v]| (id, v)).collect())
        .unwrap_or_default();
    let step_free = |id: &str| match boarding.get(id).map(|v| v.trim()) {
        Some("1") => Some(true),
        Some("2") => Some(false),
        _ => None,
    };
    let mut stops: Vec<TransitStop> = Vec::new();
    let mut by_id: HashMap<&str, u32> = HashMap::new();
    for [id, name, lat, lon, parent] in &raw {
        let (Ok(lat), Ok(lon)) = (lat.trim().parse(), lon.trim().parse()) else { continue };
        let coord = LatLon::new(lat, lon);
        if parent.is_empty() && in_area(coord) {
            by_id.insert(id, stops.len() as u32);
            stops.push(TransitStop {
                id: format!("{}:{id}", mode.label().to_lowercase()),
                name: name.trim().replace(" Railway Station", " Station"),
                mode,
                lines: Vec::new(),
                coord,
                step_free: step_free(id),
            });
        }
    }
    let folded: Vec<(&str, u32)> = raw
        .iter()
        .filter_map(|[id, _, _, _, parent]| by_id.get(parent.as_str()).map(|&s| (id.as_str(), s)))
        .collect();
    for &(id, s) in &folded {
        // A station counts if any of its platforms does.
        let known = &mut stops[s as usize].step_free;
        *known = match (*known, step_free(id)) {
            (Some(true), _) | (_, Some(true)) => Some(true),
            (a, b) => a.or(b),
        };
    }
    by_id.extend(folded);

    // --- Trips running on each line's typical day, and when they call at those stops.
    let days = typical_days(index);
    let running: HashMap<NaiveDate, HashSet<&str>> =
        days.values().map(|&d| (d, index.services_on(d))).collect();
    let runs = |t: &Trip| {
        let day = index.routes.get(&t.route).and_then(|(short, _)| days.get(short.as_str()));
        day.is_some_and(|d| running[d].contains(t.service.as_str()))
    };
    let trips: Vec<&Trip> = index.trips.iter().filter(|t| runs(t)).collect();
    let trip_no: HashMap<&str, usize> = trips.iter().enumerate().map(|(i, t)| (t.id.as_str(), i)).collect();
    let mut calls: Vec<Vec<Call>> = vec![Vec::new(); trips.len()];
    {
        let mut table = Table::new(feed.by_name("stop_times.txt").context("stop_times.txt is missing")?)?;
        let [trip, arr, dep, stop, seq, pickup, drop] = {
            let c = |n| table.col(n);
            [
                c("trip_id")?, c("arrival_time")?, c("departure_time")?, c("stop_id")?, c("stop_sequence")?,
                c("pickup_type")?, c("drop_off_type")?,
            ]
        };
        // A trip's rows come together, so most rows need no lookup.
        let (mut last_id, mut last_no) = (String::new(), None);
        while let Some(r) = table.next()? {
            let id = r.get(trip).unwrap_or("");
            if id != last_id {
                last_no = trip_no.get(id).copied();
                last_id.clear();
                last_id.push_str(id);
            }
            let Some(no) = last_no else { continue };
            let field = |i: usize| r.get(i).unwrap_or("");
            let (Some(&stop), Some(arr), Some(dep)) =
                (by_id.get(field(stop)), ticks(field(arr)), ticks(field(dep)))
            else {
                continue;
            };
            calls[no].push(Call {
                seq: field(seq).parse().unwrap_or(0),
                stop,
                arr,
                dep,
                board: field(pickup) != "1",
                alight: field(drop) != "1",
            });
        }
    }
    for list in &mut calls {
        list.sort_by_key(|c| c.seq);
        // Two platforms of one station in a row count as one call.
        list.dedup_by(|b, a| {
            let same = a.stop == b.stop;
            if same {
                a.dep = a.dep.max(b.dep);
                a.board |= b.board;
                a.alight |= b.alight;
            }
            same
        });
    }

    // --- Lines
    let mut by_line: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (no, t) in trips.iter().enumerate() {
        if calls[no].len() >= 2
            && let Some((short, _)) = index.routes.get(&t.route)
        {
            by_line.entry(short).or_default().push(no);
        }
    }

    let mut lines = Vec::new();
    let mut patterns = Vec::new();
    let mut wanted_shapes: Vec<Vec<&str>> = Vec::new();
    for (short, mut members) in by_line {
        let line = lines.len() as u32;
        // The same trip can be listed under two operators around a contract change.
        let mut seen = HashSet::new();
        members.retain(|&no| {
            seen.insert(calls[no].iter().map(|c| (c.stop, c.arr, c.dep)).collect::<Vec<_>>())
        });

        let mut descriptions: HashMap<&str, usize> = HashMap::new();
        let mut shapes: HashMap<&str, (usize, bool)> = HashMap::new();
        let mut inbound = 0usize;
        for &no in &members {
            *descriptions.entry(&index.routes[&trips[no].route].1).or_default() += 1;
            shapes.entry(&trips[no].shape).or_insert((0, trips[no].direction)).0 += 1;
            inbound += usize::from(trips[no].direction);
            for c in calls[no].iter().filter(|c| c.board) {
                let at = &mut stops[c.stop as usize].lines;
                if !at.contains(&line) {
                    at.push(line);
                }
            }
        }
        let description = descriptions.into_iter().max_by_key(|(d, n)| (*n, *d)).map_or("", |d| d.0);
        // Draw one direction, leaving out variants that hardly ever run.
        let main_direction = inbound * 2 > members.len();
        let in_direction = if main_direction { inbound } else { members.len() - inbound };
        wanted_shapes.push(
            shapes
                .into_iter()
                .filter(|(id, (n, dir))| !id.is_empty() && *dir == main_direction && n * 12 >= in_direction)
                .map(|(id, _)| id)
                .collect(),
        );
        lines.push(TransitLine {
            mode,
            short: short.to_string(),
            description: if mode == TransitMode::Train { String::new() } else { description.to_string() },
            peak_gap_min: typical_gap(&members, &trips, &calls, 7 * 600, 9 * 600),
            day_gap_min: typical_gap(&members, &trips, &calls, 10 * 600, 15 * 600),
            night_gap_min: typical_gap(&members, &trips, &calls, 21 * 600, 24 * 600),
            shapes: Vec::new(),
        });

        type Key = (Vec<u32>, Vec<bool>, Vec<bool>);
        let mut same_stops: BTreeMap<Key, Vec<Vec<(u16, u16)>>> = BTreeMap::new();
        for &no in &members {
            let c = &calls[no];
            if c.last().is_some_and(|l| l.arr < WINDOW_TICKS.0) || c[0].dep > WINDOW_TICKS.1 {
                continue;
            }
            let key = (
                c.iter().map(|c| c.stop).collect(),
                c.iter().map(|c| c.board).collect(),
                c.iter().map(|c| c.alight).collect(),
            );
            same_stops.entry(key).or_default().push(c.iter().map(|c| (c.arr, c.dep)).collect());
        }
        for ((s, board, alight), t) in same_stops {
            patterns.extend(build_patterns(line, &s, &board, &alight, t));
        }
    }

    let paths = read_shapes(feed, &wanted_shapes)?;
    for (line, ids) in lines.iter_mut().zip(&wanted_shapes) {
        line.shapes = ids.iter().flat_map(|id| paths.get(*id).cloned().unwrap_or_default()).collect();
    }
    Ok(ModeData { stops, lines, patterns })
}

/// Minutes between services from `from` to `to`, at the line's best-served stop and direction.
fn typical_gap(members: &[usize], trips: &[&Trip], calls: &[Vec<Call>], from: u16, to: u16) -> Option<f32> {
    let mut at: HashMap<(u32, bool), u32> = HashMap::new();
    for &no in members {
        for c in calls[no].iter().filter(|c| c.board && (from..to).contains(&c.dep)) {
            *at.entry((c.stop, trips[no].direction)).or_default() += 1;
        }
    }
    let most = at.into_values().max()?;
    Some(f32::from(to - from) / 10.0 / most as f32)
}

/// Published paths of the wanted shapes, cut at the edge of the area and thinned out.
fn read_shapes(feed: &mut Feed, wanted: &[Vec<&str>]) -> Result<HashMap<String, Vec<Vec<LatLon>>>> {
    let mut points: HashMap<&str, Vec<(u32, LatLon)>> =
        wanted.iter().flatten().map(|id| (*id, Vec::new())).collect();
    let mut table = Table::new(feed.by_name("shapes.txt").context("shapes.txt is missing")?)?;
    let (id, lat, lon, seq) = (
        table.col("shape_id")?,
        table.col("shape_pt_lat")?,
        table.col("shape_pt_lon")?,
        table.col("shape_pt_sequence")?,
    );
    while let Some(r) = table.next()? {
        let Some(list) = r.get(id).and_then(|i| points.get_mut(i)) else { continue };
        let num = |i: usize| r.get(i).and_then(|v| v.trim().parse::<f64>().ok());
        if let (Some(lat), Some(lon), Some(seq)) = (num(lat), num(lon), num(seq)) {
            list.push((seq as u32, LatLon::new(lat, lon)));
        }
    }
    Ok(points
        .into_par_iter()
        .map(|(id, mut pts)| {
            pts.sort_by_key(|p| p.0);
            let paths = pts
                .split(|p| !in_area(p.1))
                .filter(|run| run.len() >= 2)
                .map(|run| simplify(&run.iter().map(|p| p.1).collect::<Vec<_>>()))
                .collect();
            (id.to_string(), paths)
        })
        .collect())
}

/// Douglas-Peucker line simplification.
fn simplify(path: &[LatLon]) -> Vec<LatLon> {
    path.iter().zip(simplify_mask(path, SHAPE_TOLERANCE_M)).filter(|(_, k)| *k).map(|(p, _)| *p).collect()
}

/// Which points to keep for the line to stay within `tolerance_m` of the original.
pub(crate) fn simplify_mask(path: &[LatLon], tolerance_m: f64) -> Vec<bool> {
    let mut keep = vec![false; path.len()];
    let mut todo = if path.is_empty() { Vec::new() } else { vec![(0, path.len() - 1)] };
    while let Some((a, b)) = todo.pop() {
        (keep[a], keep[b]) = (true, true);
        let far = (a + 1..b)
            .map(|i| (off_line_m(path[i], path[a], path[b]), i))
            .max_by(|x, y| x.0.total_cmp(&y.0));
        if let Some((d, i)) = far
            && d > tolerance_m
        {
            todo.extend([(a, i), (i, b)]);
        }
    }
    keep
}

fn off_line_m(p: LatLon, a: LatLon, b: LatLon) -> f64 {
    let xy = |q: LatLon| ((q.lon - a.lon) * 87_830.0, (q.lat - a.lat) * 111_195.0);
    let ((px, py), (bx, by)) = (xy(p), xy(b));
    let len2 = bx * bx + by * by;
    let t = if len2 > 0.0 { ((px * bx + py * by) / len2).clamp(0.0, 1.0) } else { 0.0 };
    (px - t * bx).hypot(py - t * by)
}

/// Route numbers in counting order, then names.
fn line_order(l: &TransitLine) -> (u32, String) {
    let digits: String = l.short.chars().take_while(char::is_ascii_digit).collect();
    (digits.parse().unwrap_or(u32::MAX), l.short.clone())
}

pub fn read_timetable(zip_bytes: &[u8]) -> Result<Timetable> {
    let files: Vec<Vec<u8>> = FEEDS
        .par_iter()
        .map(|(folder, _)| {
            let mut outer = zip::ZipArchive::new(Cursor::new(zip_bytes)).context("the timetable is not a zip")?;
            let mut file = outer
                .by_name(&format!("{folder}/google_transit.zip"))
                .with_context(|| format!("the timetable has no folder {folder}"))?;
            let mut buf = Vec::new();
            file.read_to_end(&mut buf)?;
            Ok(buf)
        })
        .collect::<Result<_>>()?;
    let open = |bytes| zip::ZipArchive::new(Cursor::new(bytes)).context("a mode's timetable is not a zip");
    let indexes: Vec<Index> =
        files.par_iter().zip(FEEDS).map(|(f, (_, m))| Index::read(&mut open(f.as_slice())?, m)).collect::<Result<_>>()?;
    let last = indexes.iter().filter_map(Index::last_day).min().context("the timetable has no calendar")?;
    let modes: Vec<ModeData> = files
        .par_iter()
        .zip(&indexes)
        .zip(FEEDS)
        .map(|((f, index), (_, mode))| {
            read_mode(&mut open(f.as_slice())?, index, mode)
                .with_context(|| format!("reading the {} timetable", mode.label().to_lowercase()))
        })
        .collect::<Result<_>>()?;

    let mut out = Timetable {
        valid_until: (last + Days::new(1)).and_hms_opt(0, 0, 0).expect("midnight exists").and_utc().timestamp(),
        stops: Vec::new(),
        lines: Vec::new(),
        patterns: Vec::new(),
    };
    for m in modes {
        if m.lines.is_empty() || m.patterns.is_empty() {
            bail!("the timetable has no weekday morning services for one of the modes");
        }
        // Sort lines, then drop stops nothing calls at.
        let mut order: Vec<usize> = (0..m.lines.len()).collect();
        order.sort_by_cached_key(|&i| line_order(&m.lines[i]));
        let line_base = out.lines.len() as u32;
        let mut new_line = vec![0u32; order.len()];
        for (new, &old) in order.iter().enumerate() {
            new_line[old] = line_base + new as u32;
            out.lines.push(m.lines[old].clone());
        }
        let mut used = vec![false; m.stops.len()];
        m.patterns.iter().flat_map(|p| &p.stops).for_each(|&s| used[s as usize] = true);
        let mut new_stop = vec![0u32; m.stops.len()];
        for (i, mut s) in m.stops.into_iter().enumerate() {
            if used[i] || !s.lines.is_empty() {
                new_stop[i] = out.stops.len() as u32;
                s.lines.iter_mut().for_each(|l| *l = new_line[*l as usize]);
                s.lines.sort_unstable();
                out.stops.push(s);
            }
        }
        for mut p in m.patterns {
            p.line = new_line[p.line as usize];
            p.stops.iter_mut().for_each(|s| *s = new_stop[*s as usize]);
            out.patterns.push(p);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn zip_of(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut z = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, data) in files {
            z.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
            z.write_all(data).unwrap();
        }
        z.finish().unwrap().into_inner()
    }

    /// One line from `a` to `b` at 8:00, run by two operators until the 14th and by one after that.
    fn feed(short: &str) -> Vec<u8> {
        let stops = "\u{feff}stop_id,stop_name,stop_lat,stop_lon,parent_station\r\n\
            \"st\",\"Station, North\",\"-37.80\",\"144.96\",\"\"\r\n\"p1\",\"Platform 1\",\"-37.80\",\"144.96\",\"st\"\r\n\
            \"b\",\"B\",\"-37.82\",\"144.97\",\"\"\r\n\"far\",\"Geelong\",\"-38.15\",\"144.36\",\"\"\r\n";
        let routes = format!(
            "route_id,route_short_name,route_long_name\r\nr1,{short},North - South\r\nr2,{short},North - South\r\nx-R:,Replacement Bus,North\r\n"
        );
        let trips = "trip_id,route_id,service_id,shape_id,direction_id\r\nt1,r1,wk,s,0\r\nt2,r2,old,s,0\r\nt3,x-R:,wk,s,0\r\nt4,r2,old,s,0\r\n";
        let cal = "service_id,monday,tuesday,wednesday,thursday,friday,saturday,sunday,start_date,end_date\r\n\
            wk,1,1,1,1,1,0,0,20270105,20270131\r\nold,1,1,1,1,1,0,0,20270105,20270114\r\n";
        let except = "service_id,date,exception_type\r\nwk,20270105,2\r\n";
        let mut times = String::from("trip_id,arrival_time,departure_time,stop_id,stop_sequence,pickup_type,drop_off_type\r\n");
        for t in ["t1", "t2", "t3"] {
            times += &format!("{t},08:00:00,08:01:00,p1,1,0,1\r\n{t},08:12:30,08:12:30,b,2,1,0\r\n{t},09:30:00,09:30:00,far,3,1,0\r\n");
        }
        times += "t4,08:20:00,08:20:00,p1,1,0,1\r\nt4,08:32:00,08:32:00,b,2,1,0\r\n";
        let shapes = "shape_id,shape_pt_lat,shape_pt_lon,shape_pt_sequence\r\ns,-37.80,144.96,1\r\ns,-37.81,144.965,2\r\ns,-37.82,144.97,3\r\ns,-38.15,144.36,4\r\n";
        zip_of(&[
            ("stops.txt", stops.as_bytes()),
            ("routes.txt", routes.as_bytes()),
            ("trips.txt", trips.as_bytes()),
            ("calendar.txt", cal.as_bytes()),
            ("calendar_dates.txt", except.as_bytes()),
            ("stop_times.txt", times.as_bytes()),
            ("shapes.txt", shapes.as_bytes()),
        ])
    }

    #[test]
    fn reads_nested_feeds_and_merges_operators() {
        let (train, tram, bus) = (feed("North"), feed("96"), feed("246"));
        let zip = zip_of(&[
            ("2/google_transit.zip", &train),
            ("3/google_transit.zip", &tram),
            ("4/google_transit.zip", &bus),
        ]);
        let t = read_timetable(&zip).unwrap();
        let labels: Vec<String> = t.lines.iter().map(TransitLine::label).collect();
        assert_eq!(labels, ["North - South", "Tram 96", "Bus 246"]);
        // Platforms fold into the station, the far stop is dropped, the duplicate trip merged,
        // and the second operator's own trip kept although it is missing on most days.
        assert_eq!(t.stops.len(), 6);
        assert_eq!(t.stops[0].name, "Station, North");
        assert_eq!(t.patterns.len(), 3);
        let p = &t.patterns[2];
        assert_eq!((p.trips(), p.arr.as_slice(), p.dep.as_slice()), (2, &[4800, 4925, 5000, 5120][..], &[4810, 4925, 5000, 5120][..]));
        assert_eq!((p.can_board.as_slice(), p.can_alight.as_slice()), (&[true, false][..], &[false, true][..]));
        assert_eq!(t.stops[4].lines, [2]);
        assert!(t.stops[5].lines.is_empty());
        assert_eq!(t.lines[2].shapes, vec![vec![LatLon::new(-37.80, 144.96), LatLon::new(-37.82, 144.97)]]);
        assert!(read_timetable(b"not a zip").is_err());
    }
}
