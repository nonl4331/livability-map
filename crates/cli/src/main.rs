use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use livability_engine::buildings::{BuildingLayer, MAX_BUILDINGS, generate_melbourne_baseline_buildings};
use livability_engine::anchors::TravelMode;
use livability_engine::geo::LatLon;
use livability_engine::isochrone::{SurfaceGrid, TimeSurface};
use livability_engine::region::RegionManifest;
use livability_engine::routing::{ModeSet, TransitNetwork};
use livability_engine::scoring::{
    AnchorRoutingCache, ScoreInputs, ScoringProfile, evaluate_buildings, evaluate_suburbs,
};
use livability_engine::storage::{AppPaths, init_region_db, init_user_db};
use livability_engine::suburbs::{SuburbLayer, build_melbourne_suburbs};
use livability_ingest::coordinator::{CoordinatorState, run_worker_once, serve_coordinator};
use livability_ingest::melbourne::import_custom_geojson;
use livability_ingest::map_details::write_map_details;
use livability_ingest::osm_extract::EXTRACT_URL;
use livability_ingest::offline_map::download_offline_map;
use livability_ingest::{PoliteClientConfig, PoliteHttpClient, init_cache_index_db};
use livability_modules::{MODULES, load_metrics, refresh, sync_region};
use livability_ingest::staleness::load_region_freshness;
use std::path::PathBuf;
use std::time::Instant;

#[derive(Parser)]
#[command(name = "livability-cli", about = "Headless CLI for Livability Map (V1)")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Show resolved local paths and Melbourne Region Pack metadata.
    Info,
    /// Initialize local SQLite databases (melbourne.db, user.db, cache_index.sqlite).
    InitDb {
        #[arg(default_value = "melbourne")]
        region: String,
    },
    /// Sync datasets for a region into melbourne.db (offline baseline or polite cached online OSM sync).
    Sync {
        #[arg(default_value = "melbourne")]
        region: String,
        /// Allow polite cached online sync (~250 MB of building files the first time).
        #[arg(long)]
        online: bool,
    },
    /// Download the map kept on this computer: the world roughly, Melbourne in detail.
    OfflineMap,
    /// Add car parks, wetland, building sites and more to that map, from the OpenStreetMap extract.
    MapDetails {
        /// Allow downloading the extract (~95 MB) if it is not cached.
        #[arg(long)]
        online: bool,
    },
    /// List the optional measurements and what they add.
    Modules,
    /// Work out the optional measurements again without syncing the rest.
    Measure {
        /// Only this one, as named by `modules`.
        module: Option<String>,
        /// Allow downloads of anything not cached yet.
        #[arg(long)]
        online: bool,
    },
    /// Print every measurement of every suburb as CSV.
    Export,
    /// Put a file you downloaded yourself into the cache, in place of fetching its address.
    CacheFile {
        #[arg(long)]
        url: String,
        #[arg(long)]
        path: PathBuf,
    },
    /// Inspect dataset freshness & staleness flags from melbourne.db.
    CheckStaleness {
        #[arg(default_value = "melbourne")]
        region: String,
    },
    /// Import a local GeoJSON file into melbourne.db as a custom overlay layer.
    ImportGeojson {
        #[arg(long)]
        id: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        path: PathBuf,
        #[arg(long, default_value = "melbourne")]
        region: String,
    },
    /// Door-to-door weekday morning trip, arriving between 8 and 9 am.
    Commute {
        /// Start as `lat,lon`.
        #[arg(allow_hyphen_values = true)]
        from: String,
        /// Destination as `lat,lon`.
        #[arg(allow_hyphen_values = true)]
        to: String,
        /// How to travel: transit, walk, cycle or drive.
        #[arg(long, default_value = "transit")]
        by: String,
        /// Vehicles to do without, for example `bus,tram`.
        #[arg(long, value_delimiter = ',')]
        without: Vec<String>,
    },
    /// Lines stopping within a walk of a point, with how often they run.
    Lines {
        /// Point as `lat,lon`.
        #[arg(allow_hyphen_values = true)]
        at: String,
        #[arg(long, default_value_t = 600.0)]
        metres: f32,
    },
    /// Benchmark pure-Rust CPU scoring throughput on Melbourne suburbs + buildings + RAPTOR.
    BenchScore,
    /// Run single-binary cooperative coordinator HTTP server (axum + SQLite).
    Coordinator {
        #[arg(long, default_value = "127.0.0.1:8088")]
        bind: String,
        #[arg(long, default_value = "melbourne")]
        region: String,
    },
    /// Run a stateless cooperative worker pass against a coordinator.
    Worker {
        #[arg(long)]
        coordinator: String,
        #[arg(long, default_value = "worker-1")]
        worker_id: String,
        #[arg(long, default_value = "melbourne")]
        region: String,
    },
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    let paths = AppPaths::resolve()?;

    match cli.command {
        Commands::Info => {
            let manifest = RegionManifest::melbourne_default()?;
            let db_path = paths.region_db(&manifest.region.id);
            println!("Data dir:      {}", paths.data_dir.display());
            println!("Region DB:     {} (exists={})", db_path.display(), db_path.exists());
            println!("Basemap cache: {}", paths.region_basemap_cache(&manifest.region.id).display());
            println!("User DB:       {}", paths.user_db.display());
            println!("Cache index:   {}", paths.cache_index_db.display());
            println!(
                "Default pack:  {} ({}) — {} landmarks, {} datasets",
                manifest.region.name,
                manifest.region.id,
                manifest.landmarks.len(),
                manifest.datasets.len()
            );
        }
        Commands::InitDb { region } => {
            paths.ensure_dirs(&region)?;
            let _ = init_region_db(&paths.region_db(&region))?;
            let _ = init_user_db(&paths.user_db)?;
            let _ = init_cache_index_db(&paths.cache_index_db)?;
            println!(
                "Initialized databases for region '{region}' at {}",
                paths.data_dir.display()
            );
        }
        Commands::Sync { region, online } => {
            if region != "melbourne" {
                anyhow::bail!("Unsupported region '{region}' in v1 (supported: melbourne)");
            }
            let t0 = Instant::now();
            let report = sync_region(&paths, online)?;
            println!(
                "Synced region '{}' in {:.2}s: {} suburbs, {} buildings ({} live OSM), {} transit stops",
                report.region_id,
                t0.elapsed().as_secs_f64(),
                report.suburbs_count,
                report.buildings_count,
                report.osm_live_buildings,
                report.transit_stops_count,
            );
            for note in &report.notes {
                println!("  • {note}");
            }
        }
        Commands::OfflineMap => {
            let path = paths.region_offline_map("melbourne");
            let done = download_offline_map(&path, &|done, total| {
                eprint!("\r{} of {} MB", done / 1_000_000, total / 1_000_000);
            })?;
            println!("\n{done}\nSaved {}", path.display());
        }
        Commands::MapDetails { online } => {
            let path = paths.region_map_details("melbourne");
            let config = PoliteClientConfig { offline_mode: !online, timeout_secs: 900, max_retries: 1, ..Default::default() };
            let client = PoliteHttpClient::open(&paths.cache_index_db, &paths.cache_raw_dir, config)?;
            let extract = client.fetch_cached(EXTRACT_URL, None, 21 * 86_400)?;
            println!("{}\nSaved {}", write_map_details(&extract.bytes, &path)?, path.display());
        }
        Commands::Modules => {
            for m in MODULES {
                println!("{:<16} {}\n{:17}{}", m.id, m.name, "", m.about);
                for s in m.metrics {
                    println!("{:17}- {} ({})", "", s.name, s.source);
                }
            }
        }
        Commands::Measure { module, online } => {
            for note in refresh(&paths, online, module.as_deref())? {
                println!("  • {note}");
            }
        }
        Commands::Export => {
            let conn = init_region_db(&paths.region_db("melbourne"))?;
            let suburbs = SuburbLayer::load_from_db(&conn)?;
            let buildings = BuildingLayer::load_from_db(&conn, &suburbs, None, MAX_BUILDINGS)?;
            let metrics = load_metrics(&conn, &buildings, suburbs.len());
            let transit = load_transit(&paths.region_db("melbourne"))?;
            let inputs =
                ScoreInputs { suburbs: &suburbs, buildings: &buildings, transit: &transit, metrics: &metrics, zones: &[] };
            let profiles = ScoringProfile::builtin_presets();
            let scores: Vec<_> = profiles
                .iter()
                .map(|p| evaluate_suburbs(&inputs, p, &AnchorRoutingCache::compute(p, &transit)))
                .collect();
            let ids = metrics.columns().iter().map(|c| c.spec.id.to_owned());
            let header: Vec<String> = ids.chain(profiles.iter().map(|p| format!("score_{}", p.id))).collect();
            println!("suburb,council,{},notes", header.join(","));
            for (i, s) in suburbs.suburbs.iter().enumerate() {
                let values = metrics.columns().iter().map(|c| c.at_suburb(i).map_or(String::new(), |v| format!("{v:.2}")));
                let marks = scores.iter().map(|v| if v[i].is_no_data() { String::new() } else { format!("{:.1}", v[i].score * 100.0) });
                let notes = metrics.columns().iter().filter_map(|c| Some(format!("{}: {}", c.spec.id, c.remark(Some(i))?)));
                let notes = notes.collect::<Vec<_>>().join("; ");
                println!("{},{},{},\"{notes}\"", s.name, s.lga, values.chain(marks).collect::<Vec<_>>().join(","));
            }
        }
        Commands::CacheFile { url, path } => {
            let client = PoliteHttpClient::open(&paths.cache_index_db, &paths.cache_raw_dir, PoliteClientConfig::default())?;
            let bytes = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
            client.put_local_cache_entry(&url, &bytes, None, 180 * 86_400)?;
            println!("Cached {} bytes for {url}", bytes.len());
        }
        Commands::CheckStaleness { region } => {
            let manifest = RegionManifest::melbourne_default()?;
            let db_path = paths.region_db(&region);
            let conn = init_region_db(&db_path)?;
            let records = load_region_freshness(&conn, &manifest)?;
            if records.is_empty() {
                println!("No dataset freshness records yet. Run `livability-cli sync {region}` first.");
            } else {
                println!("{:<16} {:<10} {:>8}  {}", "DATASET", "STATUS", "RECORDS", "DETAIL");
                println!("{}", "-".repeat(72));
                for r in &records {
                    println!(
                        "{:<16} {:<10} {:>8}  {}",
                        r.dataset_id,
                        r.status.short_tag(),
                        r.record_count,
                        r.status.label()
                    );
                }
            }
        }
        Commands::ImportGeojson {
            id,
            name,
            path,
            region,
        } => {
            let conn = init_region_db(&paths.region_db(&region))?;
            let n = import_custom_geojson(&conn, &id, &name, &path)?;
            println!("Imported custom layer '{name}' ({id}) with {n} features into {region}.db");
        }
        Commands::Commute { from, to, by, without } => {
            let transit = load_transit(&paths.region_db("melbourne"))?;
            let mode = TravelMode::all()
                .into_iter()
                .find(|m| m.label().eq_ignore_ascii_case(&by))
                .with_context(|| format!("unknown way to travel '{by}'"))?;
            let skip = |name: &str| without.iter().any(|w| w.eq_ignore_ascii_case(name));
            let using = ModeSet { train: !skip("train"), tram: !skip("tram"), bus: !skip("bus") };
            let to_there = transit.compute_for_mode(parse_point(&to)?, mode, using);
            println!("{}", transit.travel_time_for_mode(&to_there, mode, parse_point(&from)?).summary);
        }
        Commands::Lines { at, metres } => {
            let transit = load_transit(&paths.region_db("melbourne"))?;
            for (l, s, m) in transit.lines_near(parse_point(&at)?, metres) {
                let line = &transit.lines[l];
                println!(
                    "{:<24} {:>4.0} m  {:<34} {} [{}]",
                    line.label(), m, line.frequency_text(), line.description, transit.stops[s].name
                );
            }
        }
        Commands::BenchScore => {
            let mut suburbs = build_melbourne_suburbs();
            let db_path = paths.region_db("melbourne");
            let t_load = Instant::now();
            let transit = load_transit(&db_path)?;
            println!("Timetable and streets loaded: {:.0} ms", t_load.elapsed().as_secs_f64() * 1000.0);
            let t_load = Instant::now();
            let mut buildings = if db_path.exists() {
                let conn = init_region_db(&db_path)?;
                let stored = SuburbLayer::load_from_db(&conn)?;
                if !stored.is_empty() {
                    suburbs = stored;
                }
                let loaded = BuildingLayer::load_from_db(&conn, &suburbs, None, MAX_BUILDINGS)?;
                if loaded.is_empty() {
                    generate_melbourne_baseline_buildings(&suburbs, &transit)
                } else {
                    loaded
                }
            } else {
                generate_melbourne_baseline_buildings(&suburbs, &transit)
            };
            buildings.link_streets(transit.streets());
            println!("Buildings loaded: {:.0} ms", t_load.elapsed().as_secs_f64() * 1000.0);
            let t_grid = Instant::now();
            let grid = SurfaceGrid::new(transit.streets().map(|s| &**s));
            println!("Surface grid {}x{}: {:.0} ms", grid.cols, grid.rows, t_grid.elapsed().as_secs_f64() * 1000.0);
            let profile = ScoringProfile::melbourne_balanced();

            let t_raptor = Instant::now();
            let rcache = AnchorRoutingCache::compute(&profile, &transit);
            let raptor_ms = t_raptor.elapsed().as_secs_f64() * 1000.0;

            let t_surface = Instant::now();
            let surface = TimeSurface::new(&grid, &transit, &rcache.raptors[0], profile.anchors[0].mode);
            let lines: usize = [15.0, 30.0, 45.0, 60.0].iter().map(|m| surface.contour(&grid, *m).len()).sum();
            println!("Travel-time surface, {lines} contour lines: {:.0} ms", t_surface.elapsed().as_secs_f64() * 1000.0);

            let metrics = match db_path.exists() {
                true => load_metrics(&init_region_db(&db_path)?, &buildings, suburbs.len()),
                false => Default::default(),
            };
            println!("Optional measurements: {}", metrics.columns().len());
            let inputs =
                ScoreInputs { suburbs: &suburbs, buildings: &buildings, transit: &transit, metrics: &metrics, zones: &[] };
            let t_sub = Instant::now();
            let sub_scores = evaluate_suburbs(&inputs, &profile, &rcache);
            let sub_ms = t_sub.elapsed().as_secs_f64() * 1000.0;

            let t_bld = Instant::now();
            let bld_scores = evaluate_buildings(&inputs, &profile, &rcache);
            let bld_ms = t_bld.elapsed().as_secs_f64() * 1000.0;

            let t_again = Instant::now();
            let _ = evaluate_buildings(&inputs, &profile, &rcache);
            let again_ms = t_again.elapsed().as_secs_f64() * 1000.0;

            let mean_sub = sub_scores.iter().map(|s| s.score).sum::<f32>() / sub_scores.len() as f32;
            let mean_bld = bld_scores.iter().map(|s| s.score).sum::<f32>() / bld_scores.len() as f32;

            println!(
                "RAPTOR ({} stops, {} lines): {:.3} ms",
                transit.stops.len(),
                transit.lines.len(),
                raptor_ms
            );
            println!(
                "Suburbs ({}): {:.3} ms (mean={:.1}/100)",
                suburbs.len(),
                sub_ms,
                mean_sub * 100.0
            );
            println!(
                "Buildings ({}): {:.3} ms, {:.3} ms after a weight change (mean={:.1}/100)",
                buildings.len(),
                bld_ms,
                again_ms,
                mean_bld * 100.0
            );
        }
        Commands::Coordinator { bind, region } => {
            paths.ensure_dirs(&region)?;
            let state = CoordinatorState::open(
                &paths.cache_index_db,
                paths.region_dir(&region),
                region,
            )?;
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(serve_coordinator(&bind, state))?;
        }
        Commands::Worker {
            coordinator,
            worker_id,
            region,
        } => {
            let mut processed = 0usize;
            while let Some(shard) = run_worker_once(&coordinator, &worker_id, &region)? {
                println!("Worker '{worker_id}' completed shard '{shard}'");
                processed += 1;
            }
            println!("Worker '{worker_id}' finished ({processed} shards completed)");
        }
    }

    Ok(())
}

fn load_transit(db_path: &std::path::Path) -> Result<TransitNetwork> {
    if !db_path.exists() {
        return Ok(TransitNetwork::build_melbourne_default());
    }
    Ok(TransitNetwork::load_or_default(&init_region_db(db_path)?))
}

fn parse_point(s: &str) -> Result<LatLon> {
    let (lat, lon) = s.split_once(',').context("write a point as lat,lon")?;
    Ok(LatLon::new(lat.trim().parse()?, lon.trim().parse()?))
}
