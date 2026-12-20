//! Multi-day passage routing with designated anchorage stopovers and wait times.
//!
//! Routes leg-by-leg between intermediate stopovers, holds the boat stationary at
//! each anchorage for its configured `wait_hours`, and stitches the full passage
//! into a single [`Exploration`] so existing preview, playback, statistics, GPX
//! export, and `window::scan` machinery all work seamlessly.

use super::isochrone::{self, Environment, Exploration, Node, Progress, RouteError, RouteResult, Settings, TreeNode};
use super::land::Land;
use super::passage;
use super::polar::Polar;
use crate::geo::LatLon;
use crate::nav::model::Route;
use chrono::{DateTime, Duration, Utc};

/// A designated anchorage stopover along a multi-day route.
#[derive(Clone, Debug, PartialEq)]
pub struct Stopover {
    pub name: String,
    pub pos: LatLon,
    pub wait_hours: f64,
}

/// Extracts intermediate waypoints (`1..len-1`) with a positive `wait_hours`.
pub fn stopovers_of(route: &Route) -> Vec<Stopover> {
    if route.points.len() < 3 {
        return Vec::new();
    }
    route.points[1..route.points.len() - 1]
        .iter()
        .filter_map(|p| {
            let h = p.wait_hours.filter(|&h| h > 0.0)?;
            Some(Stopover { name: p.name.clone(), pos: p.pos, wait_hours: h })
        })
        .collect()
}

/// Total hours spent waiting at anchor across all stopovers.
pub fn total_wait_hours(stops: &[Stopover]) -> f64 {
    stops.iter().map(|s| s.wait_hours.max(0.0)).sum()
}

/// True when the segment `a -> b` represents a stationary wait at an anchorage
/// (as distinct from `Node::holding`, which waits under way against a foul stream).
pub fn is_anchored_leg(a: &Node, b: &Node) -> bool {
    b.sog_kn == 0.0 && b.tws_kn == 0.0 && b.current == (0.0, 0.0) && a.pos.distance_nm(&b.pos) < 1e-4
}

/// Routes from `start` to `dest` pausing at each stopover for its `wait_hours`.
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

    let mut legs: Vec<(LatLon, LatLon, f64)> = Vec::with_capacity(stops.len() + 1);
    let mut prev = start;
    for stop in stops {
        legs.push((prev, stop.pos, stop.wait_hours.max(0.0)));
        prev = stop.pos;
    }
    legs.push((prev, dest, 0.0));

    let mut leg_depart = depart;
    let mut stitched: Vec<Node> = Vec::new();
    let mut all_arrived = true;
    let mut last_stalled = false;
    let mut last_horizon: Option<DateTime<Utc>> = None;

    for (idx, (from, to, wait_h)) in legs.into_iter().enumerate() {
        let mut leg_s = s.clone();
        let suggested = passage::settings_for_distance(from.distance_nm(&to));
        leg_s.step_minutes = leg_s.step_minutes.min(suggested.step_minutes);
        leg_s.cell_nm = leg_s.cell_nm.min(suggested.cell_nm);

        let ex = match isochrone::explore(from, to, leg_depart, polar, env, land, &leg_s, progress) {
            Ok(ex) => ex,
            Err(RouteError::NoWeather | RouteError::ForecastEnds { .. }) if idx > 0 && !stitched.is_empty() => {
                all_arrived = false;
                last_horizon = stitched.last().map(|n| n.time);
                break;
            }
            Err(e) => return Err(e),
        };

        let (leg_nodes, leg_arrived) = if let Some(r) = ex.arrived {
            (r.nodes, true)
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
            last_stalled = ex.stalled;
            last_horizon = ex.horizon;
            (nodes, false)
        };

        if stitched.is_empty() {
            stitched.extend(leg_nodes);
        } else if leg_nodes.len() > 1 {
            stitched.extend(leg_nodes.into_iter().skip(1));
        }

        if !leg_arrived {
            all_arrived = false;
            break;
        }

        if wait_h > 0.0 {
            let arrive = stitched.last().map_or(leg_depart, |n| n.time);
            let next_depart = arrive + Duration::seconds((wait_h * 3600.0).round() as i64);
            stitched.push(Node {
                pos: to,
                time: next_depart,
                cog: 0.0,
                sog_kn: 0.0,
                heading: 0.0,
                tws_kn: 0.0,
                twd: 0.0,
                motoring: false,
                current: (0.0, 0.0),
            });
            leg_depart = next_depart;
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
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routing::isochrone::ConstantWind;
    use crate::routing::land::NoLand;
    use crate::routing::stats::Stats;
    use chrono::TimeZone;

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
    }

    #[test]
    fn two_leg_passage_with_anchorage_wait_records_anchor_hours() {
        let t0 = Utc.with_ymd_and_hms(2026, 11, 1, 12, 0, 0).unwrap();
        let start = LatLon::new(24.0, -110.0);
        let mid = LatLon::new(24.0, -109.7);
        let dest = LatLon::new(24.0, -109.4);
        let stops = vec![Stopover { name: "Bay".into(), pos: mid, wait_hours: 12.0 }];
        let polar = Polar::generic_cruiser();
        let env = ConstantWind { kn: 12.0, from: 0.0 };
        let s = Settings { step_minutes: 30.0, ..Settings::default() };

        let ex = explore_legs(start, dest, &stops, t0, &polar, &env, &NoLand, &s, None).unwrap();
        let res = ex.arrived.expect("multi-leg passage should arrive");
        let stats = Stats::of(&res.nodes);

        assert!((stats.anchor_hours - 12.0).abs() < 1e-6, "anchor_hours={}", stats.anchor_hours);
        assert!(stats.hours > stats.anchor_hours, "total hours should exceed wait time");
        assert!(stats.avg_sog_kn > 3.0, "avg_sog_kn should exclude anchor wait, got {}", stats.avg_sog_kn);
        assert!((stats.mean_tws_kn - 12.0).abs() < 0.5, "mean_tws_kn should exclude calm anchor wait, got {}", stats.mean_tws_kn);
    }
}
