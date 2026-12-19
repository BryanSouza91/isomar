//! The Passage page: routes, waypoints and tracks, and what can be done to them.

use crate::app::AppState;
use crate::core::config::RouteSort;
use crate::core::geo::LatLon;
use crate::core::nav::calc::{format_duration, format_range_bearing, total_distance_nm};
use crate::core::nav::model::{Route, Track};
use crate::core::vector::Bounds;
use crate::chips::{Chip, Icon};
use crate::i18n::{gettext_f, ngettext_f};
use crate::vm::router::HistoryRow;
use serde::Serialize;

pub fn track_distance_nm(t: &Track) -> f64 {
    t.points.windows(2).map(|w| w[0].pos.distance_nm(&w[1].pos)).sum()
}

pub fn route_bounds(r: &Route) -> Option<Bounds> {
    let b = Bounds::of(&r.points.iter().map(|p| [p.pos.lon, p.pos.lat]).collect::<Vec<_>>());
    (!b.is_empty()).then_some(b)
}

pub fn track_bounds(t: &Track) -> Option<Bounds> {
    let b = Bounds::of(&t.points.iter().map(|p| [p.pos.lon, p.pos.lat]).collect::<Vec<_>>());
    (!b.is_empty()).then_some(b)
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct RouteRow {
    pub id: i64,
    pub name: String,
    pub detail: Vec<Chip>,
    /// A weather route's plan: when it leaves and when it arrives (or the forecast ends); empty
    /// for a route with no plan.
    pub planned: Vec<Chip>,
    /// Made by weather routing: it is not routed again.
    pub weather: bool,
    /// Parent source route id when this weather route was saved from one.
    pub source_route_id: Option<i64>,
    pub visible: bool,
    pub active: bool,
}

/// A source route with its linked saved weather routes and cached routing runs.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct RouteGroup {
    pub route: RouteRow,
    pub weather_routes: Vec<RouteRow>,
    pub runs: Vec<HistoryRow>,
    pub count: usize,
}

#[derive(Serialize, Debug, PartialEq)]
pub struct WaypointRow {
    pub id: i64,
    pub name: String,
    pub detail: String,
}

#[derive(Serialize, Debug, PartialEq)]
pub struct TrackRow {
    pub id: i64,
    pub name: String,
    pub detail: Vec<Chip>,
    pub visible: bool,
}

/// What the boat is following, when a route is active.
#[derive(Serialize, Debug, PartialEq)]
pub struct Following {
    pub name: String,
    pub detail: Vec<Chip>,
}

#[derive(Serialize, Debug, PartialEq, Default)]
pub struct Passage {
    pub routes: Vec<RouteRow>,
    pub route_groups: Vec<RouteGroup>,
    pub sort: RouteSort,
    pub waypoints: Vec<WaypointRow>,
    pub tracks: Vec<TrackRow>,
    pub recording: bool,
    pub following: Option<Following>,
}

/// How many points a route or track has and how long it is: "[points] 12  [distance] 68.2 nm".
pub fn points_and_distance(n: usize, nm: f64) -> Vec<Chip> {
    let d = format!("{nm:.1}");
    vec![
        Chip::new(Icon::Points, n.to_string(), ngettext_f("{n} point", "{n} points", n as u32, &[("n", &n.to_string())])),
        Chip::with(Icon::Distance, gettext_f("{d} nm", &[("d", &d)])),
    ]
}

/// When a weather route's plan leaves and arrives: "[date] Mon 03 Nov 06:00  [arrival] Tue 04 Nov 14:00".
pub fn plan_times(t: &crate::core::routing::plan::PlanTimes) -> Vec<Chip> {
    let when = |t: chrono::DateTime<chrono::Utc>| t.with_timezone(&chrono::Local).format("%a %d %b %H:%M").to_string();
    let (from, to) = (when(t.depart), when(t.end));
    let end = if t.arrives {
        Chip::new(Icon::Arrival, to.clone(), gettext_f("arrives {time}", &[("time", &to)]))
    } else {
        Chip::new(Icon::Time, to.clone(), gettext_f("forecast ends {time}", &[("time", &to)]))
    };
    vec![Chip::new(Icon::Date, from.clone(), gettext_f("leaves {time}", &[("time", &from)])), end]
}

pub fn passage(app: &AppState) -> Passage {
    let sort = app.settings.borrow().passage_sort;
    let s = app.session.borrow();
    let active_id = s.active.as_ref().map(|a| a.route.id);
    let following = s.active.as_ref().map(|a| {
        let t = a.target_point();
        let mut detail = vec![Chip::plain(gettext_f("To {point}", &[("point", &if t.name.is_empty() { "—".to_string() } else { t.name.clone() })]))];
        if let Some(n) = s.nav.as_ref() {
            let rb = format_range_bearing(n.range_nm, n.bearing);
            detail.push(Chip::new(Icon::Distance, rb.clone(), gettext_f("{range} to go", &[("range", &rb)])));
            if let Some(ttg) = n.ttg {
                let t = format_duration(ttg);
                detail.push(Chip::new(Icon::Time, t.clone(), gettext_f("{time} to go", &[("time", &t)])));
            }
        }
        Following { name: a.route.name.clone(), detail }
    });
    let routes: Vec<RouteRow> = s
        .routes
        .iter()
        .map(|r| {
            let plan = s.plans.get(&r.id);
            RouteRow {
                id: r.id,
                name: r.name.clone(),
                detail: points_and_distance(r.points.len(), total_distance_nm(r)),
                planned: plan.map(plan_times).unwrap_or_default(),
                weather: plan.is_some(),
                source_route_id: plan.and_then(|p| p.source_route_id),
                visible: r.visible,
                active: Some(r.id) == active_id,
            }
        })
        .collect();
    let valid_ids: std::collections::HashSet<i64> = s.routes.iter().map(|r| r.id).collect();
    let mut children: std::collections::HashMap<i64, Vec<(i64, i64, RouteRow)>> = std::collections::HashMap::new();
    let mut top_level: Vec<RouteRow> = Vec::new();
    for row in &routes {
        if let Some(parent_id) = row.source_route_id.filter(|pid| *pid != row.id && valid_ids.contains(pid)) {
            let plan = s.plans.get(&row.id);
            let created_ts = plan.and_then(|p| p.created_at).map_or(0, |t| t.timestamp());
            let depart_ts = plan.map_or(0, |p| p.depart.timestamp());
            children.entry(parent_id).or_default().push((created_ts, depart_ts, row.clone()));
        } else {
            top_level.push(row.clone());
        }
    }
    let waypoints = s.waypoints.iter().map(|w| WaypointRow { id: w.id, name: w.name.clone(), detail: crate::text::position_text(&w.pos) }).collect();
    let tracks = s.tracks.iter().map(|t| TrackRow { id: t.id, name: t.name.clone(), detail: points_and_distance(t.points.len(), track_distance_nm(t)), visible: t.visible }).collect();
    let recording = s.is_recording();
    drop(s);

    let route_groups: Vec<RouteGroup> = top_level
        .into_iter()
        .map(|route| {
            let mut wrs = children.remove(&route.id).unwrap_or_default();
            match sort {
                RouteSort::Recent => wrs.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.2.id.cmp(&a.2.id))),
                RouteSort::Departure => wrs.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| b.2.id.cmp(&a.2.id))),
            }
            let weather_routes: Vec<RouteRow> = wrs.into_iter().map(|(_, _, r)| r).collect();
            let mut runs = if route.weather { Vec::new() } else { crate::vm::router::history_list(app, route.id) };
            match sort {
                RouteSort::Recent => runs.sort_by(|a, b| b.created_ts.cmp(&a.created_ts).then_with(|| b.id.cmp(&a.id))),
                RouteSort::Departure => runs.sort_by(|a, b| a.depart_ts.cmp(&b.depart_ts).then_with(|| b.id.cmp(&a.id))),
            }
            let count = weather_routes.len() + runs.len();
            RouteGroup { route, weather_routes, runs, count }
        })
        .collect();

    Passage {
        routes,
        route_groups,
        sort,
        waypoints,
        tracks,
        recording,
        following,
    }
}

/// Sets how child weather routes and cached runs under each source route are sorted.
pub fn set_sort(app: &AppState, sort: RouteSort) {
    app.settings.borrow_mut().passage_sort = sort;
    app.apply_settings();
    app.refresh();
}

pub fn zoom_to_route(app: &AppState, id: i64) {
    let b = app.session.borrow().routes.iter().find(|r| r.id == id).and_then(route_bounds);
    if let Some(b) = b {
        app.canvas.fit_bounds(&b);
    }
}

pub fn zoom_to_track(app: &AppState, id: i64) {
    let b = app.session.borrow().tracks.iter().find(|t| t.id == id).and_then(track_bounds);
    if let Some(b) = b {
        app.canvas.fit_bounds(&b);
    }
}

pub fn zoom_to_waypoint(app: &AppState, id: i64) {
    let p: Option<LatLon> = app.session.borrow().waypoints.iter().find(|w| w.id == id).map(|w| w.pos);
    if let Some(p) = p {
        app.canvas.center_on(p);
        app.select(crate::app::Selection::Waypoint(id));
    }
}

pub fn toggle_route_visible(app: &AppState, id: i64) {
    let r = app.session.borrow().routes.iter().find(|r| r.id == id).cloned();
    if let Some(mut r) = r {
        r.visible = !r.visible;
        let _ = app.session.borrow_mut().save_route(&r);
        app.refresh();
    }
}

pub fn toggle_track_visible(app: &AppState, id: i64) {
    let mut s = app.session.borrow_mut();
    if let Some(t) = s.tracks.iter_mut().find(|t| t.id == id) {
        t.visible = !t.visible;
        let t = t.clone();
        let _ = s.store.update_track_meta(&t);
    }
    drop(s);
    app.refresh();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::nav::model::{RoutePoint, TrackPoint};
    use crate::core::nav::store::NavStore;
    use crate::core::session::Session;
    use crate::engine::Engine;
    use crate::palette::Mode;

    fn app() -> std::rc::Rc<AppState> {
        let canvas = Engine::new(crate::config::ViewState { lat: 48.0, lon: -4.0, zoom: 10.0 }, Mode::Day);
        AppState::new(canvas, Session::new(NavStore::open_memory().unwrap()).unwrap(), crate::config::Settings::default())
    }

    #[test]
    fn bounds_and_distance_of_routes_and_tracks() {
        let mut r = Route::new("r");
        r.points.push(RoutePoint::new("a", LatLon::new(48.0, -4.0)));
        r.points.push(RoutePoint::new("b", LatLon::new(48.5, -3.0)));
        let b = route_bounds(&r).unwrap();
        assert_eq!((b.min_lat, b.max_lon), (48.0, -3.0));
        assert!(route_bounds(&Route::new("empty")).is_none());
        let mut t = Track::new("t");
        t.points.push(TrackPoint { pos: LatLon::new(0.0, 0.0), time: None });
        t.points.push(TrackPoint { pos: LatLon::new(1.0 / 60.0, 0.0), time: None });
        assert!((track_distance_nm(&t) - 1.0).abs() < 0.01);
        assert!(track_bounds(&Track::new("e")).is_none());
    }

    #[test]
    fn the_page_lists_what_is_stored() {
        let app = app();
        assert_eq!(passage(&app), Passage::default());
        let mut r = Route::new("Brest to Camaret");
        r.points.push(RoutePoint::new("a", LatLon::new(48.38, -4.49)));
        r.points.push(RoutePoint::new("b", LatLon::new(48.28, -4.59)));
        let saved = app.session.borrow_mut().save_route(&r).unwrap();
        app.session.borrow_mut().add_waypoint(LatLon::new(48.0, -4.0), Some("Mark".into())).unwrap();
        let p = passage(&app);
        assert_eq!(p.routes.len(), 1);
        assert_eq!(p.routes[0].id, saved.id);
        assert_eq!(p.routes[0].detail[0].label, "2 points");
        assert_eq!(p.waypoints[0].name, "Mark");
        assert!(p.following.is_none() && !p.recording);
        toggle_route_visible(&app, saved.id);
        assert!(!passage(&app).routes[0].visible);
    }

    #[test]
    fn route_groups_nest_weather_routes_and_runs_with_sort_toggle() {
        use crate::core::routing::history::{HistoryModelTrack, RoutingRunData};
        use crate::core::routing::isochrone::Node;
        use crate::core::routing::plan::RoutePlan;
        use crate::core::weather::source::Source;
        use crate::core::weather::store::WeatherStore;
        use chrono::{Duration, Utc};

        let app = app();
        let t0 = Utc::now();
        let mut src = Route::new("La Paz to Mazatlan");
        src.points.push(RoutePoint::new("A", LatLon::new(24.1, -110.3)));
        src.points.push(RoutePoint::new("B", LatLon::new(23.2, -106.4)));
        let src_id = app.session.borrow_mut().save_route(&src).unwrap().id;

        let make_plan = |dep: chrono::DateTime<Utc>| {
            let n = |lat: f64, lon: f64, dt: chrono::DateTime<Utc>| Node {
                pos: LatLon::new(lat, lon), time: dt, cog: 110.0, sog_kn: 6.0, heading: 110.0,
                tws_kn: 12.0, twd: 320.0, motoring: false, current: (0.0, 0.0),
            };
            RoutePlan::new(dep, LatLon::new(23.2, -106.4), true, vec![n(24.1, -110.3, dep), n(23.2, -106.4, dep + Duration::hours(24))], vec![], &WeatherStore::new())
        };

        // Older saved weather route departs EARLIER (t0 + 2h); newer saved weather route departs LATER (t0 + 12h).
        let wr_old = app.session.borrow_mut().save_route(&Route::new("WR Early")).unwrap().id;
        app.session.borrow_mut().save_plan_for(wr_old, Some(src_id), &make_plan(t0 + Duration::hours(2))).unwrap();
        let wr_new = app.session.borrow_mut().save_route(&Route::new("WR Late")).unwrap().id;
        app.session.borrow_mut().save_plan_for(wr_new, Some(src_id), &make_plan(t0 + Duration::hours(12))).unwrap();
        // Force distinct created_at timestamps so Recent ordering is deterministic.
        {
            let mut s = app.session.borrow_mut();
            s.plans.get_mut(&wr_old).unwrap().created_at = Some(chrono::DateTime::from_timestamp(t0.timestamp() - 600, 0).unwrap());
            s.plans.get_mut(&wr_new).unwrap().created_at = Some(chrono::DateTime::from_timestamp(t0.timestamp(), 0).unwrap());
        }

        // Unlinked legacy weather route stays top-level.
        let wr_legacy = app.session.borrow_mut().save_route(&Route::new("WR Legacy")).unwrap().id;
        app.session.borrow_mut().save_plan(wr_legacy, &make_plan(t0 + Duration::hours(5))).unwrap();

        // Two cached runs with opposite recency vs departure order.
        let make_run = |dep: chrono::DateTime<Utc>| RoutingRunData {
            depart: dep,
            dest: LatLon::new(23.2, -106.4),
            polar: "Cruiser".into(),
            currents: None,
            tracks: vec![HistoryModelTrack {
                source: Source::Gfs,
                forecast_run: Some(t0),
                arrives: true,
                nodes: vec![
                    Node { pos: LatLon::new(24.1, -110.3), time: dep, cog: 110.0, sog_kn: 6.0, heading: 110.0, tws_kn: 12.0, twd: 320.0, motoring: false, current: (0.0, 0.0) },
                    Node { pos: LatLon::new(23.2, -106.4), time: dep + Duration::hours(24), cog: 110.0, sog_kn: 6.0, heading: 110.0, tws_kn: 14.0, twd: 315.0, motoring: false, current: (0.0, 0.0) },
                ],
            }],
        };
        let run_old = app.session.borrow().save_routing_run(src_id, "route", &make_run(t0 + Duration::hours(1))).unwrap();
        let run_new = app.session.borrow().save_routing_run(src_id, "route", &make_run(t0 + Duration::hours(18))).unwrap();

        let p_recent = passage(&app);
        assert_eq!(p_recent.sort, RouteSort::Recent);
        assert_eq!(p_recent.route_groups.len(), 2);
        let g = p_recent.route_groups.iter().find(|g| g.route.id == src_id).unwrap();
        assert_eq!(g.count, 4);
        assert_eq!(g.weather_routes.iter().map(|r| r.id).collect::<Vec<_>>(), vec![wr_new, wr_old]);
        assert_eq!(g.runs.iter().map(|r| r.id).collect::<Vec<_>>(), vec![run_new, run_old]);
        assert!(p_recent.route_groups.iter().any(|g| g.route.id == wr_legacy && g.count == 0));

        set_sort(&app, RouteSort::Departure);
        let p_dep = passage(&app);
        assert_eq!(p_dep.sort, RouteSort::Departure);
        let g = p_dep.route_groups.iter().find(|g| g.route.id == src_id).unwrap();
        assert_eq!(g.weather_routes.iter().map(|r| r.id).collect::<Vec<_>>(), vec![wr_old, wr_new]);
        assert_eq!(g.runs.iter().map(|r| r.id).collect::<Vec<_>>(), vec![run_old, run_new]);
    }
}
