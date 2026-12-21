//! Synced 4-panel passage meteogram view-model shared by Desktop GTK and Android.

use crate::app::AppState;
use crate::core::routing::alternatives::Alternative;
use crate::core::routing::isochrone::{Environment, StoreEnv};
use crate::core::routing::multileg::is_anchored_leg;
use crate::core::routing::stats::{signed_angle, sun_elevation_deg};
use crate::i18n::gettext;
use chrono::{Duration, Local, TimeZone, Utc};
use serde::Serialize;

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Point {
    /// Normalized 0..1 across `[start_ts, end_ts]`.
    pub x: f64,
    pub ts: i64,
    pub tws: f64,
    pub twd: f64,
    pub gust: Option<f64>,
    pub wave: Option<f64>,
    pub sog: f64,
    pub twa: f64,
    pub motoring: bool,
    pub anchored: bool,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Band {
    pub from: f64,
    pub to: f64,
    pub label: String,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct DayTick {
    pub x: f64,
    pub label: String,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct ModelSeries {
    pub label: String,
    pub colour: String,
    /// `(x, tws_kn, sog_kn)` triples along the model's best track.
    pub points: Vec<(f64, f64, f64)>,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Meteogram {
    pub title: String,
    pub start_ts: i64,
    pub end_ts: i64,
    pub cursor_x: f64,
    pub wind_limit_kn: f64,
    pub wave_limit_m: f64,
    pub max_tws: f64,
    pub max_wave: f64,
    pub max_sog: f64,
    pub has_waves: bool,
    pub points: Vec<Point>,
    pub nights: Vec<Band>,
    pub stops: Vec<Band>,
    pub days: Vec<DayTick>,
    pub models: Vec<ModelSeries>,
}

fn build_from_alt(
    title: String,
    alt: &Alternative,
    stopovers: &[crate::core::routing::multileg::StopoverReport],
    clock: chrono::DateTime<Utc>,
    env: Option<&dyn Environment>,
    wind_limit_kn: f64,
    wave_limit_m: f64,
    models: Vec<ModelSeries>,
) -> Option<Meteogram> {
    if alt.path.len() < 2 {
        return None;
    }
    let start = alt.path.first()?.time;
    let end = alt.path.last()?.time;
    let start_ts = start.timestamp();
    let end_ts = end.timestamp();
    let span_s = (end_ts - start_ts).max(1) as f64;
    let x_of = |t: chrono::DateTime<Utc>| ((t.timestamp() - start_ts) as f64 / span_s).clamp(0.0, 1.0);
    let cursor_x = x_of(clock);

    let max_samples = 160usize;
    let stride = (alt.path.len() / max_samples).max(1);
    let mut points = Vec::with_capacity(alt.path.len().min(max_samples + 16));
    let mut max_tws = wind_limit_kn.max(20.0);
    let mut max_wave = wave_limit_m.max(2.0);
    let mut max_sog = 6.0f64;
    let mut has_waves = false;

    for (i, n) in alt.path.iter().enumerate() {
        let is_edge = i == 0 || i + 1 == alt.path.len();
        let is_anchor_end = i > 0 && is_anchored_leg(&alt.path[i - 1], n);
        let is_anchor_start = i + 1 < alt.path.len() && is_anchored_leg(n, &alt.path[i + 1]);
        if !is_edge && !is_anchor_end && !is_anchor_start && i % stride != 0 {
            continue;
        }
        let anchored = is_anchor_end;
        // When an anchored stay ends here, first drop SOG immediately to 0 at arrival time,
        // then sample weather across the stay so storms passing while anchored appear flat at 0 kn.
        if is_anchor_end {
            let arr = &alt.path[i - 1];
            let sample_anchored = |t: chrono::DateTime<Utc>| {
                let (mut tws, mut twd) = (arr.tws_kn, arr.twd);
                let mut gust = None;
                let mut wave = None;
                if let Some(e) = env {
                    if let Some((w_kn, w_dir)) = e.wind(&n.pos, t) {
                        tws = w_kn;
                        twd = w_dir;
                    }
                    gust = e.gust(&n.pos, t);
                    wave = e.wave_height(&n.pos, t);
                }
                (tws, twd, gust, wave)
            };
            let mut push_anchor_pt = |t: chrono::DateTime<Utc>| {
                let (tws, twd, gust, wave) = sample_anchored(t);
                if let Some(g) = gust {
                    max_tws = max_tws.max(g);
                }
                max_tws = max_tws.max(tws);
                if let Some(hs) = wave {
                    has_waves = true;
                    max_wave = max_wave.max(hs);
                }
                points.push(Point { x: x_of(t), ts: t.timestamp(), tws, twd, gust, wave, sog: 0.0, twa: 0.0, motoring: false, anchored: true });
            };
            push_anchor_pt(arr.time);
            let stay_s = (n.time - arr.time).num_seconds();
            let step_s = (stay_s / 32).max(3 * 3600);
            let mut t = arr.time + Duration::seconds(step_s);
            while t < n.time {
                push_anchor_pt(t);
                t += Duration::seconds(step_s);
            }
        }
        let mut tws = n.tws_kn;
        let mut twd = n.twd;
        let mut gust = None;
        let mut wave = None;
        if let Some(e) = env {
            if anchored
                && let Some((w_kn, w_dir)) = e.wind(&n.pos, n.time)
            {
                tws = w_kn;
                twd = w_dir;
            }
            gust = e.gust(&n.pos, n.time);
            wave = e.wave_height(&n.pos, n.time);
        }
        if let Some(g) = gust {
            max_tws = max_tws.max(g);
        }
        max_tws = max_tws.max(tws);
        if let Some(hs) = wave {
            has_waves = true;
            max_wave = max_wave.max(hs);
        }
        max_sog = max_sog.max(n.sog_kn);
        let twa = if anchored { 0.0 } else { signed_angle(twd, n.heading).abs() };
        points.push(Point {
            x: x_of(n.time),
            ts: n.time.timestamp(),
            tws,
            twd,
            gust,
            wave,
            sog: if anchored { 0.0 } else { n.sog_kn },
            twa,
            motoring: !anchored && n.motoring,
            anchored,
        });
    }

    // Night bands along the route.
    let mut nights = Vec::new();
    let mut night_start: Option<f64> = None;
    let step_s = (span_s / 120.0).max(900.0) as i64;
    let mut t = start;
    while t <= end {
        let pos = alt.position_at(t);
        let dark = sun_elevation_deg(&pos, t) < -6.0;
        let x = x_of(t);
        match (dark, night_start) {
            (true, None) => night_start = Some(x),
            (false, Some(from)) => {
                nights.push(Band { from, to: x, label: String::new() });
                night_start = None;
            }
            _ => {}
        }
        t += Duration::seconds(step_s);
    }
    if let Some(from) = night_start {
        nights.push(Band { from, to: 1.0, label: String::new() });
    }

    // Anchorage stopover bands.
    let stops: Vec<Band> = stopovers
        .iter()
        .map(|s| {
            let total_h = s.min_wait_hours + s.extra_hold_hours;
            let label = if s.bailout {
                format!("Bailout · {} · {:.0}h", s.name, total_h)
            } else {
                format!("{} · {:.0}h", s.name, total_h)
            };
            Band { from: x_of(s.arrive), to: x_of(s.depart), label }
        })
        .collect();

    // Local midnight day ticks.
    let mut days = Vec::new();
    let first_day = start.with_timezone(&Local).date_naive() + chrono::Days::new(1);
    let mut d = first_day;
    while let Some(midnight) = d.and_hms_opt(0, 0, 0).and_then(|m| m.and_local_timezone(Local).earliest()) {
        let u = midnight.with_timezone(&Utc);
        if u >= end {
            break;
        }
        if u > start {
            days.push(DayTick { x: x_of(u), label: midnight.format("%a %d").to_string() });
        }
        d += Duration::days(1);
    }

    Some(Meteogram {
        title,
        start_ts,
        end_ts,
        cursor_x,
        wind_limit_kn,
        wave_limit_m,
        max_tws: (max_tws * 1.1).ceil(),
        max_wave: (max_wave * 1.15 * 2.0).ceil() / 2.0,
        max_sog: (max_sog * 1.15).ceil(),
        has_waves,
        points,
        nights,
        stops,
        days,
        models,
    })
}

/// Builds the meteogram for the currently active router preview.
pub fn meteogram(app: &AppState) -> Option<Meteogram> {
    let r = app.router.borrow();
    let p = r.as_ref()?;
    let alt = p.alts.get(p.selected).or_else(|| p.alts.first()).map(|c| &c.alt)?;
    let w = app.settings.borrow().weather_window.weights.clone();
    let title = format!("{} — {}", gettext("Passage graphs"), p.source.name);

    let start_ts = alt.path.first()?.time.timestamp();
    let end_ts = alt.path.last()?.time.timestamp();
    let span_s = (end_ts - start_ts).max(1) as f64;
    let x_of = |t: chrono::DateTime<Utc>| ((t.timestamp() - start_ts) as f64 / span_s).clamp(0.0, 1.0);

    let mut models = Vec::new();
    if p.runs.len() > 1 {
        for (i, run) in p.runs.iter().enumerate() {
            if run.ex.is_none() || run.best.path.len() < 2 {
                continue;
            }
            let stride = (run.best.path.len() / 80).max(1);
            let pts: Vec<(f64, f64, f64)> = run
                .best
                .path
                .iter()
                .enumerate()
                .filter(|(k, _)| *k == 0 || *k + 1 == run.best.path.len() || k % stride == 0)
                .map(|(_, n)| (x_of(n.time), n.tws_kn, n.sog_kn))
                .collect();
            let colour = crate::layers::router::ALT_COLOURS[i % crate::layers::router::ALT_COLOURS.len()].name().to_string();
            models.push(ModelSeries { label: run.model.label().to_string(), colour, points: pts });
        }
    }

    let weather = app.weather.borrow();
    let store = weather.store_of(p.model);
    let env_holder = store.map(StoreEnv);
    let env: Option<&dyn Environment> = env_holder.as_ref().map(|e| e as &dyn Environment);
    build_from_alt(title, alt, &p.ex.stopovers, p.t, env, w.strong_wind_kn, w.wave_m, models)
}

/// Convenience helper for unit tests.
#[allow(dead_code)]
fn _unused_tz_guard() {
    let _ = Utc.timestamp_opt(0, 0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::geo::LatLon;
    use crate::core::routing::isochrone::Node;
    use crate::core::routing::multileg::StopoverReport;

    #[test]
    fn builds_normalized_series_with_stopover_and_night_bands() {
        let t0 = Utc.with_ymd_and_hms(2026, 11, 1, 18, 0, 0).unwrap();
        let p0 = LatLon::new(24.0, -110.0);
        let p1 = LatLon::new(23.7, -109.7);
        let p2 = LatLon::new(23.4, -109.4);
        let node = |pos, h, tws, sog, cur| Node {
            pos,
            time: t0 + Duration::hours(h),
            cog: 135.0,
            sog_kn: sog,
            heading: 135.0,
            tws_kn: tws,
            twd: 315.0,
            motoring: false,
            current: cur,
        };
        let path = vec![
            node(p0, 0, 12.0, 6.0, (0.0, 0.0)),
            node(p1, 6, 15.0, 6.5, (0.0, 0.0)),
            node(p1, 18, 0.0, 0.0, (0.0, 0.0)),
            node(p2, 24, 10.0, 5.5, (0.0, 0.0)),
        ];
        let alt = Alternative::new(path, p2, true);
        let stops = vec![StopoverReport {
            name: "Bay".into(),
            pos: p1,
            arrive: t0 + Duration::hours(6),
            depart: t0 + Duration::hours(18),
            min_wait_hours: 12.0,
            extra_hold_hours: 0.0,
            reason: "Scheduled".into(),
            stay_max_tws_kn: 14.0,
            stay_max_twd: Some(315.0),
            stay_max_wave_m: None,
            bailout: false,
        }];
        let m = build_from_alt("Test".into(), &alt, &stops, t0 + Duration::hours(12), None, 20.0, 2.5, Vec::new()).unwrap();
        assert!((m.cursor_x - 0.5).abs() < 1e-6);
        assert_eq!(m.stops.len(), 1);
        assert!((m.stops[0].from - 0.25).abs() < 1e-6);
        assert!((m.stops[0].to - 0.75).abs() < 1e-6);
        assert!(!m.nights.is_empty());
        assert!(m.points.iter().all(|p| (0.0..=1.0).contains(&p.x)));

        // Speed must drop straight to 0 at arrival (t0 + 6h) and stay flat at 0 across the entire anchorage stay (6h..=18h).
        let arr_ts = (t0 + Duration::hours(6)).timestamp();
        let dep_ts = (t0 + Duration::hours(18)).timestamp();
        let at_arr: Vec<&Point> = m.points.iter().filter(|p| p.ts == arr_ts).collect();
        assert!(at_arr.len() >= 2, "expected arrival speed and immediate 0 kn drop point: {at_arr:?}");
        assert!((at_arr[0].sog - 6.5).abs() < 1e-6);
        assert_eq!(at_arr[1].sog, 0.0);
        assert!(at_arr[1].anchored);
        for p in m.points.iter().filter(|p| p.ts > arr_ts && p.ts <= dep_ts) {
            assert_eq!(p.sog, 0.0, "must remain flat at 0 kn while anchored: {p:?}");
            assert!(p.anchored);
        }
        assert!(m.points.iter().any(|p| p.ts > arr_ts && p.ts < dep_ts), "should sample intermediate weather while anchored");
    }
}
