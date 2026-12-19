//! The Passage page: what the boat is following, the routes, marks and tracks. A route or a mark
//! opens its detail inside the page; the rest is on each row's menu. Built from `vm::passage`.

use super::{clear_list, more_menu, placeholder, row_button, scrolled};
use crate::i18n::gettext;
use crate::ui::chips;
use crate::ui::app::AppState;
use adw::prelude::*;
use isomar_app::core::config::RouteSort;
use isomar_app::vm::passage::Passage;
use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

/// A titled list: the heading with an optional button at its end, then a boxed list.
pub fn section(title: &str, suffix: Option<&gtk::Widget>) -> (gtk::Box, gtk::ListBox) {
    let b = gtk::Box::new(gtk::Orientation::Vertical, 6);
    let head = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    head.append(&gtk::Label::builder().label(title).xalign(0.0).hexpand(true).css_classes(["heading"]).margin_start(6).accessible_role(gtk::AccessibleRole::Heading).build());
    if let Some(s) = suffix {
        head.append(s);
    }
    b.append(&head);
    let list = gtk::ListBox::builder().css_classes(["boxed-list"]).selection_mode(gtk::SelectionMode::None).build();
    b.append(&list);
    (b, list)
}

fn icon(name: &str) -> gtk::Image {
    gtk::Image::from_icon_name(name)
}

pub fn build(app: &Rc<AppState>, _nav: &adw::NavigationView) -> gtk::Widget {
    let page = super::column();

    let (following_box, following) = section(&gettext("Following"), None);
    page.append(&following_box);

    let routes_head_suffix = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    let sort_btn = gtk::Button::builder().label(gettext("Recent")).tooltip_text(gettext("Toggle weather route sort order: newest saved vs. earliest departure")).css_classes(["flat", "caption"]).valign(gtk::Align::Center).build();
    let new = gtk::Button::builder().child(&adw::ButtonContent::builder().icon_name("isomar-route-new-symbolic").label(gettext("New")).build()).action_name("win.new-route").css_classes(["flat"]).build();
    routes_head_suffix.append(&sort_btn);
    routes_head_suffix.append(&new);
    {
        let app = Rc::downgrade(app);
        sort_btn.connect_clicked(move |_| {
            let Some(app) = app.upgrade() else { return };
            let next = match app.settings.borrow().passage_sort {
                RouteSort::Recent => RouteSort::Departure,
                RouteSort::Departure => RouteSort::Recent,
            };
            isomar_app::vm::passage::set_sort(&app, next);
        });
    }
    let (routes_box, routes) = section(&gettext("Routes"), Some(routes_head_suffix.upcast_ref()));
    page.append(&routes_box);
    let (marks_box, marks) = section(&gettext("Marks"), None);
    page.append(&marks_box);
    let (tracks_box, tracks) = section(&gettext("Tracks"), None);
    page.append(&tracks_box);

    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let record = gtk::Button::builder().action_name("win.record-track").build();
    let record_content = adw::ButtonContent::builder().icon_name("isomar-track-symbolic").label(gettext("Record track")).build();
    record.set_child(Some(&record_content));
    let import = gtk::Button::builder().child(&adw::ButtonContent::builder().icon_name("document-open-symbolic").label(gettext("Import GPX…")).build()).action_name("win.import").build();
    buttons.append(&record);
    buttons.append(&import);
    page.append(&buttons);

    let shown: RefCell<Option<Passage>> = RefCell::new(None);
    let expanded: Rc<RefCell<HashSet<i64>>> = Rc::default();
    let refresh = {
        let app = Rc::downgrade(app);
        let expanded = expanded.clone();
        move || {
            let Some(app) = app.upgrade() else { return };
            let p = isomar_app::vm::passage::passage(&app);
            if shown.borrow().as_ref() == Some(&p) {
                return;
            }
            sort_btn.set_label(&match p.sort {
                RouteSort::Recent => gettext("Recent ↓"),
                RouteSort::Departure => gettext("Departure ↑"),
            });
            sort_btn.set_visible(p.route_groups.iter().any(|g| g.count > 0));

            following_box.set_visible(p.following.is_some());
            clear_list(&following);
            if let Some(f) = &p.following {
                let row = chips::row(Some("isomar-follow-on-symbolic"), &f.name, &f.detail);
                let stop = row_button("media-playback-stop-symbolic", &gettext("Stop navigating"));
                stop.set_action_name(Some("win.stop-navigation"));
                row.add_suffix(&stop);
                following.append(&row);
            }

            clear_list(&routes);
            if p.route_groups.is_empty() {
                routes.set_placeholder(Some(&placeholder(&gettext("No routes. Use New, then click on the chart."))));
            }
            let append_plain_route = |r: &isomar_app::vm::passage::RouteRow, target: &gtk::ListBox| {
                let lead = gtk::Image::from_icon_name("isomar-route-symbolic").upcast::<gtk::Widget>();
                let lines: Vec<&[_]> = [&r.detail[..], &r.planned[..]].into_iter().filter(|l| !l.is_empty()).collect();
                let row = chips::row_lines(Some(&lead), &r.name, &lines, false);
                row.set_activatable(true);
                if !r.visible {
                    row.add_css_class("dim-label");
                }
                let play = row_button("media-playback-start-symbolic", &gettext("Follow this route"));
                play.set_action_name(Some("win.activate-route"));
                play.set_action_target_value(Some(&r.id.to_variant()));
                row.add_suffix(&play);
                row.add_suffix(&more_menu(
                    &[
                        (gettext("Edit on the chart"), "win.edit-route"),
                        (gettext("Reverse"), "win.reverse-route"),
                        (if r.visible { gettext("Hide") } else { gettext("Show") }, "win.toggle-route"),
                        (gettext("Export GPX…"), "win.export-route"),
                        (gettext("Delete…"), "win.delete-route"),
                    ],
                    r.id,
                ));
                row.add_suffix(&icon("go-next-symbolic"));
                row.set_action_name(Some("win.route-detail"));
                row.set_action_target_value(Some(&r.id.to_variant()));
                if r.active {
                    row.add_css_class("active-route");
                }
                target.append(&row);
            };
            for g in &p.route_groups {
                if g.count == 0 {
                    append_plain_route(&g.route, &routes);
                    continue;
                }
                let r = &g.route;
                let mut counts = Vec::new();
                if !g.weather_routes.is_empty() {
                    counts.push(crate::i18n::gettext_f("{n} saved", &[("n", &g.weather_routes.len().to_string())]));
                }
                if !g.runs.is_empty() {
                    counts.push(crate::i18n::gettext_f("{n} runs", &[("n", &g.runs.len().to_string())]));
                }
                let subtitle = format!("{} · {}", isomar_app::chips::plain(&r.detail), counts.join(" · "));
                let exp = adw::ExpanderRow::builder()
                    .title(&r.name)
                    .subtitle(subtitle)
                    .use_markup(false)
                    .expanded(expanded.borrow().contains(&r.id))
                    .build();
                exp.add_prefix(&icon("isomar-route-symbolic"));
                if !r.visible {
                    exp.add_css_class("dim-label");
                }
                if r.active {
                    exp.add_css_class("active-route");
                }
                let play = row_button("media-playback-start-symbolic", &gettext("Follow this route"));
                play.set_action_name(Some("win.activate-route"));
                play.set_action_target_value(Some(&r.id.to_variant()));
                exp.add_suffix(&play);
                exp.add_suffix(&more_menu(
                    &[
                        (gettext("Open details"), "win.route-detail"),
                        (gettext("Weather routing"), "win.weather-routing"),
                        (gettext("Edit on the chart"), "win.edit-route"),
                        (gettext("Reverse"), "win.reverse-route"),
                        (if r.visible { gettext("Hide") } else { gettext("Show") }, "win.toggle-route"),
                        (gettext("Export GPX…"), "win.export-route"),
                        (gettext("Delete…"), "win.delete-route"),
                    ],
                    r.id,
                ));
                let open = row_button("go-next-symbolic", &gettext("Route details"));
                open.set_action_name(Some("win.route-detail"));
                open.set_action_target_value(Some(&r.id.to_variant()));
                exp.add_suffix(&open);
                {
                    let (expanded, id) = (expanded.clone(), r.id);
                    exp.connect_expanded_notify(move |row| {
                        if row.is_expanded() {
                            expanded.borrow_mut().insert(id);
                        } else {
                            expanded.borrow_mut().remove(&id);
                        }
                    });
                }

                if g.runs.len() >= 2 {
                    let cmp_row = adw::ActionRow::builder()
                        .title(gettext("Cached runs"))
                        .subtitle(crate::i18n::gettext_f("{n} runs available to compare", &[("n", &g.runs.len().to_string())]))
                        .use_markup(false)
                        .build();
                    let cmp_btn = gtk::Button::builder().label(gettext("Compare")).css_classes(["flat"]).valign(gtk::Align::Center).build();
                    let (app_cmp, rid) = (Rc::downgrade(&app), r.id);
                    cmp_btn.connect_clicked(move |_| {
                        if let Some(a) = app_cmp.upgrade()
                            && let Some((heads, sections)) = isomar_app::vm::router::history_compare(&a, Some(rid), &[])
                        {
                            let heads: Vec<String> = heads.iter().map(|h| format!("<b>{}</b>", gtk::glib::markup_escape_text(h))).collect();
                            crate::ui::routing_stats::show_sections(&gettext("Compare cached runs"), &heads, &sections);
                        }
                    });
                    cmp_row.add_suffix(&cmp_btn);
                    exp.add_row(&cmp_row);
                }

                for wr in &g.weather_routes {
                    let sub = if wr.planned.is_empty() {
                        isomar_app::chips::plain(&wr.detail)
                    } else {
                        isomar_app::chips::plain(&wr.planned)
                    };
                    let row = adw::ActionRow::builder()
                        .title(&wr.name)
                        .subtitle(sub)
                        .subtitle_lines(2)
                        .use_markup(false)
                        .activatable(true)
                        .build();
                    row.add_prefix(&icon("isomar-isochrone-symbolic"));
                    if !wr.visible {
                        row.add_css_class("dim-label");
                    }
                    if wr.active {
                        row.add_css_class("active-route");
                    }
                    let play = row_button("media-playback-start-symbolic", &gettext("Follow this route"));
                    play.set_action_name(Some("win.activate-route"));
                    play.set_action_target_value(Some(&wr.id.to_variant()));
                    row.add_suffix(&play);
                    row.add_suffix(&more_menu(
                        &[
                            (gettext("Export GPX…"), "win.export-route"),
                            (if wr.visible { gettext("Hide") } else { gettext("Show") }, "win.toggle-route"),
                            (gettext("Delete…"), "win.delete-route"),
                        ],
                        wr.id,
                    ));
                    row.add_suffix(&icon("go-next-symbolic"));
                    row.set_action_name(Some("win.route-detail"));
                    row.set_action_target_value(Some(&wr.id.to_variant()));
                    exp.add_row(&row);
                }

                for h in &g.runs {
                    let row = adw::ActionRow::builder()
                        .title(format!("{} · {}", h.depart, h.models))
                        .subtitle(format!("{} · {} · saved {}", h.summary, h.kind, h.created))
                        .subtitle_lines(2)
                        .use_markup(false)
                        .activatable(true)
                        .build();
                    row.add_prefix(&icon("document-open-recent-symbolic"));
                    let (app_open, run_id) = (Rc::downgrade(&app), h.id);
                    row.connect_activated(move |_| {
                        if let Some(a) = app_open.upgrade() {
                            isomar_app::router::open_history(&a, run_id);
                        }
                    });
                    let del = row_button("user-trash-symbolic", &gettext("Delete cached run"));
                    let app_del = Rc::downgrade(&app);
                    del.connect_clicked(move |_| {
                        if let Some(a) = app_del.upgrade() {
                            isomar_app::api::call(&a, "route_history_delete", &serde_json::json!({ "run_id": run_id }));
                        }
                    });
                    row.add_suffix(&del);
                    exp.add_row(&row);
                }
                routes.append(&exp);
            }

            clear_list(&marks);
            if p.waypoints.is_empty() {
                marks.set_placeholder(Some(&placeholder(&gettext("No marks. Right-click the chart and choose Drop waypoint here."))));
            }
            for w in &p.waypoints {
                let row = adw::ActionRow::builder().title(&w.name).subtitle(&w.detail).activatable(true).build();
                row.add_prefix(&icon("mark-location-symbolic"));
                row.add_suffix(&more_menu(
                    &[(gettext("Navigate to"), "win.goto-waypoint"), (gettext("Properties"), "win.waypoint-detail"), (gettext("Delete…"), "win.delete-waypoint")],
                    w.id,
                ));
                row.set_action_name(Some("win.zoom-waypoint"));
                row.set_action_target_value(Some(&w.id.to_variant()));
                marks.append(&row);
            }

            clear_list(&tracks);
            if p.tracks.is_empty() {
                tracks.set_placeholder(Some(&placeholder(&gettext("Recorded tracks appear here."))));
            }
            for t in &p.tracks {
                let row = chips::row(Some("isomar-track-symbolic"), &t.name, &t.detail);
                row.set_activatable(true);
                if !t.visible {
                    row.add_css_class("dim-label");
                }
                row.add_suffix(&more_menu(&[(if t.visible { gettext("Hide") } else { gettext("Show") }, "win.toggle-track"), (gettext("Delete…"), "win.delete-track")], t.id));
                row.set_action_name(Some("win.zoom-track"));
                row.set_action_target_value(Some(&t.id.to_variant()));
                tracks.append(&row);
            }

            record_content.set_label(&if p.recording { gettext("Stop recording") } else { gettext("Record track") });
            record_content.set_icon_name(if p.recording { "media-record-symbolic" } else { "isomar-track-symbolic" });
            *shown.borrow_mut() = Some(p);
        }
    };
    refresh();
    app.on_refresh(refresh);
    scrolled(&page).upcast()
}
