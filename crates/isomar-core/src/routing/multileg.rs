//! Multi-day passage routing with designated anchorage stopovers, weather-optimized
//! wait holds, and conditional bailout anchorages.
//!
//! Routes leg-by-leg between planned stopovers, holds the boat stationary at each
//! anchorage for at least `wait_hours` (and optionally evaluates extra weather-hold
//! departures up to `max_hold_hours`), optionally diverts into intermediate bailout
//! anchorages only when the direct leg turns severe or fails to arrive, records why
//! it waited and conditions at anchor, and stitches the full passage into a single
//! [`Exploration`].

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
use std::sync::atomic::Ordering;

/// Step between candidate extra weather-hold departures at an anchorage, in hours.
const HOLD_STEP_H: f64 = 6.0;
/// Small cost tiebreaker per extra hour held so the boat only delays when weather improves.
const HOLD_TIEBREAK_PER_H: f64 = 0.05;
/// Default maximum shelter wait window for a bailout anchorage when `max_hold_hours` is unset.
pub const DEFAULT_BAILOUT_HOLD_H: f64 = 36.0;
/// Minimum shelter duration considered when ducking into a bailout anchorage.
const MIN_BAILOUT_WAIT_H: f64 = 6.0;
/// Cap on extra forecast horizon requested solely for standby bailout anchorages.
const MAX_BAILOUT_FORECAST_H: f64 = 48.0;
/// Sustained strong-wind or rough-wave exposure (hours) that triggers evaluating bailouts.
const BAILOUT_TRIGGER_HOURS: f64 = 2.0;
/// Extra sea-cost margin required to justify diverting into a bailout when direct still arrives.
const BAILOUT_DETOUR_PENALTY_H: f64 = 1.0;

/// A designated anchorage stopover along a multi-day route.
#[derive(Clone, Debug, PartialEq)]
pub struct Stopover {
    pub name: String,
    pub pos: LatLon,
    pub wait_hours: f64,
    pub max_hold_hours: f64,
}

/// An optional refuge anchorage evaluated only when the direct leg turns bad or fails.
#[derive(Clone, Debug, PartialEq)]
pub struct Bailout {
    pub name: String,
    pub pos: LatLon,
    pub max_hold_hours: f64,
}

impl Bailout {
    pub fn effective_max_hold_h(&self) -> f64 {
        if self.max_hold_hours >= HOLD_STEP_H { self.max_hold_hours } else { DEFAULT_BAILOUT_HOLD_H }
    }
}

/// One segment between consecutive mandatory points, with any conditional bailouts along it.
#[derive(Clone, Debug, PartialEq)]
pub struct LegPlan {
    pub from: LatLon,
    pub to: LatLon,
    pub stop_after: Option<Stopover>,
    pub bailouts: Vec<Bailout>,
}

/// Summary of an anchorage stay (planned stopover or activated bailout) produced by routing.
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
    pub bailout: bool,
}

/// Status of a conditional bailout anchorage (activated or kept on standby).
#[derive(Clone, Debug, PartialEq)]
pub struct BailoutReport {
    pub name: String,
    pub pos: LatLon,
    pub used: bool,
    pub closest_time: Option<DateTime<Utc>>,
    pub closest_nm: f64,
    pub closest_bearing: Option<f64>,
    pub reason: String,
}

/// Extracts planned intermediate stopovers (`!bailout && wait_hours > 0`).
pub fn stopovers_of(route: &Route) -> Vec<Stopover> {
    if route.points.len() < 3 {
        return Vec::new();
    }
    route.points[1..route.points.len() - 1]
        .iter()
        .filter_map(|p| {
            if p.bailout {
                return None;
            }
            let wait_hours = p.wait_hours.filter(|&h| h > 0.0)?;
            let max_hold_hours = p.max_hold_hours.filter(|&h| h > 0.0).unwrap_or(0.0);
            Some(Stopover { name: p.name.clone(), pos: p.pos, wait_hours, max_hold_hours })
        })
        .collect()
}

/// Extracts conditional bailout anchorages (`bailout == true`) from intermediate waypoints.
pub fn bailouts_of(route: &Route) -> Vec<Bailout> {
    if route.points.len() < 3 {
        return Vec::new();
    }
    route.points[1..route.points.len() - 1]
        .iter()
        .filter(|p| p.bailout)
        .map(|p| Bailout { name: p.name.clone(), pos: p.pos, max_hold_hours: p.max_hold_hours.filter(|&h| h > 0.0).unwrap_or(0.0) })
        .collect()
}

/// Builds the ordered segment plan (mandatory stopovers plus bailouts grouped by segment).
pub fn legs_of(route: &Route) -> Vec<LegPlan> {
    if route.points.len() < 2 {
        return Vec::new();
    }
    let start = route.points[0].pos;
    let dest = route.points[route.points.len() - 1].pos;
    let mut legs = Vec::new();
    let mut from = start;
    let mut bailouts = Vec::new();

    for p in &route.points[1..route.points.len() - 1] {
        if p.bailout {
            bailouts.push(Bailout {
                name: p.name.clone(),
                pos: p.pos,
                max_hold_hours: p.max_hold_hours.filter(|&h| h > 0.0).unwrap_or(0.0),
            });
        } else if let Some(wait_hours) = p.wait_hours.filter(|&h| h > 0.0) {
            let max_hold_hours = p.max_hold_hours.filter(|&h| h > 0.0).unwrap_or(0.0);
            legs.push(LegPlan {
                from,
                to: p.pos,
                stop_after: Some(Stopover { name: p.name.clone(), pos: p.pos, wait_hours, max_hold_hours }),
                bailouts: std::mem::take(&mut bailouts),
            });
            from = p.pos;
        }
    }
    legs.push(LegPlan { from, to: dest, stop_after: None, bailouts });
    legs
}

/// Converts a plain stopover list into [`LegPlan`]s with no bailouts.
pub fn leg_plans_from_stops(start: LatLon, dest: LatLon, stops: &[Stopover]) -> Vec<LegPlan> {
    let mut legs = Vec::with_capacity(stops.len() + 1);
    let mut prev = start;
    for stop in stops {
        legs.push(LegPlan { from: prev, to: stop.pos, stop_after: Some(stop.clone()), bailouts: Vec::new() });
        prev = stop.pos;
    }
    legs.push(LegPlan { from: prev, to: dest, stop_after: None, bailouts: Vec::new() });
    legs
}

/// Total minimum hours spent waiting at anchor across all stopovers.
pub fn total_wait_hours(stops: &[Stopover]) -> f64 {
    stops.iter().map(|s| s.wait_hours.max(0.0)).sum()
}

/// Total maximum hours (min wait + weather hold) across all planned stopovers.
pub fn total_max_wait_hours(stops: &[Stopover]) -> f64 {
    stops.iter().map(|s| s.wait_hours.max(0.0) + s.max_hold_hours.max(0.0)).sum()
}

/// Extra forecast horizon to reserve for conditional bailout holds (bounded to avoid bloat).
pub fn extra_bailout_horizon_hours(legs: &[LegPlan]) -> f64 {
    legs.iter()
        .flat_map(|l| &l.bailouts)
        .map(Bailout::effective_max_hold_h)
        .fold(0.0, f64::max)
        .min(MAX_BAILOUT_FORECAST_H)
}

/// True when the segment `a -> b` represents a stationary wait at an anchorage
/// (as distinct from `Node::holding`, which waits under way against a foul stream).
pub fn is_anchored_leg(a: &Node, b: &Node) -> bool {
    b.sog_kn == 0.0 && b.tws_kn == 0.0 && b.current == (0.0, 0.0) && a.pos.distance_nm(&b.pos) < 1e-4
}

fn cancelled(progress: Option<&Progress>) -> bool {
    progress.is_some_and(|p| p.cancel.load(Ordering::Relaxed))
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

/// Finds the closest node on `nodes` to `target`, returning `(time, distance_nm, bearing_to_target)`.
fn closest_pass(nodes: &[Node], target: LatLon) -> (Option<DateTime<Utc>>, f64, Option<f64>) {
    let best = nodes
        .iter()
        .map(|n| (n, n.pos.distance_nm(&target)))
        .min_by(|a, b| a.1.total_cmp(&b.1));
    match best {
        Some((n, nm)) => {
            let brg = (nm > 0.05).then(|| n.pos.bearing_to(&target));
            (Some(n.time), nm, brg)
        }
        None => (None, 0.0, None),
    }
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
    let reasons = compare_reasons((bm, bs), (cm, cs), w);
    if reasons.is_empty() {
        format!("Held +{extra_h:.0}h (peak {:.0} kn vs {:.0} kn)", cs.max_tws_kn, bs.max_tws_kn)
    } else {
        format!("Held +{extra_h:.0}h: {}", reasons.join("; "))
    }
}

fn compare_reasons(base: (&Measures, &Stats), chosen: (&Measures, &Stats), w: &Weights) -> Vec<String> {
    let (bm, bs) = base;
    let (cm, _cs) = chosen;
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
    diffs.into_iter().take(2).map(|(_, r)| r).collect()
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

fn stationary_node(pos: LatLon, time: DateTime<Utc>) -> Node {
    Node {
        pos,
        time,
        cog: 0.0,
        sog_kn: 0.0,
        heading: 0.0,
        tws_kn: 0.0,
        twd: 0.0,
        motoring: false,
        current: (0.0, 0.0),
    }
}

fn needs_bailout(direct_arrived: bool, stats: Option<&Stats>, measures: Option<&Measures>, s: &Settings) -> bool {
    if !direct_arrived {
        return true;
    }
    let (Some(st), Some(m)) = (stats, measures) else { return false };
    st.max_tws_kn >= s.max_wind_kn
        || m.strong_wind_hours >= BAILOUT_TRIGGER_HOURS
        || m.wave_hours.unwrap_or(0.0) >= BAILOUT_TRIGGER_HOURS
}

fn combined_sea_metrics(leg1: &Stats, m1: &Measures, leg2: &Stats, m2: &Measures) -> (f64, f64, f64) {
    let strong_wind_h = m1.strong_wind_hours + m2.strong_wind_hours;
    let wave_h = m1.wave_hours.unwrap_or(0.0) + m2.wave_hours.unwrap_or(0.0);
    let max_tws_kn = leg1.max_tws_kn.max(leg2.max_tws_kn);
    (strong_wind_h, wave_h, max_tws_kn)
}

struct LegTreeState {
    tree: Vec<TreeNode>,
    fronts: Vec<Vec<usize>>,
    joins: Vec<Vec<bool>>,
    front_times: Vec<DateTime<Utc>>,
    tail_idx: Option<usize>,
}

impl LegTreeState {
    fn new() -> Self {
        Self { tree: Vec::new(), fronts: Vec::new(), joins: Vec::new(), front_times: Vec::new(), tail_idx: None }
    }

    fn append_exploration(&mut self, ex: &Exploration, leg_nodes: &[Node]) {
        let base = self.tree.len();
        let attach = self.tail_idx;
        for tn in &ex.tree {
            let parent = match tn.parent {
                Some(p) => Some(base + p),
                None => attach,
            };
            self.tree.push(TreeNode { node: tn.node.clone(), parent });
        }
        let step_ms = ex.step.num_milliseconds();
        for (k, (f, j)) in ex.fronts.iter().zip(&ex.joins).enumerate() {
            self.fronts.push(f.iter().map(|&idx| base + idx).collect());
            self.joins.push(j.clone());
            let t = ex.front_times.get(k).copied().unwrap_or_else(|| ex.depart + ex.lead + Duration::milliseconds(step_ms * (k as i64 + 1)));
            self.front_times.push(t);
        }
        // Locate the leaf in `self.tree[base..]` matching the winning leg's end so the next leg chains back to `start`.
        let mut next_tail = leg_nodes.iter().rev().find_map(|n| {
            self.tree[base..]
                .iter()
                .rposition(|tn| tn.node.time == n.time && tn.node.pos.distance_nm(&n.pos) < 1e-4)
                .map(|rel| base + rel)
        });
        if next_tail.is_none() && !self.tree[base..].is_empty() {
            next_tail = Some(self.tree.len() - 1);
        }
        if let Some(last_node) = leg_nodes.last() {
            let matches_tail = next_tail.is_some_and(|i| self.tree[i].node.time == last_node.time && self.tree[i].node.pos.distance_nm(&last_node.pos) < 1e-4);
            if !matches_tail {
                let idx = self.tree.len();
                self.tree.push(TreeNode { node: last_node.clone(), parent: next_tail.or(attach) });
                next_tail = Some(idx);
            }
        }
        self.tail_idx = next_tail;
    }

    fn push_stationary(&mut self, node: Node) {
        let idx = self.tree.len();
        self.tree.push(TreeNode { node, parent: self.tail_idx });
        self.tail_idx = Some(idx);
    }
}

struct BailoutChoice<'a> {
    bailout: &'a Bailout,
    ex1: Exploration,
    ex2: Exploration,
    leg1_nodes: Vec<Node>,
    leg2_nodes: Vec<Node>,
    arrive_b: DateTime<Utc>,
    depart_b: DateTime<Utc>,
    wait_h: f64,
    score: f64,
    reason: String,
}

/// Evaluates whether diverting into any bailout on `leg` improves over the direct leg.
#[allow(clippy::too_many_arguments)]
fn try_bailouts<'a>(
    leg: &'a LegPlan,
    leg_depart: DateTime<Utc>,
    direct_arrived: bool,
    direct_metrics: Option<(&Measures, &Stats, f64)>,
    polar: &Polar,
    env: &dyn Environment,
    land: &dyn Land,
    s: &Settings,
    weights: &Weights,
    progress: Option<&Progress>,
) -> Result<(Option<BailoutChoice<'a>>, Vec<String>), RouteError> {
    let mut sea_weights = weights.clone();
    sea_weights.waiting = 0.0;

    let mut notes = vec![String::new(); leg.bailouts.len()];
    let mut best: Option<BailoutChoice<'a>> = None;

    for (bi, b) in leg.bailouts.iter().enumerate() {
        if cancelled(progress) {
            return Err(RouteError::Cancelled);
        }
        let s1 = leg_settings(s, leg.from, b.pos);
        let ex1 = match isochrone::explore(leg.from, b.pos, leg_depart, polar, env, land, &s1, progress) {
            Ok(ex) => ex,
            Err(RouteError::Cancelled) => return Err(RouteError::Cancelled),
            Err(_) => {
                notes[bi] = "Standby · could not route into bailout".into();
                continue;
            }
        };
        let Some(r1) = ex1.arrived.as_ref() else {
            notes[bi] = "Standby · could not reach bailout".into();
            continue;
        };
        let _ = r1;
        let (leg1_nodes, ex1) = {
            let mut ex1 = ex1;
            let nodes = ex1.arrived.take().map(|r| r.nodes).expect("checked");
            (nodes, ex1)
        };
        let arrive_b = leg1_nodes.last().map_or(leg_depart, |n| n.time);
        let st1 = Stats::of(&leg1_nodes);
        let m1 = window::measure(&leg1_nodes, &st1, env, &sea_weights, leg_depart);
        let c1 = window::cost(&m1, &sea_weights);

        let max_hold = b.effective_max_hold_h();
        let steps = ((max_hold - MIN_BAILOUT_WAIT_H) / HOLD_STEP_H).floor().max(0.0) as usize;
        let waits: Vec<f64> = (0..=steps).map(|k| MIN_BAILOUT_WAIT_H + k as f64 * HOLD_STEP_H).collect();
        let s2 = leg_settings(s, b.pos, leg.to);
        let coarse_s2 = passage::coarse_scan_settings(&s2, b.pos.distance_nm(&leg.to), s.allow_hold);
        let use_coarse_bail = waits.len() > 2 && (coarse_s2.heading_step_deg > s2.heading_step_deg || coarse_s2.cell_nm > s2.cell_nm);
        let screen_s2 = if use_coarse_bail { &coarse_s2 } else { &s2 };

        type BailEval = (f64, DateTime<Utc>, Option<(Exploration, Vec<Node>, Measures, Stats, f64)>);
        let evals: Vec<BailEval> = waits
            .par_iter()
            .map(|&wait_h| {
                let dep_b = arrive_b + Duration::seconds((wait_h * 3600.0).round() as i64);
                let res = isochrone::explore(b.pos, leg.to, dep_b, polar, env, land, screen_s2, progress);
                let eval = match res {
                    Ok(mut ex2) if ex2.arrived.is_some() => {
                        let nodes2 = ex2.arrived.take().expect("checked").nodes;
                        let st2 = Stats::of(&nodes2);
                        let m2 = window::measure(&nodes2, &st2, env, &sea_weights, dep_b);
                        let c2 = window::cost(&m2, &sea_weights);
                        let score = c1 + c2 + HOLD_TIEBREAK_PER_H * (wait_h - MIN_BAILOUT_WAIT_H);
                        Some((ex2, nodes2, m2, st2, score))
                    }
                    _ => None,
                };
                (wait_h, dep_b, eval)
            })
            .collect();

        if cancelled(progress) {
            return Err(RouteError::Cancelled);
        }

        let Some((wait_h, dep_b, Some((mut ex2, mut leg2_nodes, mut m2, mut st2, mut score)))) = evals.into_iter().filter(|e| e.2.is_some()).min_by(|a, b| {
            let sa = a.2.as_ref().expect("checked").4;
            let sb = b.2.as_ref().expect("checked").4;
            sa.total_cmp(&sb)
        }) else {
            notes[bi] = "Standby · continuation from bailout did not reach next stop".into();
            continue;
        };
        if use_coarse_bail
            && let Ok(mut full_ex2) = isochrone::explore(b.pos, leg.to, dep_b, polar, env, land, &s2, progress)
            && full_ex2.arrived.is_some()
        {
            let nodes2 = full_ex2.arrived.take().expect("checked").nodes;
            let full_st2 = Stats::of(&nodes2);
            let full_m2 = window::measure(&nodes2, &full_st2, env, &sea_weights, dep_b);
            let full_c2 = window::cost(&full_m2, &sea_weights);
            score = c1 + full_c2 + HOLD_TIEBREAK_PER_H * (wait_h - MIN_BAILOUT_WAIT_H);
            ex2 = full_ex2;
            leg2_nodes = nodes2;
            m2 = full_m2;
            st2 = full_st2;
        }

        let (cand_sw, cand_wv, cand_tws) = combined_sea_metrics(&st1, &m1, &st2, &m2);
        let (improves, reason) = match direct_metrics {
            None => (true, format!("Bailout triggered ({wait_h:.0}h shelter): direct leg did not reach next stop")),
            Some((dm, dst, d_cost)) => {
                let d_wv = dm.wave_hours.unwrap_or(0.0);
                let cuts_hazard = cand_sw + 0.25 < dm.strong_wind_hours || cand_wv + 0.25 < d_wv || cand_tws + 2.0 < dst.max_tws_kn;
                let lower_cost = (score + BAILOUT_DETOUR_PENALTY_H) < d_cost;
                if cuts_hazard && lower_cost {
                    let mut comb_m = Measures {
                        hours: m1.hours + m2.hours,
                        upwind_hours: m1.upwind_hours + m2.upwind_hours,
                        engine_hours: m1.engine_hours + m2.engine_hours,
                        strong_wind_hours: cand_sw,
                        gust_hours: match (m1.gust_hours, m2.gust_hours) {
                            (Some(a), Some(b)) => Some(a + b),
                            (Some(a), None) => Some(a),
                            (None, Some(b)) => Some(b),
                            (None, None) => None,
                        },
                        max_gust_kn: match (m1.max_gust_kn, m2.max_gust_kn) {
                            (Some(a), Some(b)) => Some(a.max(b)),
                            (a, b) => a.or(b),
                        },
                        wave_hours: (m1.wave_hours.is_some() || m2.wave_hours.is_some()).then_some(cand_wv),
                        max_wave_m: match (m1.max_wave_m, m2.max_wave_m) {
                            (Some(a), Some(b)) => Some(a.max(b)),
                            (a, b) => a.or(b),
                        },
                        night_hours: m1.night_hours + m2.night_hours,
                        dark_endpoints: m1.dark_endpoints + m2.dark_endpoints,
                        manoeuvres: m1.manoeuvres + m2.manoeuvres,
                        waiting_hours: 0.0,
                        hold_hours: m1.hold_hours + m2.hold_hours,
                        wind_against_tide_hours: m1.wind_against_tide_hours + m2.wind_against_tide_hours,
                    };
                    if comb_m.wave_hours.is_none() && dm.wave_hours.is_some() {
                        comb_m.wave_hours = Some(0.0);
                    }
                    let comb_st = Stats { max_tws_kn: cand_tws, ..Stats::default() };
                    let diffs = compare_reasons((dm, dst), (&comb_m, &comb_st), &sea_weights);
                    let why = if diffs.is_empty() {
                        format!("peak {cand_tws:.0} kn vs {:.0} kn direct", dst.max_tws_kn)
                    } else {
                        diffs.join("; ")
                    };
                    (true, format!("Bailout triggered ({wait_h:.0}h shelter): {why}"))
                } else {
                    notes[bi] = format!("Standby · diverting did not improve conditions (direct peak {:.0} kn)", dst.max_tws_kn);
                    (false, String::new())
                }
            }
        };

        if improves && best.as_ref().is_none_or(|cur| score < cur.score) {
            best = Some(BailoutChoice {
                bailout: b,
                ex1,
                ex2,
                leg1_nodes,
                leg2_nodes,
                arrive_b,
                depart_b: dep_b,
                wait_h,
                score,
                reason,
            });
        }
        let _ = direct_arrived;
    }

    Ok((best, notes))
}

/// Routes from `start` to `dest` pausing at each planned stopover for at least its `wait_hours`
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
    let legs = leg_plans_from_stops(start, dest, stops);
    explore_route_legs(&legs, depart, polar, env, land, s, progress)
}

/// Routes an ordered [`LegPlan`] slice, evaluating planned stopover weather holds
/// and conditional bailout anchorages along each segment.
#[allow(clippy::too_many_arguments)]
pub fn explore_route_legs(
    legs: &[LegPlan],
    depart: DateTime<Utc>,
    polar: &Polar,
    env: &dyn Environment,
    land: &dyn Land,
    s: &Settings,
    progress: Option<&Progress>,
) -> Result<Exploration, RouteError> {
    let Some(first_leg) = legs.first() else {
        return Err(RouteError::InvalidSettings("route has no legs".into()));
    };
    let start = first_leg.from;
    let dest = legs.last().expect("non-empty").to;

    // Fast path: single leg with no stopover and no bailouts.
    if legs.len() == 1 && first_leg.stop_after.is_none() && first_leg.bailouts.is_empty() {
        return isochrone::explore(start, dest, depart, polar, env, land, s, progress);
    }

    let weights = s.weights.clone().unwrap_or_else(Weights::comfortable);
    let mut leg_depart = depart;
    let mut stitched: Vec<Node> = Vec::new();
    let mut tree_state = LegTreeState::new();
    let mut stopovers: Vec<StopoverReport> = Vec::new();
    let mut bailout_reports: Vec<BailoutReport> = Vec::new();
    let mut all_arrived = true;
    let mut last_stalled = false;
    let mut last_horizon: Option<DateTime<Utc>> = None;
    let mut precomputed_next: Option<Exploration> = None;

    for idx in 0..legs.len() {
        let leg = &legs[idx];
        let (from, to) = (leg.from, leg.to);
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

        let ex_ref = ex.clone();
        let (mut leg_nodes, mut leg_arrived, stalled, horizon) = extract_leg_nodes(ex, from, to, leg_depart);
        if !leg_arrived {
            last_stalled = stalled;
            last_horizon = horizon;
        }
        struct UsedBailoutTrees {
            ex1: Exploration,
            leg1: Vec<Node>,
            wait_node: Node,
            ex2: Exploration,
            leg2: Vec<Node>,
        }
        let mut used_bailout_trees: Option<UsedBailoutTrees> = None;

        // Check conditional bailout anchorages on this segment before stitching it in.
        if !leg.bailouts.is_empty() {
            let mut sea_weights = weights.clone();
            sea_weights.waiting = 0.0;
            let (direct_st, direct_m, direct_cost) = if leg_arrived {
                let st = Stats::of(&leg_nodes);
                let m = window::measure(&leg_nodes, &st, env, &sea_weights, leg_depart);
                let c = window::cost(&m, &sea_weights);
                (Some(st), Some(m), Some(c))
            } else {
                (None, None, None)
            };

            let trigger = needs_bailout(leg_arrived, direct_st.as_ref(), direct_m.as_ref(), s);
            if trigger {
                let direct_tuple = match (direct_m.as_ref(), direct_st.as_ref(), direct_cost) {
                    (Some(m), Some(st), Some(c)) => Some((m, st, c)),
                    _ => None,
                };
                let (chosen, notes) = try_bailouts(leg, leg_depart, leg_arrived, direct_tuple, polar, env, land, s, &weights, progress)?;
                if let Some(win) = chosen {
                    let (stay_max_tws_kn, stay_max_twd, stay_max_wave_m) = sample_stay(env, win.bailout.pos, win.arrive_b, win.depart_b);
                    stopovers.push(StopoverReport {
                        name: win.bailout.name.clone(),
                        pos: win.bailout.pos,
                        arrive: win.arrive_b,
                        depart: win.depart_b,
                        min_wait_hours: 0.0,
                        extra_hold_hours: win.wait_h,
                        reason: win.reason.clone(),
                        stay_max_tws_kn,
                        stay_max_twd,
                        stay_max_wave_m,
                        bailout: true,
                    });

                    let wait_node = stationary_node(win.bailout.pos, win.depart_b);
                    let mut combined = win.leg1_nodes.clone();
                    combined.push(wait_node.clone());
                    if win.leg2_nodes.len() > 1 {
                        combined.extend(win.leg2_nodes.iter().skip(1).cloned());
                    }
                    used_bailout_trees = Some(UsedBailoutTrees { ex1: win.ex1, leg1: win.leg1_nodes, wait_node, ex2: win.ex2, leg2: win.leg2_nodes });

                    for (bi, b) in leg.bailouts.iter().enumerate() {
                        if b.pos == win.bailout.pos && b.name == win.bailout.name {
                            bailout_reports.push(BailoutReport {
                                name: b.name.clone(),
                                pos: b.pos,
                                used: true,
                                closest_time: Some(win.arrive_b),
                                closest_nm: 0.0,
                                closest_bearing: None,
                                reason: win.reason.clone(),
                            });
                        } else {
                            let (closest_time, closest_nm, closest_bearing) = closest_pass(&combined, b.pos);
                            let reason = if notes[bi].is_empty() {
                                format!("Standby · used {} instead", win.bailout.name)
                            } else {
                                notes[bi].clone()
                            };
                            bailout_reports.push(BailoutReport {
                                name: b.name.clone(),
                                pos: b.pos,
                                used: false,
                                closest_time,
                                closest_nm,
                                closest_bearing,
                                reason,
                            });
                        }
                    }

                    leg_nodes = combined;
                    leg_arrived = true;
                } else {
                    for (bi, b) in leg.bailouts.iter().enumerate() {
                        let (closest_time, closest_nm, closest_bearing) = closest_pass(&leg_nodes, b.pos);
                        let reason = if notes[bi].is_empty() {
                            "Standby · diverting did not improve conditions".into()
                        } else {
                            notes[bi].clone()
                        };
                        bailout_reports.push(BailoutReport {
                            name: b.name.clone(),
                            pos: b.pos,
                            used: false,
                            closest_time,
                            closest_nm,
                            closest_bearing,
                            reason,
                        });
                    }
                }
            } else {
                let peak = direct_st.as_ref().map_or(0.0, |st| st.max_tws_kn);
                for b in &leg.bailouts {
                    let (closest_time, closest_nm, closest_bearing) = closest_pass(&leg_nodes, b.pos);
                    bailout_reports.push(BailoutReport {
                        name: b.name.clone(),
                        pos: b.pos,
                        used: false,
                        closest_time,
                        closest_nm,
                        closest_bearing,
                        reason: format!("Standby · within limits (leg peak {peak:.0} kn)"),
                    });
                }
            }
        }

        if let Some(bt) = used_bailout_trees {
            tree_state.append_exploration(&bt.ex1, &bt.leg1);
            tree_state.push_stationary(bt.wait_node);
            tree_state.append_exploration(&bt.ex2, &bt.leg2);
        } else {
            tree_state.append_exploration(&ex_ref, &leg_nodes);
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

        if let Some(stop) = &leg.stop_after {
            let arrive = stitched.last().map_or(leg_depart, |n| n.time);
            let min_wait_h = stop.wait_hours.max(0.0);
            let base_depart = arrive + Duration::seconds((min_wait_h * 3600.0).round() as i64);

            let (chosen_depart, extra_h, reason) = if stop.max_hold_hours >= HOLD_STEP_H && idx + 1 < legs.len() {
                let next_leg = &legs[idx + 1];
                let (next_from, next_to) = (next_leg.from, next_leg.to);
                let next_s = leg_settings(s, next_from, next_to);
                let steps = (stop.max_hold_hours / HOLD_STEP_H).floor() as usize;
                let offsets: Vec<f64> = (0..=steps).map(|k| k as f64 * HOLD_STEP_H).collect();
                let coarse_next = passage::coarse_scan_settings(&next_s, next_from.distance_nm(&next_to), s.allow_hold);
                let use_coarse_hold = offsets.len() > 2 && (coarse_next.heading_step_deg > next_s.heading_step_deg || coarse_next.cell_nm > next_s.cell_nm);
                let screen_next = if use_coarse_hold { &coarse_next } else { &next_s };

                type HoldCandidate = (Exploration, Measures, Stats, f64);
                type HoldEval = (f64, DateTime<Utc>, Option<HoldCandidate>);
                let mut evals: Vec<HoldEval> = offsets
                    .par_iter()
                    .map(|&off| {
                        let cand_dep = base_depart + Duration::seconds((off * 3600.0).round() as i64);
                        let res = isochrone::explore(next_from, next_to, cand_dep, polar, env, land, screen_next, progress);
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

                if use_coarse_hold {
                    // Stage 2: refine the top 2 hold candidates at full resolution so the chosen
                    // continuation leg is 100% full precision.
                    let mut ranked: Vec<(f64, usize)> = evals
                        .iter()
                        .enumerate()
                        .filter_map(|(i, (_, _, ev))| ev.as_ref().map(|(_, _, _, sc)| (*sc, i)))
                        .collect();
                    ranked.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
                    let top_ids: Vec<usize> = ranked.into_iter().take(2).map(|(_, i)| i).collect();
                    let refined: Vec<(usize, Option<HoldCandidate>)> = top_ids
                        .par_iter()
                        .map(|&i| {
                            let (off, cand_dep) = (evals[i].0, evals[i].1);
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
                            (i, eval)
                        })
                        .collect();
                    for (i, ev) in refined {
                        if ev.is_some() {
                            evals[i].2 = ev;
                        }
                    }
                }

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
                bailout: false,
            });

            let wait_node = stationary_node(to, chosen_depart);
            tree_state.push_stationary(wait_node.clone());
            stitched.push(wait_node);
            leg_depart = chosen_depart;
        }
    }

    let step = Duration::minutes(s.step_minutes.round().max(1.0) as i64);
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

    let (tree, fronts, joins, front_times, horizon, stalled) = if arrived.is_some() {
        (tree_state.tree, tree_state.fronts, tree_state.joins, tree_state.front_times, None, false)
    } else if tree_state.fronts.is_empty() {
        let last = tree_state.tree.len().saturating_sub(1);
        let t = tree_state.tree.last().map_or(depart, |tn| tn.node.time);
        (tree_state.tree, vec![vec![last]], vec![Vec::new()], vec![t], last_horizon, last_stalled)
    } else {
        (tree_state.tree, tree_state.fronts, tree_state.joins, tree_state.front_times, last_horizon, last_stalled)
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
        front_times,
        stopovers,
        bailouts: bailout_reports,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nav::model::RoutePoint;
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
        assert!(multi.bailouts.is_empty());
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
        assert!(!ex.stopovers[0].bailout);
        assert_eq!(ex.stopovers[0].extra_hold_hours, 0.0);
        assert!((ex.stopovers[0].stay_max_tws_kn - 12.0).abs() < 1e-6);
        let res = ex.arrived.as_ref().expect("multi-leg passage should arrive");
        let stats = Stats::of(&res.nodes);

        assert!((stats.anchor_hours - 12.0).abs() < 1e-6, "anchor_hours={}", stats.anchor_hours);
        assert!(stats.hours > stats.anchor_hours, "total hours should exceed wait time");
        assert!((stats.avg_sog_kn) > 3.0, "avg_sog_kn should exclude anchor wait, got {}", stats.avg_sog_kn);
        assert!((stats.mean_tws_kn - 12.0).abs() < 0.5, "mean_tws_kn should exclude calm anchor wait, got {}", stats.mean_tws_kn);
        assert!(!ex.fronts.is_empty(), "multi-leg route must retain isochrone fronts");
        assert_eq!(ex.fronts.len(), ex.joins.len());
        assert_eq!(ex.fronts.len(), ex.front_times.len());
        assert!(ex.front_times.windows(2).all(|w| w[0] <= w[1]), "front_times must be non-decreasing");
        let last_front_node = ex.fronts.last().and_then(|f| f.first()).copied().unwrap();
        let traced = ex.path_to(last_front_node);
        assert!(traced[0].pos.distance_nm(&start) < 0.5, "path_to on leg 2 front must trace back to start");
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

    #[test]
    fn bailout_stays_on_standby_in_fair_weather_and_records_closest_pass() {
        let t0 = Utc.with_ymd_and_hms(2026, 11, 1, 12, 0, 0).unwrap();
        let start = LatLon::new(24.0, -110.0);
        let refuge = LatLon::new(24.1, -109.7);
        let dest = LatLon::new(24.0, -109.4);
        let legs = vec![LegPlan {
            from: start,
            to: dest,
            stop_after: None,
            bailouts: vec![Bailout { name: "Refuge Cove".into(), pos: refuge, max_hold_hours: 24.0 }],
        }];
        let polar = Polar::generic_cruiser();
        let env = ConstantWind { kn: 12.0, from: 0.0 };
        let s = Settings { step_minutes: 30.0, weights: Some(Weights::comfortable()), ..Settings::default() };

        let ex = explore_route_legs(&legs, t0, &polar, &env, &NoLand, &s, None).unwrap();
        assert!(ex.arrived.is_some());
        assert!(ex.stopovers.is_empty(), "fair weather must skip bailout");
        assert_eq!(ex.bailouts.len(), 1);
        assert!(!ex.bailouts[0].used);
        assert!(ex.bailouts[0].closest_time.is_some());
        assert!(ex.bailouts[0].closest_nm > 1.0 && ex.bailouts[0].closest_nm < 10.0, "closest_nm={}", ex.bailouts[0].closest_nm);
        assert!(ex.bailouts[0].closest_bearing.is_some());
        assert!(ex.bailouts[0].reason.contains("within limits"), "{}", ex.bailouts[0].reason);
    }

    #[test]
    fn bailout_activates_during_passing_gale_and_shelters_until_calm() {
        let t0 = Utc.with_ymd_and_hms(2026, 11, 1, 12, 0, 0).unwrap();
        let start = LatLon::new(24.0, -110.0);
        let refuge = LatLon::new(24.02, -109.85);
        let dest = LatLon::new(24.0, -109.1);
        // Gale hits for 18h (so direct 54nm leg spends >2h in 30kn), then clears to 12kn.
        let env = PassingGale { calm_at: t0 + Duration::hours(18) };
        let legs = vec![LegPlan {
            from: start,
            to: dest,
            stop_after: None,
            bailouts: vec![Bailout { name: "Tortugas".into(), pos: refuge, max_hold_hours: 30.0 }],
        }];
        let polar = Polar::generic_cruiser();
        let s = Settings { step_minutes: 30.0, weights: Some(Weights::comfortable()), ..Settings::default() };

        let ex = explore_route_legs(&legs, t0, &polar, &env, &NoLand, &s, None).unwrap();
        assert!(ex.arrived.is_some());
        assert_eq!(ex.stopovers.len(), 1, "bailout should appear as activated stopover");
        assert!(ex.stopovers[0].bailout);
        assert!(ex.stopovers[0].extra_hold_hours >= 12.0, "hold={}", ex.stopovers[0].extra_hold_hours);
        assert_eq!(ex.bailouts.len(), 1);
        assert!(ex.bailouts[0].used);
        assert!(ex.bailouts[0].reason.contains("Bailout triggered"), "{}", ex.bailouts[0].reason);
        let stats = Stats::of(&ex.arrived.unwrap().nodes);
        assert!(stats.anchor_hours >= 12.0, "anchor_hours={}", stats.anchor_hours);
    }

    #[test]
    fn legs_of_groups_bailouts_between_planned_stops() {
        let mut r = Route::new("Baja");
        let mut b1 = RoutePoint::new("B1", LatLon::new(24.0, -109.8));
        b1.bailout = true;
        let mut s1 = RoutePoint::new("S1", LatLon::new(24.0, -109.5));
        s1.wait_hours = Some(12.0);
        let mut b2 = RoutePoint::new("B2", LatLon::new(24.0, -109.2));
        b2.bailout = true;
        r.points = vec![
            RoutePoint::new("Start", LatLon::new(24.0, -110.0)),
            b1,
            RoutePoint::new("Pass", LatLon::new(24.0, -109.6)),
            s1,
            b2,
            RoutePoint::new("Dest", LatLon::new(24.0, -109.0)),
        ];
        let legs = legs_of(&r);
        assert_eq!(legs.len(), 2);
        assert_eq!(legs[0].bailouts.len(), 1);
        assert_eq!(legs[0].bailouts[0].name, "B1");
        assert_eq!(legs[0].stop_after.as_ref().unwrap().name, "S1");
        assert_eq!(legs[1].bailouts.len(), 1);
        assert_eq!(legs[1].bailouts[0].name, "B2");
        assert!(legs[1].stop_after.is_none());
        assert_eq!(stopovers_of(&r).len(), 1);
        assert_eq!(bailouts_of(&r).len(), 2);
    }

    #[test]
    fn bailout_activates_when_direct_leg_cannot_pass_gale() {
        let t0 = Utc.with_ymd_and_hms(2026, 11, 1, 12, 0, 0).unwrap();
        let start = LatLon::new(24.0, -110.0);
        let refuge = LatLon::new(24.0, -109.97);
        let dest = LatLon::new(24.0, -109.5);
        // Fair 12 kn for 1h (reachable refuge ~1.8 nm away), then 30 kn gale for 12h (blocks direct leg when max_wind_kn = 25), then 12 kn again.
        let env = SquallLine { gale_start: t0 + Duration::hours(1), gale_end: t0 + Duration::hours(13) };
        let legs = vec![LegPlan {
            from: start,
            to: dest,
            stop_after: None,
            bailouts: vec![Bailout { name: "Lee Bay".into(), pos: refuge, max_hold_hours: 24.0 }],
        }];
        let polar = Polar::generic_cruiser();
        let s = Settings { step_minutes: 30.0, max_wind_kn: 25.0, weights: Some(Weights::comfortable()), ..Settings::default() };

        // Ensure direct leg stalls, while refuge is reachable before the gale hits.
        let direct = isochrone::explore(start, dest, t0, &polar, &env, &NoLand, &s, None).unwrap();
        assert!(direct.arrived.is_none(), "direct leg should be blocked by gale");

        let ex = explore_route_legs(&legs, t0, &polar, &env, &NoLand, &s, None).unwrap();
        assert!(ex.arrived.is_some(), "bailout + shelter should reach destination");
        assert_eq!(ex.stopovers.len(), 1);
        assert!(ex.stopovers[0].bailout);
        assert_eq!(ex.bailouts.len(), 1);
        assert!(ex.bailouts[0].used);
        assert!(ex.bailouts[0].reason.contains("did not reach next stop"), "{}", ex.bailouts[0].reason);
    }

    /// Fair 12 kn for the first hour (enough to duck into a nearby refuge), then a 30 kn gale until +12h, then 12 kn again.
    struct SquallLine {
        gale_start: DateTime<Utc>,
        gale_end: DateTime<Utc>,
    }

    impl Environment for SquallLine {
        fn wind(&self, _pos: &LatLon, t: DateTime<Utc>) -> Option<(f64, f64)> {
            if t >= self.gale_start && t < self.gale_end { Some((30.0, 0.0)) } else { Some((12.0, 0.0)) }
        }
    }
}
