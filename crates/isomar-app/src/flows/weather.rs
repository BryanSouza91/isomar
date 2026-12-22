//! Getting the weather: what to ask for, what it will cost, and the download itself, in the
//! order NOMADS publishes it. The download runs on a worker thread; `run_download` makes it a job
//! the shells show with a progress bar and a Cancel button.

use crate::app::AppState;
use crate::core::datadir;
use crate::core::geo;
use crate::core::weather::cache::Cache;
use crate::core::weather::download::{DlError, Progress, fetch_plan};
use crate::core::weather::grib::read_fields;
use crate::core::weather::model::{Field, Group};
use crate::core::weather::planner::{Area, Model, Request, Source, format_bytes, plan};
use crate::i18n::{gettext, gettext_f};
use crate::platform::bg;
use chrono::{DateTime, Duration, Utc};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub const HORIZONS: [(u32, &str); 6] = [
    (24, "1 day"),
    (72, "3 days"),
    (120, "5 days"),
    (168, "7 days"),
    (240, "10 days"),
    (336, "14 days"),
];
/// Forecast lengths offered when syncing the saved cruising region.
pub const REGION_DAYS: [u32; 3] = [7, 10, 14];
pub const STEPS: [u32; 3] = [1, 3, 6];
pub const GROUPS: [(Group, &str, bool); 6] = [
    (Group::Wind, "Wind", true),
    (Group::Gust, "Gusts", true),
    (Group::Pressure, "Pressure", true),
    (Group::Waves, "Waves", true),
    (Group::Temperature, "Air temperature", false),
    (Group::Cloud, "Cloud cover", false),
];

/// The request described by the dialog's controls, if they make sense.
pub struct Choices {
    pub north: String,
    pub south: String,
    pub west: String,
    pub east: String,
    pub horizon_index: usize,
    pub step_index: usize,
    pub groups: Vec<Group>,
    pub source: Source,
}

impl Choices {
    pub fn request(&self) -> Option<Request> {
        let n = geo::parse_coord(&self.north, true)?;
        let s = geo::parse_coord(&self.south, true)?;
        let w = geo::parse_coord(&self.west, false)?;
        let e = geo::parse_coord(&self.east, false)?;
        let area = Area::new(s, w, n, e);
        if !area.is_valid() || self.groups.is_empty() {
            return None;
        }
        Some(Request { source: self.source, area, groups: self.groups.clone(), horizon_hours: HORIZONS.get(self.horizon_index)?.0, step_hours: *STEPS.get(self.step_index)? })
    }
}


/// What a request will cost, as the dialog's "What will be downloaded" section says.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Estimate {
    pub source: String,
    pub run: String,
    pub size: String,
    pub files: String,
    /// What the model does not have of what was asked ("ECMWF AIFS has no gusts"), or empty.
    pub missing: String,
    /// There is something to download.
    pub ok: bool,
}

pub fn estimate(req: Option<&Request>) -> Estimate {
    let dash = || "—".to_string();
    let Some(req) = req else { return Estimate { source: dash(), run: dash(), size: dash(), files: dash(), missing: String::new(), ok: false } };
    let now = Utc::now();
    let p = plan(req, req.source.candidate_runs(now)[0], now);
    let missing: Vec<String> = p.unavailable.iter().filter_map(|g| GROUPS.iter().find(|x| x.0 == *g)).map(|x| gettext(x.1).to_lowercase()).collect();
    let a = req.area;
    if !req.source.covers(a.south, a.west, a.north, a.east) {
        return Estimate { missing: gettext_f("{model} does not cover this area", &[("model", req.source.label())]), ..estimate(None) };
    }
    let mut notes = Vec::new();
    if !missing.is_empty() {
        notes.push(gettext_f("{model} has no {what}", &[("model", req.source.label()), ("what", &missing.join(", "))]));
    }
    if req.horizon_hours > req.source.max_hours() {
        notes.push(gettext_f("{model} reaches {d} days", &[("model", req.source.label()), ("d", &(req.source.max_hours() / 24).to_string())]));
    }
    Estimate {
        source: if p.description.is_empty() { dash() } else { p.description.split(", run").next().unwrap_or("").to_string() },
        run: format!("{}Z", p.run.format("%Y-%m-%d %H")),
        size: if p.is_empty() { dash() } else { format!("≈ {}", format_bytes(p.est_bytes)) },
        files: p.jobs.len().to_string(),
        missing: notes.join("; "),
        ok: !p.is_empty(),
    }
}

pub fn explain(e: &DlError) -> String {
    match e {
        DlError::NotAvailable(_) => gettext("No recent forecast could be found on the server. It may not be published yet; try again in a while."),
        DlError::Throttled(_) => gettext("The weather server is turning requests away for a while, because too many came at once. Try again in a few minutes; what has arrived is kept."),
        DlError::Http(m) => gettext_f("The network failed: {error}", &[("error", m)]),
        DlError::Io(m) => gettext_f("The disk failed: {error}", &[("error", m)]),
        DlError::Cancelled => gettext("Cancelled"),
    }
}

/// The blocking part: asks the server for `req`, run by run, and reads the fields. The newest run is
/// published an hour at a time, so the hours it does not have yet come from the run before (and so
/// on), not the whole forecast again. For Open-Meteo primary models (DWD ICON Global) it queries
/// Open-Meteo directly; for GRIB models (GFS, ECMWF IFS, GDPS, ICON-EU) it falls back automatically
/// to Open-Meteo if the primary GRIB server fails or throttles.
pub fn fetch_fields(req: &Request, cancel: &Arc<AtomicBool>, progress: &(dyn Fn(Progress) + Sync)) -> Result<Vec<Field>, DlError> {
    let cache = Cache::new(&datadir::cache_dir());
    if req.source.uses_open_meteo_primary() {
        let fields = crate::core::weather::openmeteo::fetch(req, &cache, cancel, progress)?;
        cache.prune(8);
        return Ok(fields);
    }
    match fetch_grib_fields(req, &cache, cancel, progress) {
        Ok(fields) => {
            cache.prune(8);
            Ok(fields)
        }
        Err(e @ (DlError::Cancelled | DlError::Io(_))) => Err(e),
        Err(e) if req.source.open_meteo_model().is_some() && !cancel.load(Ordering::Relaxed) => {
            isomar_core::log!("weather: {} GRIB download failed ({e}), falling back to Open-Meteo", req.source.label());
            match crate::core::weather::openmeteo::fetch(req, &cache, cancel, progress) {
                Ok(fields) => {
                    cache.prune(8);
                    Ok(fields)
                }
                Err(fallback_err) => {
                    isomar_core::log!("weather: Open-Meteo fallback for {} also failed: {fallback_err}", req.source.label());
                    Err(e)
                }
            }
        }
        Err(e) => Err(e),
    }
}

fn fetch_grib_fields(req: &Request, cache: &Cache, cancel: &Arc<AtomicBool>, progress: &(dyn Fn(Progress) + Sync)) -> Result<Vec<Field>, DlError> {
        let now = Utc::now();
        let mut fields = Vec::new();
        // The steps still to find, after the first run tried: those it has not published yet, and
        // those past its end when it stops short (ECMWF's 06 and 18 UTC runs end at 144 h).
        let mut wanted: Option<Vec<(Model, DateTime<Utc>)>> = None;
        let mut beyond: Option<DateTime<Utc>> = None;
        let until = now + Duration::hours(req.horizon_hours as i64);
        for run in req.source.candidate_runs(now) {
            let mut p = plan(req, run, now);
            if wanted.is_none() && beyond.is_none() {
                if p.is_empty() {
                    return Err(DlError::NotAvailable("nothing to download".into()));
                }
            } else {
                p.jobs.retain(|j| wanted.as_ref().is_some_and(|w| w.contains(&(j.model, j.valid))) || beyond.is_some_and(|b| j.valid > b));
                p.est_bytes = p.jobs.iter().map(|j| j.est_bytes).sum();
            }
            // An older run ends earlier still, so it cannot help either.
            if p.is_empty() {
                break;
            }
            isomar_core::log!("weather: trying the {run} run for {} files", p.jobs.len());
            let got = fetch_plan(&p, cache, cancel, progress).inspect_err(|e| isomar_core::log!("weather: download failed: {e}"))?;
            for path in &got.paths {
                let data = std::fs::read(path).map_err(|e| DlError::Io(e.to_string()))?;
                fields.extend(read_fields(&data).map_err(|e| DlError::Io(e.to_string()))?);
            }
            let w: Vec<_> = got.missing.iter().map(|&i| (p.jobs[i].model, p.jobs[i].valid)).collect();
            let end = req.source.published_hours(run).last().map(|h| run + Duration::hours(*h as i64));
            // A day short at least: every run ends a little before now plus its length.
            let short = end.filter(|e| *e + Duration::hours(24) < until && beyond.is_none_or(|b| *e > b));
            if let Some(e) = short {
                isomar_core::log!("weather: the {run} run ends {e}, before the {until} asked for; the run before goes on");
                beyond = Some(e);
            } else if beyond.is_some() {
                beyond = None;
            }
            if w.is_empty() && beyond.is_none() {
                wanted = None;
                break;
            }
            if !w.is_empty() {
                isomar_core::log!("weather: {} files are not in the {run} run, looking in the one before", w.len());
            }
            wanted = Some(w);
        }
        if fields.is_empty() {
            return Err(DlError::NotAvailable("no recent run".into()));
        }
        if let Some(w) = wanted.filter(|w| !w.is_empty()) {
            isomar_core::log!("weather: {} steps were in no run; the forecast has gaps or ends early", w.len());
        }
        Ok(fields)
}

/// Puts downloaded fields of `source` in the weather state, shows that model, and moves the shown
/// time into the forecast.
pub fn apply_fields(app: &Rc<AppState>, source: Source, fields: Vec<Field>) -> usize {
    let n = fields.len();
    show_source(app, source);
    {
        let mut w = app.weather.borrow_mut();
        w.store_of_mut(source).extend(fields);
        let now = Utc::now();
        if let Some((lo, hi)) = w.store.time_range() {
            w.time = now.clamp(lo, hi.max(lo + Duration::minutes(1)));
        }
    }
    app.refresh();
    n
}

/// Shows `source`'s forecast on the chart and in the pages, and makes it the one weather routes use
/// unless another is chosen. A saved route being played back is closed first: it shows the forecast it
/// was planned on, in place of the one loaded.
pub fn show_source(app: &Rc<AppState>, source: Source) {
    if app.weather.borrow().source == source {
        return;
    }
    if app.router.borrow().as_ref().is_some_and(|p| p.replay.is_some()) {
        crate::router::close(app);
    }
    {
        let mut w = app.weather.borrow_mut();
        w.show(source);
        if let Some((lo, hi)) = w.store.time_range() {
            w.time = w.time.clamp(lo, hi.max(lo + Duration::minutes(1)));
        }
    }
    app.settings.borrow_mut().weather_source = source;
    app.refresh();
}

/// The models a user can pick from, with what is loaded of each: for the pickers of every shell.
#[derive(serde::Serialize, Clone, Debug, PartialEq)]
pub struct ModelChoice {
    pub id: String,
    pub label: String,
    /// What it is, in a sentence.
    pub about: String,
    /// What is loaded of it, then what it is.
    pub detail: String,
    pub loaded: bool,
    pub shown: bool,
    pub age_hours: Option<i64>,
    pub stale: bool,
}

pub fn model_choices(app: &AppState) -> Vec<ModelChoice> {
    let w = app.weather.borrow();
    Source::ALL
        .into_iter()
        .map(|s| {
            let about = match s {
                Source::Gfs => gettext("NOAA, 0.25°, to 16 days. Small downloads cropped on the server; falls back to Open-Meteo if NOMADS is unavailable."),
                Source::Ifs => gettext("ECMWF, 0.25°, to 15 days. Usually the most accurate; whole-globe GRIBs cropped locally, with Open-Meteo fallback."),
                Source::Aifs => gettext("ECMWF's AI model, 0.25°, every 6 hours, to 15 days. No gusts. Whole-globe downloads, a little smaller."),
                Source::IconGlobal => gettext("DWD's global model (~13 km), to 7.5 days, served cropped via Open-Meteo for fast, small downloads worldwide."),
                Source::Gdps => gettext("Environment Canada's global GEM/GDPS model, 0.15°, 00/12 UTC runs to 10 days, with Open-Meteo fallback."),
                Source::IconEu => gettext("DWD's regional model, about 7 km, Europe and the Mediterranean only, to 5 days: the coast's effect on the wind. Routes on it go on with GFS outside its area and after it ends; downloads cover all of Europe."),
            };
            let store = w.store_of(s);
            let age = store.and_then(crate::weather::layer::forecast_age);
            let age_hours = age.map(|a| a.num_hours().max(0));
            let stale = age.is_some_and(|a| a > Duration::hours(crate::weather::layer::STALE_AFTER_HOURS));
            let detail = match store.and_then(|st| st.latest_run().zip(st.wind_range())) {
                Some((run, (_, end))) => gettext_f(
                    "Run {run}, until {end}. {about}",
                    &[("run", &run.format("%d %b %H UTC").to_string()), ("end", &end.with_timezone(&chrono::Local).format("%a %d %b %H:%M").to_string()), ("about", &about)],
                ),
                None => about.clone(),
            };
            ModelChoice { id: s.id().to_string(), label: s.label().to_string(), about, detail, loaded: store.is_some(), shown: s == w.source, age_hours, stale }
        })
        .collect()
}

/// Loads disk-cached GRIBs for all selected routing models (and the active display model) on a
/// background thread so startup sees cached forecasts immediately without blocking the UI.
pub async fn load_cached_sources(app: &Rc<AppState>) {
    let sources: Vec<Source> = {
        let s = app.settings.borrow();
        let w = app.weather.borrow();
        let mut list = s.routing_sources.clone();
        if !list.contains(&w.source) {
            list.push(w.source);
        }
        list.into_iter().filter(|src| !w.store_of(*src).is_some_and(|st| !st.is_empty())).collect()
    };
    if sources.is_empty() {
        return;
    }
    let loaded = bg(move || {
        let cache = Cache::new(&datadir::cache_dir());
        let now = Utc::now();
        sources
            .into_iter()
            .filter_map(|src| {
                let (store, n) = cache.load_source(src, now, Duration::days(14));
                (n > 0 && !store.is_empty()).then_some((src, store, n))
            })
            .collect::<Vec<_>>()
    })
    .await;
    if loaded.is_empty() {
        return;
    }
    {
        let mut w = app.weather.borrow_mut();
        for (src, store, n) in loaded {
            isomar_core::log!("weather: loaded {n} cached files for {} at startup", src.label());
            w.store_of_mut(src).merge(store);
        }
        let now = Utc::now();
        if let Some((lo, hi)) = w.store.time_range() {
            w.time = now.clamp(lo, hi.max(lo + Duration::minutes(1)));
        }
    }
    app.refresh();
}

/// Returns the selected routing models that are missing or older than `STALE_AFTER_HOURS` (12 h)
/// over the saved cruising region.
pub fn stale_cruising_region_sources(app: &AppState) -> Vec<Source> {
    let Some(cr) = app.settings.borrow().cruising_region.filter(|r| r.is_valid()) else {
        return Vec::new();
    };
    let (sources, days): (Vec<Source>, u32) = {
        let s = app.settings.borrow();
        let srcs = if s.routing_sources.is_empty() { vec![app.weather.borrow().source] } else { s.routing_sources.clone() };
        (srcs, s.cruising_region_days.clamp(1, 14))
    };
    let area = cr.to_area().outward(2.0);
    let bounds = crate::core::vector::Bounds { min_lon: area.west, max_lon: area.east, min_lat: area.south, max_lat: area.north };
    let now = Utc::now();
    let w = app.weather.borrow();
    sources
        .into_iter()
        .filter(|src| {
            if !src.covers(area.south, area.west, area.north, area.east) {
                return false;
            }
            let target_hours = (days * 24).min(src.max_hours()) as i64;
            let until = now + Duration::hours((target_hours - 12).max(24));
            !w.store_of(*src).is_some_and(|st| {
                crate::core::weather::planner::covers_passage(
                    st,
                    *src,
                    &bounds,
                    &[],
                    until,
                    now,
                    Some(crate::weather::layer::STALE_AFTER_HOURS),
                )
            })
        })
        .collect()
}

/// Downloads `Settings::cruising_region_days` (default 7, up to 14) days of wind, gusts, pressure,
/// and waves (where available) for the saved cruising region across the selected routing models.
pub async fn sync_cruising_region(app: &Rc<AppState>) {
    sync_cruising_region_models(app, None, false).await;
}

/// Syncs `only` (or all selected routing models when `None`) for the saved cruising region.
pub async fn sync_cruising_region_models(app: &Rc<AppState>, only: Option<&[Source]>, quiet_when_noop: bool) {
    let Some(cr) = app.settings.borrow().cruising_region.filter(|r| r.is_valid()) else {
        if !quiet_when_noop {
            app.toast(&gettext("Set a cruising region first."));
        }
        return;
    };
    let (sources, days): (Vec<Source>, u32) = {
        let s = app.settings.borrow();
        let srcs = match only {
            Some(list) => list.to_vec(),
            None if s.routing_sources.is_empty() => vec![app.weather.borrow().source],
            None => s.routing_sources.clone(),
        };
        (srcs, s.cruising_region_days.clamp(1, 14))
    };
    let area = cr.to_area().outward(2.0);
    let mut synced = 0usize;
    for src in sources {
        if !src.covers(area.south, area.west, area.north, area.east) {
            continue;
        }
        let groups: Vec<Group> = [Group::Wind, Group::Gust, Group::Pressure, Group::Waves]
            .into_iter()
            .filter(|g| src.has(*g))
            .collect();
        let req = Request {
            source: src,
            area,
            groups,
            horizon_hours: (days * 24).min(src.max_hours()),
            step_hours: 3,
        };
        if run_download(app, req).await {
            synced += 1;
        }
    }
    // Pre-cache up to 64 global bathymetry tiles inside the cruising region so offline routing has depth data.
    let depth_bounds = crate::core::vector::Bounds { min_lon: area.west, min_lat: area.south, max_lon: area.east, max_lat: area.north };
    let missing_depth: Vec<_> = crate::core::chart::gebco::tiles_for(&depth_bounds, 64)
        .into_iter()
        .filter(|k| !crate::emodnet::tile_cached(k))
        .collect();
    let depth_cached = if !missing_depth.is_empty() && !crate::debug::offline() {
        bg(move || {
            let mut ok = 0usize;
            for k in &missing_depth {
                if matches!(crate::emodnet::load_tile(k, true), Ok(Some(_))) {
                    ok += 1;
                }
            }
            ok
        })
        .await
    } else {
        0
    };
    if synced > 0 || depth_cached > 0 {
        app.toast(&gettext_f("Cruising region synced ({n} model(s), {d} depth tiles)", &[("n", &synced.to_string()), ("d", &depth_cached.to_string())]));
    }
}

/// Loads cached forecasts at startup/resume and, when `auto_sync_cruising_region` is enabled on an
/// unmetered connection, automatically refreshes any selected cruising-region models older than 12 h.
pub async fn startup_sync(app: &Rc<AppState>, unmetered: bool) {
    load_cached_sources(app).await;
    if !unmetered || crate::debug::offline() || app.jobs.busy("weather") {
        return;
    }
    let auto = app.settings.borrow().auto_sync_cruising_region;
    if !auto {
        return;
    }
    let stale = stale_cruising_region_sources(app);
    if stale.is_empty() {
        return;
    }
    isomar_core::log!("weather: auto-syncing {} stale/missing cruising region model(s)", stale.len());
    sync_cruising_region_models(app, Some(&stale), true).await;
}

/// Downloads the weather for `req` as a job (with a progress bar and Cancel) and loads it. Returns
/// whether it arrived; failures are reported to the shell.
pub async fn run_download(app: &Rc<AppState>, req: Request) -> bool {
    let cancel = Arc::new(AtomicBool::new(false));
    let job = {
        let cancel = cancel.clone();
        app.jobs.start("weather", &gettext("Downloading weather"), Some(Rc::new(move || cancel.store(true, Ordering::Relaxed))))
    };
    // Dropped half-way (this job or one waiting on it cancelled), the download stops too.
    let _stop = {
        let cancel = cancel.clone();
        crate::jobs::on_drop(move || cancel.store(true, Ordering::Relaxed))
    };
    let (tx, rx) = async_channel::unbounded::<Progress>();
    let c2 = cancel.clone();
    let source = req.source;
    let worker = bg(move || fetch_fields(&req, &c2, &|p| {
        let _ = tx.try_send(p);
    }));
    // Progress arrives while the download runs.
    let watcher = {
        let job = job_proxy(&job);
        async move {
            while let Ok(p) = rx.recv().await {
                job(p);
            }
        }
    };
    // A cancel returns at once; the workers stop between chunks and clean up behind.
    let result = job.unless_cancelled(join2(worker, watcher)).await.map_or(Err(DlError::Cancelled), |(r, ())| r);
    drop(job);
    match result {
        Ok(fields) => {
            let n = apply_fields(app, source, fields);
            app.toast(&gettext_f("Weather updated: {n} fields of {model}", &[("n", &n.to_string()), ("model", source.label())]));
            true
        }
        Err(DlError::Cancelled) => {
            app.toast(&gettext("Download cancelled"));
            false
        }
        Err(e) => {
            app.show_error(&gettext("Could not get the weather"), &explain(&e));
            false
        }
    }
}

fn job_proxy(job: &crate::jobs::JobHandle) -> impl Fn(Progress) + '_ {
    move |p| {
        if p.files_total > 0 {
            job.progress(p.files_done as f64 / p.files_total as f64, &gettext_f("{done} of {total} files, {size}", &[("done", &p.files_done.to_string()), ("total", &p.files_total.to_string()), ("size", &format_bytes(p.bytes_done))]));
        }
    }
}

/// Polls two futures together until both are done.
async fn join2<A: std::future::Future, B: std::future::Future>(a: A, b: B) -> (A::Output, B::Output) {
    let (mut a, mut b) = (Box::pin(a), Box::pin(b));
    let (mut ra, mut rb) = (None, None);
    std::future::poll_fn(move |cx| {
        if ra.is_none()
            && let std::task::Poll::Ready(v) = a.as_mut().poll(cx)
        {
            ra = Some(v);
        }
        if rb.is_none()
            && let std::task::Poll::Ready(v) = b.as_mut().poll(cx)
        {
            rb = Some(v);
        }
        if ra.is_some() && rb.is_some() {
            std::task::Poll::Ready((ra.take().unwrap(), rb.take().unwrap()))
        } else {
            std::task::Poll::Pending
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choices() -> Choices {
        Choices {
            north: "52°00.000′N".into(),
            south: "43°00.000′N".into(),
            west: "012°00.000′W".into(),
            east: "000°00.000′E".into(),
            horizon_index: 2,
            step_index: 1,
            groups: vec![Group::Wind, Group::Pressure],
            source: Source::Gfs,
        }
    }

    #[test]
    fn valid_choices_make_a_request() {
        let r = choices().request().unwrap();
        assert_eq!((r.horizon_hours, r.step_hours), (120, 3));
        assert_eq!((r.area.south, r.area.north, r.area.west, r.area.east), (43.0, 52.0, -12.0, 0.0));
        assert_eq!(r.groups, vec![Group::Wind, Group::Pressure]);
    }

    #[test]
    fn nonsense_is_refused() {
        let mut c = choices();
        c.north = "banana".into();
        assert!(c.request().is_none());
        let mut c = choices();
        c.groups.clear();
        assert!(c.request().is_none(), "nothing selected");
        let mut c = choices();
        c.south = c.north.clone();
        assert!(c.request().is_none(), "no height");
        let mut c = choices();
        c.horizon_index = 9;
        assert!(c.request().is_none());
    }

    #[test]
    fn typed_decimal_degrees_work_too() {
        let mut c = choices();
        c.north = "52".into();
        c.south = "43".into();
        c.west = "-12".into();
        c.east = "0".into();
        assert!(c.request().is_some());
    }

    #[test]
    fn failures_are_explained_in_plain_words() {
        assert!(explain(&DlError::NotAvailable("x".into())).contains("published"));
        assert!(explain(&DlError::Http("timeout".into())).contains("timeout"));
        assert!(explain(&DlError::Throttled("x".into())).contains("few minutes"));
    }

    #[test]
    fn ten_and_fourteen_day_horizons_work_and_warn_for_regional_models() {
        assert_eq!(HORIZONS[4].0, 240);
        assert_eq!(HORIZONS[5].0, 336);
        let mut c = choices();
        c.horizon_index = 5;
        let req = c.request().unwrap();
        assert_eq!(req.horizon_hours, 336);
        assert!(estimate(Some(&req)).missing.is_empty());

        let mut icon = choices();
        icon.source = Source::IconEu;
        icon.north = "52".into();
        icon.south = "43".into();
        icon.west = "-5".into();
        icon.east = "5".into();
        icon.horizon_index = 4;
        let e = estimate(icon.request().as_ref());
        assert!(e.missing.contains("5 days"), "unexpected missing note: {}", e.missing);
    }
}
