//! Replays the weather-route and best-departure flows (`flows::routing::run`, `flows::departures::run`)
//! from the cached land tiles and a frozen forecast, timing each phase, so a change to the router can be
//! measured and its results compared (see `design/perf/`).
//!
//! `cargo run --release -p isomar-core --example routebench -- <SYNTH|name|R11|R12|R14|R20> [lat0 lon0 lat1 lon1] [route|window|both]`
//!
//! - `SYNTH` is a 100% self-contained, deterministic Pacific Mexico benchmark (no external weather
//!   or tile cache needed) covering direct routing, multi-leg anchorage+hold+bailout routing, and a
//!   3-day Best Departure scan over a synthetic 0.25° 7-day `WeatherStore` (wind, gusts, waves, currents).
//!
//! - `BENCH_CACHE`: the folder holding `weather/` (default `testdata/bench-weather`, a copy of the cache
//!   taken on 2026-11-02; the cache prunes old runs, so the numbers must come from the same files).
//! - `BENCH_NOW` (RFC 3339, default 2026-11-02T12:00:00Z), `BENCH_DAYS` (3), `BENCH_STEP_H` (3),
//!   `BENCH_REPEAT` (explores of the single route, 2).
//!
//! R20 (Camaret to Audierne, through the Raz de Sein) adds a made-up tidal race there
//! (`currents::synthetic`, 6 kn at springs, the flood strongest two hours after `BENCH_NOW`): the
//! case for the router's currents (`BENCH_NO_RACE=1` leaves the race out, to compare). With a current,
//! as the app does, the boat may wait for the stream (`BENCH_NO_HOLD=1` not) and the best departures are
//! tried again closer together (`BENCH_NO_REFINE=1` not).
//!
//! Land comes from the tiles in `~/.cache/isomar/tiles` only (the local coast stores are left out).
//! Each run ends with a `result` line: the same line means the same routes.
use chrono::{DateTime, Duration, Utc};
use isomar_core::chart::vtile::{LandTile, TileId, decode, read_cache, tiles_for};
use isomar_core::geo::LatLon;
use isomar_core::routing::isochrone::{self, Bounded, Exploration, StoreEnv};
use isomar_core::routing::land::{DetailedLand, Land, RasterLand};
use isomar_core::routing::passage::{self, DETAIL_RES, SEARCH_MARGINS_DEG, around};
use isomar_core::routing::seaway;
use isomar_core::routing::window::{self, Weights};
use isomar_core::vector::{Bounds, Polygon};
use isomar_core::weather::cache::Cache;
use rayon::prelude::*;
use std::path::PathBuf;
use std::time::Instant;

/// The owner's saved routes the baseline was measured on.
const ROUTES: [(&str, [f64; 4]); 4] = [
    ("R11", [38.6111691348187, -76.4204890756444, 47.6198357299395, -2.78051507312256]),
    ("R12", [53.4582554402235, -3.23625850400205, 53.585021600352, 0.0381608037066883]),
    ("R14", [36.6112727763698, -2.78456256993229, 36.1131839351861, -5.40160885906369]),
    ("R20", [48.282, -4.605, 48.005, -4.535]),
];

/// The made-up race of R20, in the Raz de Sein.
fn raz_de_sein(now: DateTime<Utc>) -> isomar_core::currents::synthetic::Race {
    isomar_core::currents::synthetic::Race { centre: LatLon::new(48.045, -4.735), axis_deg: 15.0, half_width_nm: 1.0, half_length_nm: 3.0, peak_kn: 6.0, flood_at: now + Duration::hours(2) }
}

fn tile_land(ids: Vec<TileId>) -> (Vec<Polygon>, usize) {
    let dir = isomar_core::datadir::cache_dir().join("tiles");
    let loaded: Vec<Option<Polygon>> = ids
        .par_iter()
        .map(|id| {
            let (bytes, _) = read_cache(&dir, id)?;
            let t = decode(&bytes).ok()?;
            Some(LandTile::from_tile(&t).polygon(id))
        })
        .collect();
    let missing = loaded.iter().filter(|l| l.is_none()).count();
    (loaded.into_iter().flatten().collect(), missing)
}

/// As `tiles::land_polygons`.
fn land_polygons(b: Bounds) -> (Vec<Polygon>, usize) {
    let mut ids = tiles_for(&b, 7, 400);
    if ids.len() > 60 {
        ids = tiles_for(&b, 5, 400);
    }
    tile_land(ids)
}

/// As `tiles::detailed_land_polygons`.
fn detailed(b: Bounds) -> (Vec<Polygon>, usize) {
    tile_land(tiles_for(&b, 10, 25))
}

fn ms(t: Instant) -> String {
    format!("{:.0} ms", t.elapsed().as_secs_f64() * 1000.0)
}

/// What an exploration found, to compare runs: arrival time and distance, or where it stopped.
fn summary(ex: &Exploration) -> String {
    match &ex.arrived {
        Some(r) => format!("arrives after {} min, {:.2} nm", r.duration().num_minutes(), r.distance_nm),
        None => match ex.nearest {
            Some(n) => format!("stops {:.2} nm short ({:.4} made good)", n.remaining_nm, n.share_made()),
            None => "nothing".into(),
        },
    }
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let name = a.first().cloned().unwrap_or_else(|| "R14".into());
    if name.eq_ignore_ascii_case("SYNTH") {
        let mode = a.get(1).map(String::as_str).unwrap_or("all");
        run_synth(mode);
        return;
    }
    let (ends, rest) = match ROUTES.iter().find(|(n, _)| *n == name) {
        Some((_, e)) => (*e, &a[1..]),
        None => {
            let n = |i: usize| a.get(i).and_then(|s| s.parse::<f64>().ok()).expect("<name> <lat0> <lon0> <lat1> <lon1>");
            ([n(1), n(2), n(3), n(4)], &a[5.min(a.len())..])
        }
    };
    let (start, dest) = (LatLon::new(ends[0], ends[1]), LatLon::new(ends[2], ends[3]));
    let mode = rest.first().cloned().unwrap_or_else(|| "both".into());
    let env_f = |k: &str, d: f64| std::env::var(k).ok().and_then(|s| s.parse().ok()).unwrap_or(d);
    let now: DateTime<Utc> = DateTime::parse_from_rfc3339(&std::env::var("BENCH_NOW").unwrap_or_else(|_| "2026-11-02T12:00:00Z".into())).expect("BENCH_NOW").with_timezone(&Utc);
    let cache_root = std::env::var("BENCH_CACHE").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata/bench-weather")));
    let total = Instant::now();

    // passage_area
    let t = Instant::now();
    let direct = start.distance_nm(&dest);
    let mut found = None;
    for (i, m) in SEARCH_MARGINS_DEG.into_iter().enumerate() {
        let wide = around(&[start, dest], m);
        let (polys, _) = land_polygons(wide);
        if let Some(path) = seaway::sea_path(wide, &polys, start, dest, 1_000_000) {
            found = Some((i, path));
            break;
        }
    }
    let (area, sea_nm, path) = match found {
        Some((i, path)) => {
            let nm: f64 = path.windows(2).map(|w| w[0].distance_nm(&w[1])).sum();
            let mut reach = path.clone();
            if passage::is_detour(nm, direct)
                && let Some((from, to)) = passage::offshore(&path)
            {
                let wider = around(&[start, dest], passage::wider_margin(i));
                let (polys, _) = land_polygons(wider);
                if let Some(w) = seaway::sea_ways(wider, &polys, from, to, 1_000_000) {
                    reach.extend([LatLon::new(w.corridor.min_lat, w.corridor.min_lon), LatLon::new(w.corridor.max_lat, w.corridor.max_lon)]);
                }
            }
            let nm = nm.max(direct);
            (around(&reach, passage::area_margin_deg(nm)), nm, path)
        }
        None => (around(&[start, dest], passage::area_margin_deg(direct)), direct, Vec::new()),
    };
    println!("{name}: {direct:.0} nm direct, {sea_nm:.0} by water; area {:.1}x{:.1} deg", area.width(), area.height());
    println!("  passage_area     {}", ms(t));

    // prepare_land
    let t = Instant::now();
    let (polys, mut missing) = land_polygons(area);
    let res = passage::land_resolution(sea_nm);
    let mut detail = Vec::new();
    for p in [start, dest] {
        let db = passage::detail_bounds(p);
        let (dp, m) = detailed(db);
        missing += m;
        detail.push((db, dp));
    }
    let mut land = DetailedLand::new(RasterLand::from_polygons(area, res, &polys, 1), detail.iter().map(|(db, p)| RasterLand::from_polygons(*db, DETAIL_RES, p, 1)).collect());
    let mut cuts = 0;
    for _ in 0..6 {
        if path.len() < 2 {
            break;
        }
        let Some(cb) = land.cut_area(&path) else { break };
        let (dp, m) = detailed(cb);
        missing += m;
        land.detail.push(RasterLand::from_polygons(cb, DETAIL_RES, &dp, 1));
        cuts += 1;
    }
    let (cols, rows, _) = land.base.grid();
    println!("  prepare_land     {} ({cols}x{rows} cells at {res}, {cuts} cuts, {missing} tiles missing)", ms(t));
    let ts = Instant::now();
    let _f = land.seaway(dest);
    println!("  one seaway field {}", ms(ts));

    // The forecast, as the app has it loaded.
    let t = Instant::now();
    let (store, files) = Cache::new(&cache_root).load(now, Duration::hours(72));
    let store = store.within(&area);
    let range = store.wind_range_in(Some(&area));
    println!("  forecast load    {} ({files} files from {})", ms(t), cache_root.display());
    let polar = isomar_core::routing::library::current();
    let mut settings = passage::settings_for_distance(sea_nm);
    let raced = isomar_core::currents::synthetic::WithRace { env: &StoreEnv(&store), race: raz_de_sein(now) };
    let base: &dyn isochrone::Environment = if name == "R20" && std::env::var_os("BENCH_NO_RACE").is_none() { &raced } else { &StoreEnv(&store) };
    let env = Bounded { env: base, bounds: area };
    // As `flows::currents::tide_settings`: with a current, holds, and shorter legs where it is strong.
    let peak = passage::peak_current_kn(&env, &path, now, 13.0);
    if isochrone::Environment::has_currents(&env) {
        passage::for_currents(&mut settings, sea_nm, peak);
        settings.allow_hold = std::env::var_os("BENCH_NO_HOLD").is_none();
        println!("  currents         peak {peak:.1} kn along the way, legs of {} min, holds {}", settings.step_minutes, if settings.allow_hold { "on" } else { "off" });
    }
    let bench_weights = match std::env::var("BENCH_WEIGHTS").ok().as_deref() {
        Some("fastest") => Some(("fastest", Weights::fastest())),
        Some("comfortable") => Some(("comfortable", Weights::comfortable())),
        Some("sailing") => Some(("sailing", Weights::sailing())),
        _ => None,
    };
    if let Some((label, w)) = &bench_weights {
        settings.weights = Some(w.clone());
        println!("  weights          {label}");
    }
    let mut result = Vec::new();

    if mode == "route" || mode == "both" {
        for rep in 0..env_f("BENCH_REPEAT", 2.0) as usize {
            let t = Instant::now();
            match isochrone::explore(start, dest, now, &polar, &env, &land, &settings, None) {
                Ok(ex) => {
                    let cost_note = match (&ex.arrived, &bench_weights) {
                        (Some(r), Some((_, w))) => {
                            let st = isomar_core::routing::stats::Stats::of(&r.nodes);
                            let m = window::measure(&r.nodes, &st, &env, w, now);
                            format!(", cost {:.1}h", window::cost(&m, w))
                        }
                        _ => String::new(),
                    };
                    println!("  explore #{rep}       {} ({} fronts, {} tree nodes, widest {}, {}{})", ms(t), ex.fronts.len(), ex.tree.len(), ex.fronts.iter().map(Vec::len).max().unwrap_or(0), summary(&ex), cost_note);
                    if rep == 0 {
                        result.push(format!("{}{}", summary(&ex), cost_note));
                    }
                }
                Err(e) => println!("  explore #{rep}       {} failed: {e}", ms(t)),
            }
        }
    }
    if mode == "window" || mode == "both" {
        let latest = range.map(|(_, hi)| hi - Duration::minutes(((sea_nm / 8.0).min(24.0) * 60.0) as i64));
        let deps = window::departures(now, env_f("BENCH_DAYS", 3.0) * 24.0, env_f("BENCH_STEP_H", 3.0), latest);
        let t = Instant::now();
        match window::scan(start, dest, &deps, &polar, &env, &land, &settings, &Weights::comfortable(), None) {
            Ok(mut scan) => {
                let ranked = scan.ranked();
                let best = ranked.first().map(|&i| scan.candidates[i].depart.format("%d %H:%M").to_string()).unwrap_or_default();
                println!("  window scan      {} ({} departures, {} with a passage, best {best})", ms(t), deps.len(), ranked.len());
                // As `flows::departures`: where a stream decides it, the best departures again, closer together.
                if peak >= window::REFINE_PEAK_KN && std::env::var_os("BENCH_NO_REFINE").is_none() {
                    let t = Instant::now();
                    let mut added = 0;
                    for (top, hours) in window::REFINE {
                        let tried: Vec<_> = scan.candidates.iter().map(|c| c.depart).collect();
                        let costs: Vec<_> = scan.candidates.iter().map(|c| c.passage().map(|p| p.cost)).collect();
                        let more = window::around_best(&tried, &costs, top, hours, now, latest);
                        added += more.len();
                        if let Ok(extra) = window::scan_since(now, start, dest, &more, &polar, &env, &land, &settings, &Weights::comfortable(), None) {
                            scan = scan.merge(extra);
                        }
                    }
                    println!("  refine           {} ({added} more departures)", ms(t));
                }
                let ranked = scan.ranked();
                let best = ranked.first().map(|&i| scan.candidates[i].depart.format("%d %H:%M").to_string()).unwrap_or_default();
                let stamp = |t: DateTime<Utc>| if t.format("%M").to_string() == "00" { t.format("%d%H").to_string() } else { t.format("%d%H%M").to_string() };
                let costs: Vec<String> = ranked.iter().take(10).map(|&i| format!("{}:{:.1}", stamp(scan.candidates[i].depart), scan.candidates[i].passage().map_or(0.0, |p| p.cost))).collect();
                result.push(format!("best {best}, ten best {}", costs.join(" ")));
            }
            Err(e) => println!("  window scan      {} failed: {e}", ms(t)),
        }
    }
    println!("  total            {}", ms(total));
    println!("  result           {}", result.join("; "));
}

/// Self-contained deterministic Pacific Mexico routing benchmark (zero external files).
/// `mode` can be `"all"` (default) or `"land"` (only benchmarks `DetailedLand` + `mask_shallows` + `seaway`).
fn run_synth(mode: &str) {
    use chrono::TimeZone;
    use isomar_core::chart::grid::Grid;
    use isomar_core::routing::multileg::{Bailout, LegPlan, Stopover, explore_route_legs};
    use isomar_core::weather::model::{Field, Param};
    use isomar_core::weather::store::WeatherStore;
    use std::sync::Arc;

    let total = Instant::now();
    let t0 = Utc.with_ymd_and_hms(2026, 11, 15, 12, 0, 0).unwrap();
    let start = LatLon::new(24.05, -109.75); // East of La Paz / Cerralvo Channel
    let mid = LatLon::new(22.90, -109.75); // Cabo San Lucas anchorage stopover
    let bailout_pos = LatLon::new(21.65, -106.65); // Islas Marias bailout refuge
    let dest = LatLon::new(20.65, -105.55); // Banderas Bay
    let area = Bounds { min_lon: -112.0, max_lon: -103.5, min_lat: 18.5, max_lat: 26.5 };

    // Synthetic coastline + island polygons so RasterLand/DetailedLand do real obstacle checks.
    let poly = |pts: &[(f64, f64)]| Polygon { rings: vec![pts.iter().map(|&(lon, lat)| [lon, lat]).collect()] };
    let land_polys = vec![
        // Southern Baja peninsula
        poly(&[(-111.5, 26.0), (-110.2, 24.6), (-110.0, 23.0), (-110.2, 22.85), (-111.5, 24.0), (-111.5, 26.0)]),
        // Isla Cerralvo
        poly(&[(-109.95, 24.35), (-109.82, 24.35), (-109.82, 24.15), (-109.95, 24.15), (-109.95, 24.35)]),
        // Islas Marias
        poly(&[(-106.60, 21.70), (-106.45, 21.70), (-106.45, 21.45), (-106.60, 21.45), (-106.60, 21.70)]),
        // Mainland Mexico east shore
        poly(&[(-105.2, 22.5), (-103.5, 22.5), (-103.5, 19.5), (-105.4, 20.4), (-105.2, 22.5)]),
    ];

    let t = Instant::now();
    let sea_nm = start.distance_nm(&dest);
    let res = passage::land_resolution(sea_nm);
    let t_base = Instant::now();
    let mut base = RasterLand::from_polygons(area, res, &land_polys, 1);
    let base_ms = t_base.elapsed().as_secs_f64() * 1000.0;
    let t_det = Instant::now();
    let mut detail: Vec<RasterLand> = [start, mid, bailout_pos, dest]
        .into_iter()
        .map(|p| RasterLand::from_polygons(passage::detail_bounds(p), DETAIL_RES, &land_polys, 1))
        .collect();
    let detail_ms = t_det.elapsed().as_secs_f64() * 1000.0;
    if mode.eq_ignore_ascii_case("land") {
        // Synthetic GEBCO-like bathymetry grid (~0.02° spacing) to measure `mask_shallows`.
        let (bdx, bdy) = (0.02, 0.02);
        let bcols = ((area.max_lon - area.min_lon) / bdx).ceil() as usize + 1;
        let brows = ((area.max_lat - area.min_lat) / bdy).ceil() as usize + 1;
        let bdata = vec![-250.0f32; bcols * brows];
        let bathy = vec![Arc::new(Grid { ncols: bcols, nrows: brows, xll: area.min_lon, yll: area.min_lat, dx: bdx, dy: bdy, data: bdata })];
        let t_sh = Instant::now();
        base.mask_shallows(&bathy, 3.0);
        for d in &mut detail {
            d.mask_shallows(&bathy, 3.0);
        }
        let sh_ms = t_sh.elapsed().as_secs_f64() * 1000.0;
        let land = DetailedLand::new(base, detail);
        let (cols, rows, _) = land.base.grid();
        let t_s1 = Instant::now();
        let _ = land.seaway(dest);
        let s1_ms = t_s1.elapsed().as_secs_f64() * 1000.0;
        let t_s2 = Instant::now();
        let _ = land.seaway(start);
        let s2_ms = t_s2.elapsed().as_secs_f64() * 1000.0;
        let t_warm = Instant::now();
        let _ = land.seaway(dest);
        let _ = land.seaway(start);
        let warm_us = t_warm.elapsed().as_secs_f64() * 1_000_000.0;
        println!("SYNTH land breakdown ({cols}x{rows} base at {res}, {} detail masks at {DETAIL_RES}):", land.detail.len());
        println!("  base raster      {base_ms:.1} ms");
        println!("  detail rasters   {detail_ms:.1} ms");
        println!("  mask_shallows    {sh_ms:.1} ms (1 bathy grid {bcols}x{brows})");
        println!("  seaway(dest)     {s1_ms:.1} ms (cold)");
        println!("  seaway(start)    {s2_ms:.1} ms (cold)");
        println!("  seaway warm      {warm_us:.1} us (both cached)");
        println!("  cold total       {:.1} ms", base_ms + detail_ms + sh_ms + s1_ms + s2_ms);
        return;
    }
    let land = DetailedLand::new(base, detail);
    let (cols, rows, _) = land.base.grid();
    println!("SYNTH: {sea_nm:.0} nm direct; area {:.1}x{:.1} deg", area.width(), area.height());
    println!("  prepare_land     {} ({cols}x{rows} cells at {res}, base {base_ms:.0} ms + detail {detail_ms:.0} ms)", ms(t));

    // Synthetic 0.25° 7-day (168h, 3h step) WeatherStore with spatially/temporally varying wind, gusts, waves, currents.
    let t = Instant::now();
    let (dx, dy) = (0.25, 0.25);
    let ncols = ((area.max_lon - area.min_lon) / dx).ceil() as usize + 1;
    let nrows = ((area.max_lat - area.min_lat) / dy).ceil() as usize + 1;
    let mut store = WeatherStore::new();
    for h in (0..=168).step_by(3) {
        let time = t0 + Duration::hours(h as i64);
        let phase = (h as f64 / 36.0) * std::f64::consts::TAU;
        let mut wu = Vec::with_capacity(ncols * nrows);
        let mut wv = Vec::with_capacity(ncols * nrows);
        let mut gust = Vec::with_capacity(ncols * nrows);
        let mut wave = Vec::with_capacity(ncols * nrows);
        let mut cu = Vec::with_capacity(ncols * nrows);
        let mut cv = Vec::with_capacity(ncols * nrows);
        for r in 0..nrows {
            let lat = area.min_lat + (nrows - 1 - r) as f64 * dy;
            for c in 0..ncols {
                let lon = area.min_lon + c as f64 * dx;
                // NW trade wind ~12-22 kn with a brief 28 kn trough around h=36..54.
                let trough = (-((h as f64 - 45.0) / 10.0).powi(2)).exp();
                let base_kn = 13.0 + 3.5 * (phase + (lat - 22.0) * 0.35 + (lon + 108.0) * 0.2).sin() + 14.0 * trough;
                let dir_rad = (315.0 + 25.0 * (phase * 0.5 + (lon + 108.0) * 0.15).cos()).to_radians();
                let ms_speed = (base_kn / 1.943_844) as f32;
                wu.push(-ms_speed * dir_rad.sin() as f32);
                wv.push(-ms_speed * dir_rad.cos() as f32);
                gust.push(ms_speed * 1.25);
                wave.push((0.8 + (base_kn as f32 - 10.0).max(0.0) * 0.11).clamp(0.5, 4.0));
                cu.push((0.25 * (phase + lat * 0.5).sin()) as f32);
                cv.push((-0.20 * (phase + lon * 0.4).cos()) as f32);
            }
        }
        let mk = |param, data| Field {
            param,
            time,
            run: Some(t0),
            grid: Grid { ncols, nrows, xll: area.min_lon, yll: area.min_lat, dx, dy, data },
        };
        store.add(mk(Param::WindU, wu));
        store.add(mk(Param::WindV, wv));
        store.add(mk(Param::Gust, gust));
        store.add(mk(Param::WaveHeight, wave));
        store.add(mk(Param::CurrentU, cu));
        store.add(mk(Param::CurrentV, cv));
    }
    println!("  synth weather    {} ({}x{} grid, 57 steps, 6 params)", ms(t), ncols, nrows);

    let polar = isomar_core::routing::library::current();
    let mut settings = passage::settings_for_distance(sea_nm);
    settings.weights = Some(Weights::comfortable());
    let env = Bounded { env: &StoreEnv(&store), bounds: area };
    let mut sig = Vec::new();

    // 1. Direct single-leg route (3 repeats for stable timing)
    let reps = std::env::var("BENCH_REPEAT").ok().and_then(|s| s.parse().ok()).unwrap_or(3usize);
    let mut direct_times = Vec::new();
    for rep in 0..reps {
        let t = Instant::now();
        let ex = isochrone::explore(start, dest, t0, &polar, &env, &land, &settings, None).expect("direct explore");
        let elapsed = t.elapsed().as_secs_f64() * 1000.0;
        direct_times.push(elapsed);
        if rep == 0 {
            sig.push(format!("direct: {}", summary(&ex)));
            println!("  direct #0        {:.0} ms ({} fronts, {} nodes, {})", elapsed, ex.fronts.len(), ex.tree.len(), summary(&ex));
        }
    }
    direct_times.sort_by(f64::total_cmp);
    println!("  direct median    {:.0} ms (min {:.0} ms, max {:.0} ms)", direct_times[direct_times.len() / 2], direct_times[0], direct_times[direct_times.len() - 1]);

    // 2. Multi-leg passage with anchorage wait + 24h weather hold + conditional bailout
    let legs = vec![
        LegPlan {
            from: start,
            to: mid,
            stop_after: Some(Stopover { name: "Cabo".into(), pos: mid, wait_hours: 12.0, max_hold_hours: 24.0 }),
            bailouts: vec![],
        },
        LegPlan {
            from: mid,
            to: dest,
            stop_after: None,
            bailouts: vec![Bailout { name: "Marias".into(), pos: bailout_pos, max_hold_hours: 24.0 }],
        },
    ];
    let t = Instant::now();
    let multi = explore_route_legs(&legs, t0, &polar, &env, &land, &settings, None).expect("multileg explore");
    let multi_ms = t.elapsed().as_secs_f64() * 1000.0;
    sig.push(format!("multileg: {}", summary(&multi)));
    println!("  multileg         {:.0} ms ({} fronts, {} nodes, {})", multi_ms, multi.fronts.len(), multi.tree.len(), summary(&multi));

    // 3. Best Departure 3-day scan (3h step = 25 departures)
    let deps = window::departures(t0, 72.0, 3.0, Some(t0 + Duration::hours(144)));
    let t = Instant::now();
    let scan = window::scan(start, dest, &deps, &polar, &env, &land, &settings, &Weights::comfortable(), None).expect("window scan");
    let scan_ms = t.elapsed().as_secs_f64() * 1000.0;
    let ranked = scan.ranked();
    let best = ranked.first().map(|&i| scan.candidates[i].depart.format("%d %H:%M").to_string()).unwrap_or_default();
    sig.push(format!("window: best {best} ({}/{})", ranked.len(), deps.len()));
    println!("  window scan      {:.0} ms ({} departures, best {best})", scan_ms, deps.len());
    println!("  total            {}", ms(total));
    println!("  result           {}", sig.join("; "));
}
