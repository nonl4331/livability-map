//! What a module can work with: the region, its streets, and downloads shared between modules.

use crate::{Remarks, Values};
use crate::sources::dem::Terrain;
use crate::sources::population;
use crate::sources::reach::LineReach;
use anyhow::{Context, Result, anyhow, ensure};
use livability_engine::buildings::BuildingLayer;
use livability_engine::geo::LatLon;
use livability_engine::metrics::{MetricColumn, MetricStore, Outline};
use livability_engine::routing::TransitNetwork;
use livability_engine::streets::{Field, Link, StreetGraph};
use livability_engine::suburbs::SuburbLayer;
use livability_engine::timetable::WALK_M_PER_MIN;
use livability_ingest::PoliteHttpClient;
use livability_ingest::cache::CachedResponse;
use livability_ingest::osm_extract::EXTRACT_URL;
use livability_ingest::places::{Places, read_places};
use rayon::prelude::*;
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, OnceLock};

/// Distances further than this are all "too far".
pub const FAR_M: f32 = 8_000.0;

/// A door to measure from: a building, or one of a suburb's typical addresses.
#[derive(Clone, Copy)]
pub struct Spot {
    pub at: LatLon,
    pub link: Link,
    pub storeys: u8,
    pub suburb: Option<usize>,
    /// Modelled road noise in dB.
    pub road_db: f32,
}

/// Said of suburbs whose buildings are not on the map.
const STREETS: &str = "measured along its streets";

/// A download several modules use, with the date of its oldest part.
type Shared<T> = OnceLock<Result<(T, Option<i64>), String>>;

/// Editions that never change say nothing about how current a figure is.
const FIXED_EDITION_DAYS: i64 = 700;

pub struct Inputs<'a> {
    client: &'a PoliteHttpClient,
    pub suburbs: &'a SuburbLayer,
    pub buildings: &'a BuildingLayer,
    pub network: &'a TransitNetwork,
    pub streets: &'a StreetGraph,
    /// Metrics worked out so far, for modules that build on others.
    pub(crate) done: MetricStore,
    /// When their data was fetched, and the streets and timetable of the region itself.
    pub(crate) dates: HashMap<&'static str, i64>,
    pub(crate) region_date: Option<i64>,
    /// Outlines to draw on the map, by metric.
    pub(crate) shapes: Mutex<Vec<(&'static str, Vec<Outline>)>>,
    /// What the module at work has to report, and the date of its oldest download.
    pub(crate) notes: Mutex<Vec<String>>,
    pub(crate) oldest: Mutex<Option<i64>>,
    samples: Vec<Vec<Spot>>,
    /// Buildings of each suburb.
    homes: Vec<Vec<u32>>,
    places: Shared<Places>,
    terrain: Shared<Terrain>,
    reach: Shared<LineReach>,
    people: Shared<population::Population>,
}

impl<'a> Inputs<'a> {
    pub fn new(
        client: &'a PoliteHttpClient,
        suburbs: &'a SuburbLayer,
        buildings: &'a BuildingLayer,
        network: &'a TransitNetwork,
        streets: &'a StreetGraph,
    ) -> Self {
        let samples = suburbs
            .suburbs
            .par_iter()
            .enumerate()
            .map(|(i, s)| {
                let at = |&at: &LatLon| Spot {
                    at,
                    link: streets.link(at),
                    storeys: 2,
                    suburb: Some(i),
                    road_db: s.avg_noise_db,
                };
                s.samples.iter().map(at).collect()
            })
            .collect();
        let mut homes = vec![Vec::new(); suburbs.len()];
        for (b, s) in buildings.parent_suburb_indices.iter().enumerate() {
            if let Some(s) = s {
                homes[*s].push(b as u32);
            }
        }
        Self {
            client,
            suburbs,
            buildings,
            network,
            streets,
            done: MetricStore::default(),
            dates: HashMap::new(),
            region_date: None,
            shapes: Mutex::default(),
            notes: Mutex::default(),
            oldest: Mutex::default(),
            samples,
            homes,
            places: OnceLock::new(),
            terrain: OnceLock::new(),
            reach: OnceLock::new(),
            people: OnceLock::new(),
        }
    }

    fn shared<'b, T>(&'b self, slot: &'b Shared<T>, make: impl FnOnce() -> Result<T>) -> Result<&'b T> {
        let made = slot.get_or_init(|| {
            let before = lock(&self.oldest).take();
            let made = make().map_err(|e| format!("{e:#}"));
            let date = std::mem::replace(&mut *lock(&self.oldest), before);
            made.map(|v| (v, date))
        });
        let (value, date) = made.as_ref().map_err(|e| anyhow!("{e}"))?;
        self.count_date(*date);
        Ok(value)
    }

    /// The module at work uses data from this date.
    fn count_date(&self, date: Option<i64>) {
        let mut oldest = lock(&self.oldest);
        *oldest = oldest.into_iter().chain(date).min();
    }

    /// Figures of an earlier module.
    pub fn figures(&self, id: &str) -> Result<&MetricColumn> {
        self.count_date(self.dates.get(id).copied());
        self.done.get(id).with_context(|| format!("it needs the '{id}' figures"))
    }

    /// Download a file, or take it from the cache. `sign` is text that only the real thing has near its
    /// start, such as a column name. Anything else is an error page and is not kept.
    pub fn fetch(&self, url: &str, days: i64, sign: &str) -> Result<CachedResponse> {
        self.ask(url, None, days, sign)
    }

    /// A form request. The address must differ for each `body`, since answers are kept by address.
    pub fn post(&self, url: &str, body: &str, days: i64, sign: &str) -> Result<CachedResponse> {
        self.ask(url, Some(body), days, sign)
    }

    fn ask(&self, url: &str, body: Option<&str>, days: i64, sign: &str) -> Result<CachedResponse> {
        let (response, trouble) = self.client.fetch_checked(url, body, days * 86_400, &|b| is_the_real_thing(b, sign))?;
        if let Some(trouble) = trouble {
            let date = chrono::DateTime::from_timestamp(response.fetched_at, 0).unwrap_or_default().format("%-d %b %Y");
            self.note(format!("used the copy from {date}, because a newer one was not to be had ({trouble})"));
        }
        self.count_date(Some(response.fetched_at).filter(|_| days < FIXED_EDITION_DAYS));
        Ok(response)
    }

    /// Tell the user something about this module's data. Shown after the sync.
    pub fn note(&self, text: String) {
        let mut notes = lock(&self.notes);
        if !notes.contains(&text) {
            notes.push(text);
        }
    }

    pub fn places(&self) -> Result<&Places> {
        self.shared(&self.places, || read_places(&self.fetch(EXTRACT_URL, 21, "OSMHeader")?.bytes))
    }

    pub fn terrain(&self) -> Result<&Terrain> {
        self.shared(&self.terrain, || Terrain::fetch(self))
    }

    /// Lines within a walk of every street corner.
    pub fn reach(&self) -> Result<&LineReach> {
        self.shared(&self.reach, || {
            self.count_date(self.region_date);
            Ok(LineReach::new(self.network, self.streets))
        })
    }

    /// Where people live.
    pub fn people(&self) -> Result<&population::Population> {
        self.shared(&self.people, || population::read(self))
    }

    /// Have outlines drawn on the map. They are kept under the name of a metric and go with it.
    pub fn draw(&self, metric: &'static str, outlines: Vec<Outline>) {
        lock(&self.shapes).push((metric, outlines));
    }

    pub fn building(&self, i: usize) -> Spot {
        let b = &self.buildings.buildings[i];
        Spot {
            at: b.centroid,
            link: self.buildings.link_of(i).unwrap_or(Link::NONE),
            storeys: b.levels,
            suburb: self.buildings.parent_suburb_indices.get(i).copied().flatten(),
            road_db: b.arterial_noise_db,
        }
    }

    /// Every suburb's typical addresses.
    pub fn samples(&self) -> &[Vec<Spot>] {
        &self.samples
    }

    /// One number per suburb from numbers per building. Suburbs with few or no buildings on the map
    /// get `other` instead, usually from points along their streets.
    pub fn by_suburb(&self, buildings: &[f32], sum_up: fn(Vec<f32>) -> f32, other: impl Fn(usize) -> f32 + Sync) -> (Vec<f32>, Remarks) {
        const ENOUGH: usize = 30;
        self.count_date(self.region_date);
        let own = |i: usize| {
            if self.homes[i].len() >= ENOUGH {
                let all = self.homes[i].iter().map(|&b| buildings[b as usize]).collect();
                (sum_up_if_most(all, sum_up), None)
            } else { (other(i), Some((i as u32, STREETS.to_owned()))) }
        };
        let (values, remarks): (Vec<f32>, Vec<_>) = (0..self.homes.len()).into_par_iter().map(own).unzip();
        (values, remarks.into_iter().flatten().collect())
    }

    /// Measure every building, and every suburb by its median building or address.
    pub fn measure(&self, id: &'static str, vintage: impl Into<String>, f: impl Fn(&Spot) -> f32 + Sync) -> Values {
        self.measure_with(id, vintage, f, median)
    }

    /// The same, with the suburb's mean instead: right for shares and yes-or-no values.
    pub fn measure_mean(&self, id: &'static str, vintage: impl Into<String>, f: impl Fn(&Spot) -> f32 + Sync) -> Values {
        self.measure_with(id, vintage, f, mean)
    }

    fn measure_with(
        &self,
        id: &'static str,
        vintage: impl Into<String>,
        f: impl Fn(&Spot) -> f32 + Sync,
        sum_up: fn(Vec<f32>) -> f32,
    ) -> Values {
        let buildings: Vec<f32> =
            (0..self.buildings.len()).into_par_iter().with_min_len(512).map(|i| f(&self.building(i))).collect();
        let (suburbs, remarks) = self.by_suburb(&buildings, sum_up, |i| sum_up_if_most(self.samples[i].iter().map(&f).collect(), sum_up));
        Values { id, vintage: vintage.into(), suburbs, buildings, remarks }
    }

    /// Walking times to the nearest of some places, each with the radius of its entrances.
    pub fn walks_to(&self, places: impl IntoIterator<Item = (LatLon, f32)>) -> Field {
        self.streets.walk_field(places.into_iter().enumerate().flat_map(|(i, (at, radius))| {
            self.streets.entrances(at, radius).into_iter().map(move |(n, m)| (n, m / WALK_M_PER_MIN, i as u32))
        }))
    }
}

/// Metres on foot from a door to what `field` was spread from, up to [`FAR_M`].
pub fn walk_m(field: &Field, spot: &Spot) -> f32 {
    if spot.link == Link::NONE {
        return f32::NAN;
    }
    (field.at(spot.link, 1.0 / WALK_M_PER_MIN).0 * WALK_M_PER_MIN).min(FAR_M)
}

/// Tell data from web pages and error messages that arrive in its place.
fn is_the_real_thing(answer: &[u8], sign: &str) -> Result<()> {
    let start = &answer[..answer.len().min(65_536)];
    let shown = || String::from_utf8_lossy(&start[..start.len().min(120)]).trim().to_owned();
    ensure!(start.windows(sign.len()).any(|w| w == sign.as_bytes()), "this is not the data: '{}'", shown());
    Ok(())
}

/// The value, also when another thread stopped while holding it.
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A few places do not speak for the rest: nothing, if fewer than half have a value.
fn sum_up_if_most(values: Vec<f32>, sum_up: fn(Vec<f32>) -> f32) -> f32 {
    let known = values.iter().filter(|v| v.is_finite()).count();
    if known * 2 < values.len() { f32::NAN } else { sum_up(values) }
}

/// Average of those that are known.
pub fn mean(mut v: Vec<f32>) -> f32 {
    v.retain(|x| x.is_finite());
    if v.is_empty() { f32::NAN } else { v.iter().sum::<f32>() / v.len() as f32 }
}

/// Middle value of those that are known.
pub fn median(mut v: Vec<f32>) -> f32 {
    v.retain(|x| x.is_finite());
    if v.is_empty() {
        return f32::NAN;
    }
    v.sort_by(f32::total_cmp);
    v[v.len() / 2]
}

/// A walk in everyday words.
pub fn walk_words(m: f32) -> String {
    if m >= FAR_M { "more than 8 km away".into() } else { format!("about {:.0} min on foot", (m / WALK_M_PER_MIN).max(1.0)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_pages_are_told_from_data() {
        let geo = "\"features\"";
        for bad in ["", "\u{feff}<!DOCTYPE html>", "{\n  \"error\" : {\"code\": 500}}", "Service Unavailable", r#"{"success":false}"#] {
            assert!(is_the_real_thing(bad.as_bytes(), geo).is_err(), "{bad}");
            assert!(is_the_real_thing(bad.as_bytes(), "PK\u{3}\u{4}").is_err(), "{bad}");
        }
        assert!(is_the_real_thing(br#"{"type":"FeatureCollection","features":[]}"#, geo).is_ok());
        assert!(is_the_real_thing(b"PK\x03\x04rest", "PK\u{3}\u{4}").is_ok());
    }

    #[test]
    fn median_ignores_gaps() {
        assert_eq!(median(vec![3.0, f32::NAN, 1.0, 2.0]), 2.0);
        assert!(sum_up_if_most(vec![5.0, f32::NAN, f32::NAN], median).is_nan());
        assert_eq!(sum_up_if_most(vec![5.0, f32::NAN], median), 5.0);
        assert!(median(vec![f32::NAN]).is_nan() && median(Vec::new()).is_nan());
    }
}
