//! Toggleable floating 4-panel Passage Meteogram (Wind/Gusts, Waves, SOG, TWA)
//! with night bands, anchorage wait blocks, and click/drag-to-scrub playback cursor.

use super::float;
use adw::prelude::*;
use isomar_app::app::AppState;
use isomar_app::vm::meteogram::{self, Meteogram};
use std::cell::RefCell;
use std::rc::Rc;

const MARGIN_LEFT: f64 = 48.0;
const MARGIN_RIGHT: f64 = 16.0;
const MARGIN_TOP: f64 = 20.0;
const MARGIN_BOTTOM: f64 = 24.0;
const PANEL_GAP: f64 = 18.0;

struct MeteogramPanel {
    panel: float::Panel,
    area: gtk::DrawingArea,
    data: Rc<RefCell<Option<Meteogram>>>,
}

thread_local! {
    static PANEL: RefCell<Option<MeteogramPanel>> = const { RefCell::new(None) };
}

fn ensure(app: &Rc<AppState>) -> MeteogramPanel {
    PANEL.with(|slot| {
        if let Some(p) = slot.borrow().as_ref() {
            return MeteogramPanel { panel: p.panel.clone(), area: p.area.clone(), data: p.data.clone() };
        }
        let data: Rc<RefCell<Option<Meteogram>>> = Rc::new(RefCell::new(None));
        let area = gtk::DrawingArea::builder().content_width(740).content_height(460).hexpand(true).vexpand(true).build();

        {
            let data = data.clone();
            area.set_draw_func(move |_, cr, w, h| {
                let Some(m) = data.borrow().clone() else { return };
                draw(cr, w as f64, h as f64, &m);
            });
        }

        let scrub = {
            let (app, data, area) = (app.clone(), data.clone(), area.clone());
            move |x: f64| {
                let w = area.width() as f64;
                let plot_w = (w - MARGIN_LEFT - MARGIN_RIGHT).max(1.0);
                let frac = ((x - MARGIN_LEFT) / plot_w).clamp(0.0, 1.0);
                let ts = data.borrow().as_ref().map(|m| m.start_ts + (frac * (m.end_ts - m.start_ts) as f64).round() as i64);
                if let Some(ts) = ts {
                    isomar_app::vm::timeline::set_time(&app, ts);
                    refresh_if_open(&app);
                }
            }
        };

        let click = gtk::GestureClick::new();
        {
            let scrub = scrub.clone();
            click.connect_pressed(move |_, _, x, _| scrub(x));
        }
        area.add_controller(click);

        let drag = gtk::GestureDrag::new();
        let drag_start = Rc::new(std::cell::Cell::new(0.0));
        {
            let (scrub, drag_start) = (scrub.clone(), drag_start.clone());
            drag.connect_drag_begin(move |_, x, _| {
                drag_start.set(x);
                scrub(x);
            });
        }
        {
            drag.connect_drag_update(move |_, dx, _| scrub(drag_start.get() + dx));
        }
        area.add_controller(drag);

        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&adw::HeaderBar::new());
        toolbar.set_content(Some(&area));
        let panel = float::window("Passage graphs", 760, 520);
        panel.set_content(Some(&toolbar));
        let mp = MeteogramPanel { panel: panel.clone(), area: area.clone(), data: data.clone() };
        *slot.borrow_mut() = Some(MeteogramPanel { panel, area, data });
        mp
    })
}

pub fn toggle(app: &Rc<AppState>) {
    let mp = ensure(app);
    if mp.panel.is_mapped() {
        mp.panel.close();
        return;
    }
    let Some(m) = meteogram::meteogram(app) else { return };
    *mp.data.borrow_mut() = Some(m);
    mp.area.queue_draw();
    mp.panel.present();
}

pub fn refresh_if_open(app: &AppState) {
    PANEL.with(|slot| {
        let Some(mp) = slot.borrow().as_ref().map(|p| (p.panel.clone(), p.area.clone(), p.data.clone())) else { return };
        if !mp.0.is_mapped() {
            return;
        }
        if let Some(m) = meteogram::meteogram(app) {
            *mp.2.borrow_mut() = Some(m);
            mp.1.queue_draw();
        }
    });
}

fn draw_panel_frame(cr: &cairo::Context, x0: f64, y0: f64, pw: f64, ph: f64, label: &str, max_val: f64, unit: &str, m: &Meteogram) {
    // Background tint for night bands.
    for n in &m.nights {
        cr.set_source_rgba(0.15, 0.22, 0.35, 0.14);
        cr.rectangle(x0 + n.from * pw, y0, (n.to - n.from) * pw, ph);
        let _ = cr.fill();
    }
    // Tinted anchorage wait bands.
    for s in &m.stops {
        cr.set_source_rgba(0.20, 0.65, 0.55, 0.16);
        cr.rectangle(x0 + s.from * pw, y0, (s.to - s.from) * pw, ph);
        let _ = cr.fill();
    }
    // Subtle border & mid gridline.
    cr.set_source_rgba(0.5, 0.55, 0.6, 0.35);
    cr.set_line_width(0.8);
    cr.rectangle(x0, y0, pw, ph);
    let _ = cr.stroke();
    cr.set_source_rgba(0.5, 0.55, 0.6, 0.18);
    cr.move_to(x0, y0 + ph * 0.5);
    cr.line_to(x0 + pw, y0 + ph * 0.5);
    let _ = cr.stroke();

    // Panel title & axis max/min labels.
    cr.set_source_rgba(0.6, 0.65, 0.72, 0.95);
    cr.set_font_size(11.0);
    cr.move_to(x0 + 4.0, y0 - 4.0);
    let _ = cr.show_text(label);
    cr.set_font_size(9.5);
    cr.move_to(4.0, y0 + 10.0);
    let _ = cr.show_text(&format!("{max_val:.0}{unit}"));
    cr.move_to(4.0, y0 + ph - 2.0);
    let _ = cr.show_text(&format!("0{unit}"));
}

fn draw(cr: &cairo::Context, w: f64, h: f64, m: &Meteogram) {
    let x0 = MARGIN_LEFT;
    let pw = (w - MARGIN_LEFT - MARGIN_RIGHT).max(10.0);
    let total_h = (h - MARGIN_TOP - MARGIN_BOTTOM - PANEL_GAP * 3.0).max(40.0);
    let ph = total_h / 4.0;
    let py = |idx: usize| MARGIN_TOP + idx as f64 * (ph + PANEL_GAP);

    // 1. Wind (TWS & Gusts) + secondary models
    let y0 = py(0);
    draw_panel_frame(cr, x0, y0, pw, ph, "Wind & gusts (kn)", m.max_tws, "", m);
    for s in &m.stops {
        cr.set_source_rgba(0.15, 0.55, 0.45, 0.95);
        cr.set_font_size(9.5);
        cr.move_to(x0 + s.from * pw + 3.0, y0 + 11.0);
        let _ = cr.show_text(&s.label);
    }
    if m.wind_limit_kn > 0.0 && m.wind_limit_kn < m.max_tws {
        let ly = y0 + ph * (1.0 - m.wind_limit_kn / m.max_tws);
        cr.set_source_rgba(0.90, 0.45, 0.25, 0.75);
        cr.set_dash(&[4.0, 4.0], 0.0);
        cr.move_to(x0, ly);
        cr.line_to(x0 + pw, ly);
        let _ = cr.stroke();
        cr.set_dash(&[], 0.0);
    }
    // Gust dashed curve.
    let gust_pts: Vec<(f64, f64)> = m.points.iter().filter_map(|p| Some((x0 + p.x * pw, y0 + ph * (1.0 - (p.gust? / m.max_tws).clamp(0.0, 1.0))))).collect();
    if gust_pts.len() >= 2 {
        cr.set_source_rgba(0.85, 0.35, 0.30, 0.75);
        cr.set_dash(&[3.0, 3.0], 0.0);
        cr.set_line_width(1.2);
        cr.move_to(gust_pts[0].0, gust_pts[0].1);
        for &(x, y) in &gust_pts[1..] {
            cr.line_to(x, y);
        }
        let _ = cr.stroke();
        cr.set_dash(&[], 0.0);
    }
    // Secondary models.
    for mod_s in &m.models {
        if mod_s.points.len() < 2 {
            continue;
        }
        cr.set_source_rgba(0.55, 0.65, 0.80, 0.55);
        cr.set_line_width(1.1);
        cr.move_to(x0 + mod_s.points[0].0 * pw, y0 + ph * (1.0 - (mod_s.points[0].1 / m.max_tws).clamp(0.0, 1.0)));
        for &(x, tws, _) in &mod_s.points[1..] {
            cr.line_to(x0 + x * pw, y0 + ph * (1.0 - (tws / m.max_tws).clamp(0.0, 1.0)));
        }
        let _ = cr.stroke();
    }
    // Primary TWS curve.
    if m.points.len() >= 2 {
        cr.set_source_rgba(0.22, 0.58, 0.92, 1.0);
        cr.set_line_width(2.0);
        cr.move_to(x0 + m.points[0].x * pw, y0 + ph * (1.0 - (m.points[0].tws / m.max_tws).clamp(0.0, 1.0)));
        for p in &m.points[1..] {
            cr.line_to(x0 + p.x * pw, y0 + ph * (1.0 - (p.tws / m.max_tws).clamp(0.0, 1.0)));
        }
        let _ = cr.stroke();
    }

    // 2. Waves (m)
    let y1 = py(1);
    draw_panel_frame(cr, x0, y1, pw, ph, "Waves (m)", m.max_wave, "m", m);
    if !m.has_waves {
        cr.set_source_rgba(0.55, 0.60, 0.68, 0.8);
        cr.set_font_size(11.0);
        cr.move_to(x0 + 12.0, y1 + ph * 0.55);
        let _ = cr.show_text("No wave data in loaded forecast");
    } else {
        if m.wave_limit_m > 0.0 && m.wave_limit_m < m.max_wave {
            let ly = y1 + ph * (1.0 - m.wave_limit_m / m.max_wave);
            cr.set_source_rgba(0.90, 0.45, 0.25, 0.75);
            cr.set_dash(&[4.0, 4.0], 0.0);
            cr.move_to(x0, ly);
            cr.line_to(x0 + pw, ly);
            let _ = cr.stroke();
            cr.set_dash(&[], 0.0);
        }
        let wave_pts: Vec<(f64, f64)> = m.points.iter().filter_map(|p| Some((x0 + p.x * pw, y1 + ph * (1.0 - (p.wave? / m.max_wave).clamp(0.0, 1.0))))).collect();
        if wave_pts.len() >= 2 {
            cr.set_source_rgba(0.15, 0.68, 0.80, 0.28);
            cr.move_to(wave_pts[0].0, y1 + ph);
            for &(x, y) in &wave_pts {
                cr.line_to(x, y);
            }
            cr.line_to(wave_pts[wave_pts.len() - 1].0, y1 + ph);
            cr.close_path();
            let _ = cr.fill();
            cr.set_source_rgba(0.15, 0.68, 0.80, 1.0);
            cr.set_line_width(1.8);
            cr.move_to(wave_pts[0].0, wave_pts[0].1);
            for &(x, y) in &wave_pts[1..] {
                cr.line_to(x, y);
            }
            let _ = cr.stroke();
        }
    }

    // 3. Boat Speed (SOG, sail vs motor)
    let y2 = py(2);
    draw_panel_frame(cr, x0, y2, pw, ph, "Boat speed — sail vs motor (kn)", m.max_sog, "", m);
    cr.set_line_width(2.0);
    for pair in m.points.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        if b.anchored {
            cr.set_source_rgba(0.20, 0.65, 0.55, 0.8);
        } else if b.motoring {
            cr.set_source_rgba(0.92, 0.58, 0.18, 1.0);
        } else {
            cr.set_source_rgba(0.22, 0.72, 0.42, 1.0);
        }
        cr.move_to(x0 + a.x * pw, y2 + ph * (1.0 - (a.sog / m.max_sog).clamp(0.0, 1.0)));
        cr.line_to(x0 + b.x * pw, y2 + ph * (1.0 - (b.sog / m.max_sog).clamp(0.0, 1.0)));
        let _ = cr.stroke();
    }

    // 4. True Wind Angle (0..180°)
    let y3 = py(3);
    draw_panel_frame(cr, x0, y3, pw, ph, "True wind angle (°)", 180.0, "°", m);
    cr.set_line_width(2.0);
    for pair in m.points.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        if b.anchored {
            continue;
        }
        if b.twa < 55.0 {
            cr.set_source_rgba(0.90, 0.35, 0.30, 0.95);
        } else if b.twa < 150.0 {
            cr.set_source_rgba(0.22, 0.72, 0.42, 0.95);
        } else {
            cr.set_source_rgba(0.22, 0.58, 0.92, 0.95);
        }
        cr.move_to(x0 + a.x * pw, y3 + ph * (1.0 - (a.twa / 180.0).clamp(0.0, 1.0)));
        cr.line_to(x0 + b.x * pw, y3 + ph * (1.0 - (b.twa / 180.0).clamp(0.0, 1.0)));
        let _ = cr.stroke();
    }

    // Day labels along bottom axis.
    cr.set_source_rgba(0.6, 0.65, 0.72, 0.9);
    cr.set_font_size(10.0);
    for d in &m.days {
        let dx = x0 + d.x * pw;
        cr.move_to(dx + 2.0, y3 + ph + 14.0);
        let _ = cr.show_text(&d.label);
    }

    // Vertical playback cursor across all 4 panels.
    let cx = x0 + m.cursor_x * pw;
    cr.set_source_rgba(0.95, 0.80, 0.25, 0.95);
    cr.set_line_width(1.6);
    cr.move_to(cx, MARGIN_TOP);
    cr.line_to(cx, y3 + ph);
    let _ = cr.stroke();
}
