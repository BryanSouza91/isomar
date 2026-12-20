//! Multi-day passage routing with designated anchorage stopovers and weather-optimized wait holds.
//!
//! Routes leg-by-leg between intermediate stopovers, holds the boat stationary at
//! each anchorage for at least `wait_hours` (and optionally evaluates extra weather-hold
//! departures up to `max_hold_hours`), records why it waited and conditions at anchor,
//! and stitches the full passage into a single [`Exploration`].

use super::isochrone::{self, Environment, Exploration, Node, Progress, RouteError, RouteResult, Settings, TreeNode};
use super::land::Land;
use super::passage;
use super::polar::Polar;
use super::stats::Stats;
use super::window::{self, Measures, Weights};
use crate::geo::LatLon;
use crate::nav::model::Route;
use chrono::{DateTime, Duration, Utc};
use rayon::prelude::*;

/// Step between candidate extra weather-hold departures at an anchorage, in hours.
const HOLD_STEP_H: f64 = 6.0;
/// Small cost tiebreaker per extra hour held so the boat only delays when weather improves.
const HOLD_TIEBREAK_PER_H: f64 = 0.05;

/// A designated anchorage stopover along a multi-day route.
#[derive(Clone, Debug, PartialEq)]
pub struct Stopover {
    pub name: String,
    pub pos: LatLon,
    pub wait_hours: f64,
    pub max_hold_hours: f64,
}

/// Summary of an anchorage stay produced by [`explore_legs`].
#[derive(Clone, Debug, PartialEq)]
pub struct StopoverReport {
    pub name: String,
    pub pos: LatLon,
    pub arrive: DateTime<Utc>,
    pub depart: DateTime<Utc>,
    pub min_wait_hours: f64,
    pub extra_hold_hours: f64,
    pub reason: String,
    pub stay_max_tws_kn: f64,
    pub stay_max_twd: Option<f64>,
    pub stay_max_wave_m: Option<f64>,
}

/// Extracts intermediate waypoints (`1..len-1`) with a positive `wait_hours`.
pub fn stopovers_of(route: &Route) -> Vec<Stopover> {
    if route.points.len() < 3 {
        return Vec::new();
    }
    route.points[1..route.points.len() - 1]
        .iter()
        .filter_map(|p| {
            let wait_hours = p.wait_hours.filter(|&h| h > 0.0)?;
            let max_hold_hours = p.max_hold_hours.filter(|&h| h > 0.0).unwrap_or(0.0);
            Some(Stopover { name: p.name.clone(), pos: p.pos, wait_hours, max_hold_hours })
        })
        .collect()
}

/// Total minimum hours spent waiting at anchor across all stopovers.
pub fn total_wait_hours(stops: &[Stopover]) -> f64 {
    stops.iter().map(|s| s.wait_hours.max(0.0)).sum()
}

/// Total maximum hours (min wait + weather hold) across all stopovers.
pub fn total_max_wait_hours(stops: &[Stopover]) -> f64 {
    stops.iter().map(|s| s.wait_hours.max(0.0) + s.max_hold_hours.max(0.0)).sum()
}

/// True when the segment `a -> b` represents a stationary wait at an anchorage
/// (as distinct from `Node::holding`, which waits under way against a foul stream).
pub fn is_anchored_leg(a: &Node, b: &Node) -> bool {
    b.sog_kn == 0.0 && b.tws_kn == 0.0 && b.current == (0.0, 0.0) && a.pos.distance_nm(&b.pos) < 1e-4
}

/// Samples peak wind speed/direction and wave height at an anchorage during `[from, to]`.
fn sample_stay(env: &dyn Environment, pos: LatLon, from: DateTime<Utc>, to: DateTime<Utc>) -> (f64, Option<f64>, Option<f64>) {
    let mut max_tws = 0.0;
    let mut max_twd = None;
    let mut max_wave: Option<f64> = None;
    let mut t = from;
    loop {
        if let Some((tws, twd)) = env.wind(&pos, t)
            && tws >= max_tws
        {
            max_tws = tws;
            max_twd = Some(twd);
        }
        if let Some(hs) = env.wave_height(&pos, t) {
            max_wave = Some(max_wave.map_or(hs, |w| w.max(hs)));
        }
        if t >= to {
            break;
        }
        t = (t + Duration::hours(3)).min(to);
    }
    (max_tws, max_twd, max_wave)
}

/// Explains why the router held extra hours at an anchorage compared to leaving immediately after `min_wait_h`.
fn explain_hold(min_wait_h: f64, extra_h: f64, base: Option<(&Measures, &Stats)>, chosen: (&Measures, &Stats), w: &Weights) -> String {
    if extra_h < 0.05 {
        return format!("Departed on schedule after {min_wait_h:.0}h wait");
    }
    let Some((bm, bs)) = base else {
        return format!("Held +{extra_h:.0}h: immediate departure did not reach next stop");
    };
    let (cm, cs) = chosen;
    let mut diffs: Vec<(f64, String)> = Vec::new();

    let sw = bm.strong_wind_hours - cm.strong_wind_hours;
    if sw > 0.25 {
        diffs.push((sw * w.strong_wind.max(0.5), format!("avoids {sw:.0}h wind ≥ {:.0} kn (peak {:.0} kn)", w.strong_wind_kn, bs.max_tws_kn)));
    }
    let wv = bm.wave_hours.unwrap_or(0.0) - cm.wave_hours.unwrap_or(0.0);
    if wv > 0.25 {
        diffs.push((wv * w.waves.max(0.5), format!("avoids {wv:.0}h waves ≥ {:.1} m", w.wave_m)));
    }
    let up = bm.upwind_hours - cm.upwind_hours;
    if up > 0.25 {
        diffs.push((up * w.upwind.max(0.5), format!("cuts upwind by {up:.0}h")));
    }
    let eng = bm.engine_hours - cm.engine_hours;
    if eng > 0.25 {
        diffs.push((eng * w.engine.max(0.5), format!("cuts motoring by {eng:.0}h")));
    }
    let nt = bm.night_hours - cm.night_hours;
    if nt > 0.5 {
        diffs.push((nt * w.night.max(0.3), format!("cuts night sailing by {nt:.0}h")));
    }
    let de = bm.dark_endpoints.saturating_sub(cm.dark_endpoints);
    if de > 0 {
        diffs.push((de as f64 * 4.0 * w.daylight_endpoints.max(0.5), "avoids night departure/arrival".into()));
    }
    let tm = bm.hours - cm.hours;
    if tm > 0.5 {
        diffs.push((tm * w.time.max(0.3), format!("saves {tm:.0}h at sea")));
    }

    diffs.sort_by(|a, b| b.0.total_cmp(&a.0));
    if diffs.is_empty() {
        format!("Held +{extra_h:.0}h (peak {:.0} kn vs {:.0} kn)", cs.max_tws_kn, bs.max_tws_kn)
    } else {
        let reasons: Vec<String> = diffs.into_iter().take(2).map(|(_, r)| r).collect();
        format!("Held +{extra_h:.0}h: {}", reasons.join("; "))
    }
}

fn leg_settings(base: &Settings, from: LatLon, to: LatLon) -> Settings {
    let mut leg_s = base.clone();
    let suggested = passage::settings_for_distance(from.distance_nm(&to));
    leg_s.step_minutes = leg_s.step_minutes.min(suggested.step_minutes);
    leg_s.cell_nm = leg_s.cell_nm.min(suggested.cell_nm);
    leg_s
}

fn extract_leg_nodes(ex: Exploration, from: LatLon, to: LatLon, leg_depart: DateTime<Utc>) -> (Vec<Node>, bool, bool, Option<DateTime<Utc>>) {
    if let Some(r) = ex.arrived {
        (r.nodes, true, false, None)
    } else {
        let best_idx = ex
            .fronts
            .iter()
            .rev()
            .find(|f| !f.is_empty())
            .and_then(|f| f.iter().copied().min_by(|&a, &b| ex.tree[a].node.pos.distance_nm(&to).total_cmp(&ex.tree[b].node.pos.distance_nm(&to))));
        let nodes = match best_idx {
            Some(i) => ex.path_to(i),
            None => vec![Node {
                pos: from,
                time: leg_depart,
                cog: 0.0,
                sog_kn: 0.0,
                heading: 0.0,
                tws_kn: 0.0,
                twd: 0.0,
                motoring: false,
                current: (0.0, 0.0),
            }],
        };
        (nodes, false, ex.stalled, ex.horizon)
    }
}

/// Routes from `start` to `dest` pausing at each stopover for at least its `wait_hours`
/// and optionally holding up to `max_hold_hours` for better weather on the next leg.
/// When `stops` is empty, delegates directly to [`isochrone::explore`].
#[allow(clippy::too_many_arguments)]
pub fn explore_legs(
    start: LatLon,
    dest: LatLon,
    stops: &[Stopover],
    depart: DateTime<Utc>,
    polar: &Polar,
    env: &dyn Environment,
    land: &dyn Land,
    s: &Settings,
    progress: Option<&Progress>,
) -> Result<Exploration, RouteError> {
    if stops.is_empty() {
        return isochrone::explore(start, dest, depart, polar, env, land, s, progress);
    }

    let mut legs: Vec<(LatLon, LatLon, Option<&Stopover>)> = Vec::with_capacity(stops.len() + 1);
    let mut prev = start;
    for stop in stops {
        legs.push((prev, stop.pos, Some(stop)));
        prev = stop.pos;
    }
    legs.push((prev, dest, None));

    let weights = s.weights.clone().unwrap_or_else(Weights::comfortable);
    let mut leg_depart = depart;
    let mut stitched: Vec<Node> = Vec::new();
    let mut stopovers: Vec<StopoverReport> = Vec::new();
    let mut all_arrived = true;
    let mut last_stalled = false;
    let mut last_horizon: Option<DateTime<Utc>> = None;
    let mut precomputed_next: Option<Exploration> = None;

    for idx in 0..legs.len() {
        let (from, to, stop_after) = legs[idx];
        let ex = match precomputed_next.take() {
            Some(pre) => pre,
            None => {
                let leg_s = leg_settings(s, from, to);
                match isochrone::explore(from, to, leg_depart, polar, env, land, &leg_s, progress) {
                    Ok(ex) => ex,
                    Err(RouteError::NoWeather | RouteError::ForecastEnds { .. }) if idx > 0 && !stitched.is_empty() => {
                        all_arrived = false;
                        last_horizon = stitched.last().map(|n| n.time);
                        break;
                    }
                    Err(e) => return Err(e),
                }
            }
        };

        let (leg_nodes, leg_arrived, stalled, horizon) = extract_leg_nodes(ex, from, to, leg_depart);
        if !leg_arrived {
            last_stalled = stalled;
            last_horizon = horizon;
        }

        if stitched.is_empty() {
            stitched.extend(leg_nodes);
        } else if leg_nodes.len() > 1 {
            stitched.extend(leg_nodes.into_iter().skip(1));
        }

        if !leg_arrived {
            all_arrived = false;
            break;
        }

        if let Some(stop) = stop_after {
            let arrive = stitched.last().map_or(leg_depart, |n| n.time);
            let min_wait_h = stop.wait_hours.max(0.0);
            let base_depart = arrive + Duration::seconds((min_wait_h * 3600.0).round() as i64);

            let (chosen_depart, extra_h, reason) = if stop.max_hold_hours >= HOLD_STEP_H && idx + 1 < legs.len() {
                let (next_from, next_to, _) = legs[idx + 1];
                let next_s = leg_settings(s, next_from, next_to);
                let steps = (stop.max_hold_hours / HOLD_STEP_H).floor() as usize;
                let offsets: Vec<f64> = (0..=steps).map(|k| k as f64 * HOLD_STEP_H).collect();

                type HoldEval = (f64, DateTime<Utc>, Option<(Exploration, Measures, Stats, f64)>);
                let evals: Vec<HoldEval> = offsets
                    .par_iter()
                    .map(|&off| {
                        let cand_dep = base_depart + Duration::seconds((off * 3600.0).round() as i64);
                        let res = isochrone::explore(next_from, next_to, cand_dep, polar, env, land, &next_s, progress);
                        let eval = match res {
                            Ok(nex) if nex.arrived.is_some() => {
                                let nodes = &nex.arrived.as_ref().expect("checked").nodes;
                                let st = Stats::of(nodes);
                                let m = window::measure(nodes, &st, env, &weights, base_depart);
                                let score = window::cost(&m, &weights) + HOLD_TIEBREAK_PER_H * off;
                                Some((nex, m, st, score))
                            }
                            _ => None,
                        };
                        (off, cand_dep, eval)
                    })
                    .collect();

                let base_metrics = evals[0].2.as_ref().map(|(_, m, st, _)| (m, st));
                let best = evals
                    .iter()
                    .enumerate()
                    .filter_map(|(i, (_, _, ev))| ev.as_ref().map(|(_, _, _, score)| (i, *score)))
                    .min_by(|a, b| a.1.total_cmp(&b.1))
                    .map(|(i, _)| i);

                if let Some(best_i) = best {
                    let best_off = evals[best_i].0;
                    let best_dep = evals[best_i].1;
                    let best_ev = evals[best_i].2.as_ref().expect("checked");
                    let reason = explain_hold(min_wait_h, best_off, base_metrics, (&best_ev.1, &best_ev.2), &weights);
                    // Reuse the winning next-leg exploration so we don't recompute it.
                    let chosen_ex = evals.into_iter().nth(best_i).and_then(|(_, _, ev)| ev).map(|(nex, _, _, _)| nex);
                    precomputed_next = chosen_ex;
                    (best_dep, best_off, reason)
                } else {
                    (base_depart, 0.0, format!("Scheduled {min_wait_h:.0}h anchorage wait"))
                }
            } else {
                (base_depart, 0.0, format!("Scheduled {min_wait_h:.0}h anchorage wait"))
            };

            let (stay_max_tws_kn, stay_max_twd, stay_max_wave_m) = sample_stay(env, to, arrive, chosen_depart);
            stopovers.push(StopoverReport {
                name: stop.name.clone(),
                pos: to,
                arrive,
                depart: chosen_depart,
                min_wait_hours: min_wait_h,
                extra_hold_hours: extra_h,
                reason,
                stay_max_tws_kn,
                stay_max_twd,
                stay_max_wave_m,
            });

            stitched.push(Node {
                pos: to,
                time: chosen_depart,
                cog: 0.0,
                sog_kn: 0.0,
                heading: 0.0,
                tws_kn: 0.0,
                twd: 0.0,
                motoring: false,
                current: (0.0, 0.0),
            });
            leg_depart = chosen_depart;
        }
    }

    let step = Duration::minutes(s.step_minutes.round().max(1.0) as i64);
    let tree: Vec<TreeNode> = stitched
        .iter()
        .cloned()
        .enumerate()
        .map(|(i, node)| TreeNode { node, parent: i.checked_sub(1) })
        .collect();
    let arrived = if all_arrived {
        let distance_nm = stitched.windows(2).map(|w| w[0].pos.distance_nm(&w[1].pos)).sum();
        let motor_hours = stitched
            .windows(2)
            .filter(|w| w[1].motoring)
            .map(|w| (w[1].time - w[0].time).num_seconds() as f64 / 3600.0)
            .sum();
        let arrival = stitched.last().map_or(depart, |n| n.time);
        let direct_nm = start.distance_nm(&dest);
        Some(RouteResult { nodes: stitched, arrival, distance_nm, direct_nm, isochrones: Vec::new(), motor_hours })
    } else {
        None
    };

    let (fronts, joins, horizon, stalled) = if arrived.is_some() {
        (Vec::new(), Vec::new(), None, false)
    } else {
        let last = tree.len().saturating_sub(1);
        (vec![vec![last]], vec![Vec::new()], last_horizon, last_stalled)
    };

    Ok(Exploration {
        start,
        dest,
        depart,
        lead: Duration::zero(),
        step,
        tree,
        fronts,
        joins,
        arrived,
        horizon,
        stalled,
        nearest: None,
        stopovers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routing::isochrone::ConstantWind;
    use crate::routing::land::NoLand;
    use chrono::TimeZone;

    /// Wind is a 30 kn gale until `calm_at`, then a pleasant 12 kn breeze.
    struct PassingGale {
        calm_at: DateTime<Utc>,
    }

    impl Environment for PassingGale {
        fn wind(&self, _pos: &LatLon, t: DateTime<Utc>) -> Option<(f64, f64)> {
            if t < self.calm_at { Some((30.0, 0.0)) } else { Some((12.0, 0.0)) }
        }
    }

    #[test]
    fn empty_stopovers_matches_direct_explore() {
        let t0 = Utc.with_ymd_and_hms(2026, 11, 1, 12, 0, 0).unwrap();
        let start = LatLon::new(24.0, -110.0);
        let dest = LatLon::new(24.0, -109.6);
        let polar = Polar::generic_cruiser();
        let env = ConstantWind { kn: 12.0, from: 0.0 };
        let s = Settings { step_minutes: 30.0, ..Settings::default() };

        let direct = isochrone::explore(start, dest, t0, &polar, &env, &NoLand, &s, None).unwrap();
        let multi = explore_legs(start, dest, &[], t0, &polar, &env, &NoLand, &s, None).unwrap();

        assert_eq!(direct.arrived.is_some(), multi.arrived.is_some());
        let d = direct.arrived.unwrap();
        let m = multi.arrived.unwrap();
        assert_eq!(d.nodes.len(), m.nodes.len());
        assert_eq!(d.arrival, m.arrival);
        assert!(multi.stopovers.is_empty());
    }

    #[test]
    fn two_leg_passage_with_anchorage_wait_records_anchor_hours() {
        let t0 = Utc.with_ymd_and_hms(2026, 11, 1, 12, 0, 0).unwrap();
        let start = LatLon::new(24.0, -110.0);
        let mid = LatLon::new(24.0, -109.7);
        let dest = LatLon::new(24.0, -109.4);
        let stops = vec![Stopover { name: "Bay".into(), pos: mid, wait_hours: 12.0, max_hold_hours: 0.0 }];
        let polar = Polar::generic_cruiser();
        let env = ConstantWind { kn: 12.0, from: 0.0 };
        let s = Settings { step_minutes: 30.0, ..Settings::default() };

        let ex = explore_legs(start, dest, &stops, t0, &polar, &env, &NoLand, &s, None).unwrap();
        assert_eq!(ex.stopovers.len(), 1);
        assert_eq!(ex.stopovers[0].extra_hold_hours, 0.0);
        assert!((ex.stopovers[0].stay_max_tws_kn - 12.0).abs() < 1e-6);
        let res = ex.arrived.expect("multi-leg passage should arrive");
        let stats = Stats::of(&res.nodes);

        assert!((stats.anchor_hours - 12.0).abs() < 1e-6, "anchor_hours={}", stats.anchor_hours);
        assert!(stats.hours > stats.anchor_hours, "total hours should exceed wait time");
        assert!(stats.avg_sog_kn > 3.0, "avg_sog_kn should exclude anchor wait, got {}", stats.avg_sog_kn);
        assert!((stats.mean_tws_kn - 12.0).abs() < 0.5, "mean_tws_kn should exclude calm anchor wait, got {}", stats.mean_tws_kn);
    }

    #[test]
    fn weather_hold_waits_for_passing_gale_and_explains_reason() {
        let t0 = Utc.with_ymd_and_hms(2026, 11, 1, 12, 0, 0).unwrap();
        let start = LatLon::new(24.0, -110.0);
        let mid = LatLon::new(24.0, -109.7);
        let dest = LatLon::new(24.0, -109.4);
        // Gale persists for 24h after start (well into the post-arrival window), then drops to 12 kn.
        let env = PassingGale { calm_at: t0 + Duration::hours(24) };
        let stops = vec![Stopover { name: "Shelter".into(), pos: mid, wait_hours: 6.0, max_hold_hours: 24.0 }];
        let polar = Polar::generic_cruiser();
        let s = Settings { step_minutes: 30.0, weights: Some(Weights::comfortable()), ..Settings::default() };

        let ex = explore_legs(start, dest, &stops, t0, &polar, &env, &NoLand, &s, None).unwrap();
        let report = &ex.stopovers[0];
        assert!(report.extra_hold_hours >= 6.0, "expected hold past gale, got {}", report.extra_hold_hours);
        assert!(report.reason.contains("Held +"), "reason should explain hold: {}", report.reason);
        assert!(report.stay_max_tws_kn >= 29.0, "stay should record gale wind, got {}", report.stay_max_tws_kn);
        assert!(ex.arrived.is_some());
    }
}
