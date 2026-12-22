//! Lightweight Open-Meteo JSON weather backend.
//!
//! Used as the primary backend for DWD ICON Global (whose native GRIB2 feed is on an unstructured
//! icosahedral grid) and as an automatic cropped fallback when GFS, ECMWF IFS, GDPS, or ICON-EU
//! GRIB servers are throttled or unavailable. Downloaded fields are written into the standard GRIB2
//! disk cache (`gribwrite::encode`) so offline reload, cruising-region caching, and routing work
//! identically to native GRIB downloads.

use super::cache::Cache;
use super::download::{DlError, Progress};
use super::gribwrite;
use super::model::{Field, Group, Param};
use super::planner::{Area, Model, Request};
use super::source::Source;
use crate::chart::grid::Grid;
use chrono::{DateTime, Timelike, Utc};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const FORECAST_URL: &str = "https://api.open-meteo.com/v1/forecast";
const MARINE_URL: &str = "https://marine-api.open-meteo.com/v1/marine";
/// Points per HTTP request (Open-Meteo supports up to 1000, but 64 keeps URLs short and progress smooth).
const BATCH_SIZE: usize = 64;
/// Maximum total grid points fetched in one Open-Meteo region request.
const MAX_POINTS: usize = 625;

/// Grid geometry for an Open-Meteo request over `area`: `(snapped_area, res_deg, ncols, nrows)`.
fn grid_geometry(area: &Area) -> (Area, f64, usize, usize) {
    for res in [0.25, 0.5, 1.0, 2.0, 4.0] {
        let snapped = area.snapped(res);
        let ncols = (snapped.width_deg() / res).round().max(1.0) as usize + 1;
        let nrows = (snapped.height_deg() / res).round().max(1.0) as usize + 1;
        if ncols * nrows <= MAX_POINTS || res >= 4.0 {
            return (snapped, res, ncols, nrows);
        }
    }
    unreachable!()
}

/// Returns `(ncols, nrows, batches)` for size estimation in `planner::plan`.
pub fn grid_estimate(area: &Area) -> (usize, usize, usize) {
    let (_, _, ncols, nrows) = grid_geometry(area);
    let total = ncols * nrows;
    let batches = total.div_ceil(BATCH_SIZE).max(1);
    (ncols, nrows, batches)
}

fn cache_model(source: Source) -> Model {
    match source {
        Source::Gfs => Model::Gfs,
        Source::Ifs => Model::Ifs,
        Source::Aifs => Model::Aifs,
        Source::IconGlobal => Model::IconGlobal,
        Source::Gdps => Model::Gdps,
        Source::IconEu => Model::IconEu,
    }
}

fn fnv1a(s: &str) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for b in s.as_bytes() {
        h ^= *b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

fn http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_global(Some(Duration::from_secs(60)))
        .http_status_as_error(false)
        .user_agent("isomar/0.7 (open-source weather router)")
        .build()
        .into()
}

/// Fetches `req` from Open-Meteo (and Marine API if waves are requested), caches the resulting
/// GRIB2 file into `cache`, and returns the decoded fields.
pub fn fetch(req: &Request, cache: &Cache, cancel: &AtomicBool, progress: &(dyn Fn(Progress) + Sync)) -> Result<Vec<Field>, DlError> {
    fetch_from(req, cache, cancel, progress, FORECAST_URL, Some(MARINE_URL))
}

/// Same as [`fetch`] with injectable API base URLs (for deterministic mock-server tests).
pub fn fetch_from(
    req: &Request,
    cache: &Cache,
    cancel: &AtomicBool,
    progress: &(dyn Fn(Progress) + Sync),
    forecast_base: &str,
    marine_base: Option<&str>,
) -> Result<Vec<Field>, DlError> {
    let om_model = req
        .source
        .open_meteo_model()
        .ok_or_else(|| DlError::NotAvailable(format!("{} is not available via Open-Meteo", req.source.label())))?;
    if !req.area.is_valid() {
        return Err(DlError::NotAvailable("invalid area".into()));
    }
    let (snapped, res, ncols, nrows) = grid_geometry(&req.area);
    let mut coords: Vec<(f64, f64)> = Vec::with_capacity(ncols * nrows);
    for r in 0..nrows {
        let lat = (snapped.south + (nrows - 1 - r) as f64 * res).clamp(-90.0, 90.0);
        for c in 0..ncols {
            let mut lon = snapped.west + c as f64 * res;
            if lon > 180.0 {
                lon -= 360.0;
            }
            coords.push((lat, lon));
        }
    }

    let mut atm_vars: Vec<&str> = Vec::new();
    for g in &req.groups {
        match g {
            Group::Wind => {
                atm_vars.push("wind_speed_10m");
                atm_vars.push("wind_direction_10m");
            }
            Group::Gust => atm_vars.push("wind_gusts_10m"),
            Group::Pressure => atm_vars.push("pressure_msl"),
            Group::Temperature => atm_vars.push("temperature_2m"),
            Group::Cloud => atm_vars.push("cloud_cover"),
            Group::Waves | Group::Current => {}
        }
    }
    let want_waves = req.groups.contains(&Group::Waves) && marine_base.is_some();
    if atm_vars.is_empty() && !want_waves {
        return Err(DlError::NotAvailable("no supported parameters".into()));
    }

    let batches: Vec<&[(f64, f64)]> = coords.chunks(BATCH_SIZE).collect();
    let total_reqs = batches.len() * (usize::from(!atm_vars.is_empty()) + usize::from(want_waves));
    let hours = req.horizon_hours.clamp(24, req.source.max_hours());
    let step_h = req.step_hours.max(1);
    let now = Utc::now();
    let run = req.source.candidate_runs(now).into_iter().next().unwrap_or(now);

    let agent = http_agent();
    let mut bytes_done = 0u64;
    let mut done = 0usize;
    let total_pts = coords.len();
    // Map: (Param, DateTime<Utc>) -> Vec<f32> of length `total_pts`.
    let mut grids: BTreeMap<(Param, DateTime<Utc>), Vec<f32>> = BTreeMap::new();

    if !atm_vars.is_empty() {
        let vars_param = atm_vars.join(",");
        for (bi, chunk) in batches.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                return Err(DlError::Cancelled);
            }
            let lats: String = chunk.iter().map(|(la, _)| format!("{la:.3}")).collect::<Vec<_>>().join(",");
            let lons: String = chunk.iter().map(|(_, lo)| format!("{lo:.3}")).collect::<Vec<_>>().join(",");
            let url = format!(
                "{forecast_base}?latitude={lats}&longitude={lons}&models={om_model}&hourly={vars_param}&wind_speed_unit=ms&timeformat=unixtime&forecast_hours={hours}&timezone=GMT"
            );
            let raw = get_json(&agent, &url)?;
            bytes_done += raw.len() as u64;
            let entries = parse_entries(&raw)?;
            let base_idx = bi * BATCH_SIZE;
            for (local_i, entry) in entries.iter().enumerate() {
                let pt_idx = base_idx + local_i;
                if pt_idx >= total_pts {
                    break;
                }
                ingest_atmosphere(entry, pt_idx, total_pts, step_h, &mut grids);
            }
            done += 1;
            progress(Progress { bytes_done, bytes_estimated: bytes_done, files_done: done, files_total: total_reqs });
        }
    }

    if want_waves && let Some(mbase) = marine_base {
        for (bi, chunk) in batches.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                return Err(DlError::Cancelled);
            }
            let lats: String = chunk.iter().map(|(la, _)| format!("{la:.3}")).collect::<Vec<_>>().join(",");
            let lons: String = chunk.iter().map(|(_, lo)| format!("{lo:.3}")).collect::<Vec<_>>().join(",");
            let url = format!(
                "{mbase}?latitude={lats}&longitude={lons}&hourly=wave_height,wave_direction,wave_period&timeformat=unixtime&forecast_hours={hours}&timezone=GMT"
            );
            if let Ok(raw) = get_json(&agent, &url) {
                bytes_done += raw.len() as u64;
                if let Ok(entries) = parse_entries(&raw) {
                    let base_idx = bi * BATCH_SIZE;
                    for (local_i, entry) in entries.iter().enumerate() {
                        let pt_idx = base_idx + local_i;
                        if pt_idx >= total_pts {
                            break;
                        }
                        ingest_marine(entry, pt_idx, total_pts, step_h, &mut grids);
                    }
                }
            }
            done += 1;
            progress(Progress { bytes_done, bytes_estimated: bytes_done, files_done: done, files_total: total_reqs });
        }
    }

    if grids.is_empty() {
        return Err(DlError::NotAvailable("Open-Meteo returned no forecast fields".into()));
    }

    let mut fields: Vec<Field> = Vec::with_capacity(grids.len());
    for ((param, time), data) in grids {
        if data.iter().all(|v| v.is_nan()) {
            continue;
        }
        fields.push(Field {
            param,
            time,
            run: Some(run),
            grid: Grid { ncols, nrows, xll: snapped.west, yll: snapped.south, dx: res, dy: res, data },
        });
    }
    if fields.is_empty() {
        return Err(DlError::NotAvailable("Open-Meteo returned only missing values".into()));
    }

    // Persist to standard GRIB2 cache so offline reload & cruising-region caching work seamlessly.
    let key = format!("om_{}_{:.2}_{:.2}_{:.2}_{:.2}_{hours}_{step_h}", om_model, snapped.south, snapped.west, snapped.north, snapped.east);
    let path = cache.custom_path(cache_model(req.source), run, &format!("om_{}_{:08x}.grib2", req.source.id(), fnv1a(&key)));
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let mut encoded = Vec::new();
    for f in &fields {
        encoded.extend_from_slice(&gribwrite::encode(f));
    }
    let tmp = path.with_extension("part");
    if std::fs::write(&tmp, &encoded).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }

    Ok(fields)
}

fn get_json(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>, DlError> {
    let mut resp = agent.get(url).call().map_err(|e| DlError::Http(e.to_string()))?;
    let status = resp.status().as_u16();
    if status == 429 {
        return Err(DlError::Throttled("Open-Meteo rate limit (HTTP 429)".into()));
    }
    if status == 404 {
        return Err(DlError::NotAvailable("Open-Meteo endpoint not found".into()));
    }
    if status >= 400 {
        return Err(DlError::Http(format!("Open-Meteo HTTP {status}")));
    }
    resp.body_mut().read_to_vec().map_err(|e| DlError::Http(e.to_string()))
}

fn parse_entries(raw: &[u8]) -> Result<Vec<Value>, DlError> {
    let v: Value = serde_json::from_slice(raw).map_err(|e| DlError::Http(format!("Open-Meteo JSON: {e}")))?;
    if let Some(arr) = v.as_array() {
        Ok(arr.clone())
    } else if v.is_object() {
        Ok(vec![v])
    } else {
        Err(DlError::Http("unexpected Open-Meteo response".into()))
    }
}

fn hourly_times(hourly: &Value, step_h: u32) -> Vec<(usize, DateTime<Utc>)> {
    let Some(arr) = hourly.get("time").and_then(|v| v.as_array()) else { return Vec::new() };
    let mut out = Vec::new();
    for (idx, v) in arr.iter().enumerate() {
        let Some(ts) = v.as_i64() else { continue };
        let Some(dt) = DateTime::from_timestamp(ts, 0) else { continue };
        if step_h <= 1 || dt.hour().is_multiple_of(step_h) {
            out.push((idx, dt));
        }
    }
    out
}

fn f32_at(hourly: &Value, key: &str, idx: usize) -> Option<f32> {
    hourly.get(key)?.as_array()?.get(idx)?.as_f64().map(|x| x as f32)
}

fn set_point(grids: &mut BTreeMap<(Param, DateTime<Utc>), Vec<f32>>, param: Param, time: DateTime<Utc>, pt_idx: usize, total_pts: usize, val: f32) {
    let buf = grids.entry((param, time)).or_insert_with(|| vec![f32::NAN; total_pts]);
    buf[pt_idx] = val;
}

fn ingest_atmosphere(entry: &Value, pt_idx: usize, total_pts: usize, step_h: u32, grids: &mut BTreeMap<(Param, DateTime<Utc>), Vec<f32>>) {
    let Some(h) = entry.get("hourly") else { return };
    for (idx, dt) in hourly_times(h, step_h) {
        if let (Some(spd), Some(dir_deg)) = (f32_at(h, "wind_speed_10m", idx), f32_at(h, "wind_direction_10m", idx)) {
            let rad = (dir_deg as f64).to_radians();
            let u = -(spd as f64 * rad.sin()) as f32;
            let v = -(spd as f64 * rad.cos()) as f32;
            set_point(grids, Param::WindU, dt, pt_idx, total_pts, u);
            set_point(grids, Param::WindV, dt, pt_idx, total_pts, v);
        }
        if let Some(g) = f32_at(h, "wind_gusts_10m", idx) {
            set_point(grids, Param::Gust, dt, pt_idx, total_pts, g);
        }
        if let Some(p_hpa) = f32_at(h, "pressure_msl", idx) {
            set_point(grids, Param::Pressure, dt, pt_idx, total_pts, p_hpa * 100.0);
        }
        if let Some(t_c) = f32_at(h, "temperature_2m", idx) {
            set_point(grids, Param::Temperature, dt, pt_idx, total_pts, t_c + 273.15);
        }
        if let Some(cl) = f32_at(h, "cloud_cover", idx) {
            set_point(grids, Param::CloudCover, dt, pt_idx, total_pts, cl);
        }
    }
}

fn ingest_marine(entry: &Value, pt_idx: usize, total_pts: usize, step_h: u32, grids: &mut BTreeMap<(Param, DateTime<Utc>), Vec<f32>>) {
    let Some(h) = entry.get("hourly") else { return };
    for (idx, dt) in hourly_times(h, step_h) {
        if let Some(wh) = f32_at(h, "wave_height", idx) {
            set_point(grids, Param::WaveHeight, dt, pt_idx, total_pts, wh);
        }
        if let Some(wp) = f32_at(h, "wave_period", idx) {
            set_point(grids, Param::WavePeriod, dt, pt_idx, total_pts, wp);
        }
        if let Some(wd) = f32_at(h, "wave_direction", idx) {
            set_point(grids, Param::WaveDir, dt, pt_idx, total_pts, wd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_estimate_scales_cleanly_for_coastal_and_ocean_boxes() {
        let coastal = Area::new(22.0, -111.0, 25.0, -108.0);
        let (nc, nr, batches) = grid_estimate(&coastal);
        assert_eq!((nc, nr), (13, 13));
        assert_eq!(batches, 3);

        let ocean = Area::new(10.0, -140.0, 40.0, -100.0);
        let (nc, nr, _) = grid_estimate(&ocean);
        assert!(nc * nr <= MAX_POINTS);
    }

    #[test]
    fn openmeteo_parses_converts_units_and_caches_grib2() {
        let body = br#"[
            {"hourly":{"time":[1793534400,1793545200],"wind_speed_10m":[10.0,10.0],"wind_direction_10m":[270.0,180.0],"wind_gusts_10m":[14.0,15.0],"pressure_msl":[1013.25,1012.0]}},
            {"hourly":{"time":[1793534400,1793545200],"wind_speed_10m":[10.0,10.0],"wind_direction_10m":[270.0,180.0],"wind_gusts_10m":[14.0,15.0],"pressure_msl":[1013.25,1012.0]}},
            {"hourly":{"time":[1793534400,1793545200],"wind_speed_10m":[10.0,10.0],"wind_direction_10m":[270.0,180.0],"wind_gusts_10m":[14.0,15.0],"pressure_msl":[1013.25,1012.0]}},
            {"hourly":{"time":[1793534400,1793545200],"wind_speed_10m":[10.0,10.0],"wind_direction_10m":[270.0,180.0],"wind_gusts_10m":[14.0,15.0],"pressure_msl":[1013.25,1012.0]}}
        ]"#;
        let entries = parse_entries(body).unwrap();
        let mut grids = BTreeMap::new();
        for (i, entry) in entries.iter().enumerate() {
            ingest_atmosphere(entry, i, 4, 3, &mut grids);
        }
        let run = Source::IconGlobal.candidate_runs(Utc::now())[0];
        let fields: Vec<Field> = grids
            .into_iter()
            .map(|((param, time), data)| Field {
                param,
                time,
                run: Some(run),
                grid: Grid { ncols: 2, nrows: 2, xll: -110.0, yll: 24.0, dx: 0.25, dy: 0.25, data },
            })
            .collect();

        // 2 timestamps × 4 params (WindU, WindV, Gust, Pressure) = 8 fields.
        assert_eq!(fields.len(), 8);
        let t0 = DateTime::from_timestamp(1_793_534_400, 0).unwrap();
        let wu = fields.iter().find(|f| f.param == Param::WindU && f.time == t0).unwrap();
        let wv = fields.iter().find(|f| f.param == Param::WindV && f.time == t0).unwrap();
        assert!((wu.grid.data[0] - 10.0).abs() < 1e-4, "wu={}", wu.grid.data[0]);
        assert!(wv.grid.data[0].abs() < 1e-4, "wv={}", wv.grid.data[0]);
        let pr = fields.iter().find(|f| f.param == Param::Pressure && f.time == t0).unwrap();
        assert!((pr.grid.data[0] - 101_325.0).abs() < 1.0);

        // Verify GRIB2 cache write + Cache::load_source reload for IconGlobal.
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path());
        let path = cache.custom_path(cache_model(Source::IconGlobal), run, "om_test.grib2");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut encoded = Vec::new();
        for f in &fields {
            encoded.extend_from_slice(&gribwrite::encode(f));
        }
        std::fs::write(&path, &encoded).unwrap();
        let (reloaded, n) = cache.load_source(Source::IconGlobal, Utc::now(), chrono::Duration::days(14));
        assert_eq!(n, 1);
        assert!(reloaded.has(Param::WindU) && reloaded.has(Param::WindV) && reloaded.has(Param::Pressure));
    }
}
