//! Toggleable floating 4-panel Passage Meteogram (Wind/Gusts, Waves, SOG, TWA)
//! with night bands, anchorage wait blocks, live cursor readout, and click/drag-to-scrub.

use super::float;
use adw::prelude::*;
use isomar_app::app::AppState;
use isomar_app::tokens::{self, Token};
use isomar_app::vm::meteogram::{self, Meteogram, Point};
use std::cell::RefCell;
use std::rc::Rc;

const MARGIN_LEFT: f64 = 52.0;
const MARGIN_RIGHT: f64 = 16.0;
const MARGIN_TOP: f64 = 40.0;
const MARGIN_BOTTOM: f64 = 24.0;
const PANEL_GAP: f64 = 20.0;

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
        let area = gtk::DrawingArea::builder().content_width(780).content_height(500).hexpand(true).vexpand(true).build();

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
        let panel = float::window("Passage graphs", 800, 540);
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

fn cardinal(deg: f64) -> &'static str {
    const DIRS: [&str; 8] = ["N", "NE", "E", "SE", "S", "SW", "W", "NW"];
    DIRS[(((deg.rem_euclid(360.0) + 22.5) / 45.0).floor() as usize) % 8]
}

fn nearest_point(m: &Meteogram, x: f64) -> Option<&Point> {
    m.points.iter().min_by(|a, b| (a.x - x).abs().total_cmp(&(b.x - x).abs()))
}

fn format_readout(m: &Meteogram) -> String {
    let cursor_ts = m.start_ts + (m.cursor_x * (m.end_ts - m.start_ts) as f64).round() as i64;
    let time = chrono::DateTime::from_timestamp(cursor_ts, 0)
        .map(|t| t.with_timezone(&chrono::Local).format("%a %d %H:%M").to_string())
        .unwrap_or_default();
    let Some(p) = nearest_point(m, m.cursor_x) else { return time };
    let mut parts = vec![time, format!("TWS {:.0} kn {}", p.tws, cardinal(p.twd))];
    if let Some(g) = p.gust {
        parts.push(format!("Gust {g:.0} kn"));
    }
    if let Some(hs) = p.wave {
        parts.push(format!("Waves {hs:.1} m"));
    }
    if p.anchored {
        parts.push("At anchor · 0.0 kn".into());
    } else if p.motoring {
        parts.push(format!("Motor {:.1} kn", p.sog));
    } else {
        parts.push(format!("Sail {:.1} kn · TWA {:.0}°", p.sog, p.twa));
    }
    parts.join("  ·  ")
}

fn draw_right_text(cr: &cairo::Context, right_x: f64, y: f64, text: &str) {
    if let Ok(ext) = cr.text_extents(text) {
        cr.move_to(right_x - ext.width(), y);
        let _ = cr.show_text(text);
    }
}

fn draw_wind_arrow(cr: &cairo::Context, cx: f64, cy: f64, from_deg: f64) {
    // Arrow points in the direction wind blows toward.
    let to_rad = (from_deg + 180.0).to_radians();
    let _ = cr.save();
    cr.translate(cx, cy);
    cr.rotate(to_rad);
    cr.move_to(0.0, 5.0);
    cr.line_to(0.0, -5.0);
    cr.move_to(-2.5, -2.0);
    cr.line_to(0.0, -5.0);
    cr.line_to(2.5, -2.0);
    let _ = cr.stroke();
    let _ = cr.restore();
}

#[allow(clippy::too_many_arguments)]
fn draw_panel_frame(
    cr: &cairo::Context,
    x0: f64,
    y0: f64,
    pw: f64,
    ph: f64,
    label: &str,
    legend: &[(f64, f64, f64, &str)],
    max_val: f64,
    unit: &str,
    m: &Meteogram,
    text_col: (f64, f64, f64, f64),
    muted_col: (f64, f64, f64, f64),
    border_col: (f64, f64, f64, f64),
) {
    // Background tint for night bands.
    for n in &m.nights {
        cr.set_source_rgba(0.15, 0.22, 0.38, 0.14);
        cr.rectangle(x0 + n.from * pw, y0, (n.to - n.from) * pw, ph);
        let _ = cr.fill();
    }
    // Tinted anchorage wait bands.
    for s in &m.stops {
        let col = if s.label.starts_with("Bailout") { (0.85, 0.55, 0.18, 0.18) } else { (0.20, 0.65, 0.55, 0.18) };
        cr.set_source_rgba(col.0, col.1, col.2, col.3);
        cr.rectangle(x0 + s.from * pw, y0, (s.to - s.from) * pw, ph);
        let _ = cr.fill();
    }
    // Subtle border & dashed midline gridline.
    cr.set_source_rgba(border_col.0, border_col.1, border_col.2, 0.55);
    cr.set_line_width(0.8);
    cr.rectangle(x0, y0, pw, ph);
    let _ = cr.stroke();
    cr.set_source_rgba(border_col.0, border_col.1, border_col.2, 0.35);
    cr.set_dash(&[3.0, 4.0], 0.0);
    cr.move_to(x0, y0 + ph * 0.5);
    cr.line_to(x0 + pw, y0 + ph * 0.5);
    let _ = cr.stroke();
    cr.set_dash(&[], 0.0);

    // Panel title and inline colour legend above top border.
    cr.set_source_rgba(text_col.0, text_col.1, text_col.2, 0.92);
    cr.set_font_size(11.0);
    cr.move_to(x0 + 2.0, y0 - 5.0);
    let _ = cr.show_text(label);
    if !legend.is_empty() {
        cr.set_font_size(9.5);
        let mut lx = x0 + pw;
        for &(r, g, b, name) in legend.iter().rev() {
            let tw = cr.text_extents(name).map(|e| e.width()).unwrap_or(24.0);
            lx -= tw;
            cr.set_source_rgba(muted_col.0, muted_col.1, muted_col.2, 0.9);
            cr.move_to(lx, y0 - 5.0);
            let _ = cr.show_text(name);
            lx -= 12.0;
            cr.set_source_rgba(r, g, b, 0.95);
            cr.rectangle(lx, y0 - 11.0, 8.0, 5.0);
            let _ = cr.fill();
            lx -= 10.0;
        }
    }

    // Right-aligned y-axis ticks (max, mid, 0).
    cr.set_source_rgba(muted_col.0, muted_col.1, muted_col.2, 0.85);
    cr.set_font_size(9.5);
    let fmt = |v: f64| if unit == "m" && (v - v.round()).abs() > 0.05 { format!("{v:.1}{unit}") } else { format!("{v:.0}{unit}") };
    draw_right_text(cr, x0 - 6.0, y0 + 9.0, &fmt(max_val));
    draw_right_text(cr, x0 - 6.0, y0 + ph * 0.5 + 3.0, &fmt(max_val * 0.5));
    draw_right_text(cr, x0 - 6.0, y0 + ph - 1.0, &format!("0{unit}"));
}

fn draw_cursor_dot(cr: &cairo::Context, x: f64, y: f64, r: f64, g: f64, b: f64) {
    cr.set_source_rgba(r, g, b, 1.0);
    cr.arc(x, y, 3.0, 0.0, std::f64::consts::TAU);
    let _ = cr.fill();
}

fn draw(cr: &cairo::Context, w: f64, h: f64, m: &Meteogram) {
    let th = super::theme::token_theme();
    let text_col = tokens::color(Token::Text, th);
    let muted_col = tokens::color(Token::TextMuted, th);
    let border_col = tokens::color(Token::Border, th);

    let x0 = MARGIN_LEFT;
    let pw = (w - MARGIN_LEFT - MARGIN_RIGHT).max(10.0);
    let total_h = (h - MARGIN_TOP - MARGIN_BOTTOM - PANEL_GAP * 3.0).max(40.0);
    let ph = total_h / 4.0;
    let py = |idx: usize| MARGIN_TOP + idx as f64 * (ph + PANEL_GAP);

    // Live cursor readout bar across the top.
    cr.set_source_rgba(text_col.0, text_col.1, text_col.2, 0.95);
    cr.set_font_size(11.0);
    cr.move_to(x0, 17.0);
    let _ = cr.show_text(&format_readout(m));

    // 1. Wind (TWS & Gusts) + direction arrows + secondary models
    let y0 = py(0);
    draw_panel_frame(
        cr,
        x0,
        y0,
        pw,
        ph,
        "Wind & gusts (kn)",
        &[(0.22, 0.58, 0.92, "TWS"), (0.85, 0.35, 0.30, "Gust"), (0.90, 0.45, 0.25, "Limit")],
        m.max_tws,
        "",
        m,
        text_col,
        muted_col,
        border_col,
    );
    let _ = cr.save();
    cr.rectangle(x0, y0, pw, ph);
    cr.clip();
    // Non-overlapping anchorage / bailout labels inside top of Wind panel.
    let mut last_label_right = -1.0f64;
    cr.set_font_size(9.5);
    for s in &m.stops {
        let sx = x0 + s.from * pw;
        let sw = (s.to - s.from) * pw;
        if sw < 28.0 || sx < last_label_right + 4.0 {
            continue;
        }
        let col = if s.label.starts_with("Bailout") { (0.85, 0.50, 0.12) } else { (0.14, 0.58, 0.48) };
        cr.set_source_rgba(col.0, col.1, col.2, 0.95);
        cr.move_to(sx + 3.0, y0 + 11.0);
        let _ = cr.show_text(&s.label);
        let tw = cr.text_extents(&s.label).map(|e| e.width()).unwrap_or(40.0);
        last_label_right = sx + 3.0 + tw;
    }
    if m.wind_limit_kn > 0.0 && m.wind_limit_kn < m.max_tws {
        let ly = y0 + ph * (1.0 - m.wind_limit_kn / m.max_tws);
        cr.set_source_rgba(0.90, 0.45, 0.25, 0.78);
        cr.set_dash(&[4.0, 4.0], 0.0);
        cr.set_line_width(1.1);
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
    // Sparse wind-direction arrows near top of Wind panel.
    let arrow_count = ((pw / 44.0).floor() as usize).clamp(4, 16);
    cr.set_source_rgba(muted_col.0, muted_col.1, muted_col.2, 0.7);
    cr.set_line_width(1.0);
    let arrow_y = if m.stops.is_empty() { y0 + 10.0 } else { y0 + 21.0 };
    for k in 0..=arrow_count {
        let frac = k as f64 / arrow_count as f64;
        if let Some(p) = nearest_point(m, frac) {
            draw_wind_arrow(cr, x0 + frac * pw, arrow_y, p.twd);
        }
    }
    let _ = cr.restore();

    // 2. Waves (m)
    let y1 = py(1);
    draw_panel_frame(cr, x0, y1, pw, ph, "Waves (m)", &[(0.15, 0.68, 0.80, "Hs"), (0.90, 0.45, 0.25, "Limit")], m.max_wave, "m", m, text_col, muted_col, border_col);
    if !m.has_waves {
        cr.set_source_rgba(muted_col.0, muted_col.1, muted_col.2, 0.85);
        cr.set_font_size(11.0);
        cr.move_to(x0 + 12.0, y1 + ph * 0.55);
        let _ = cr.show_text("No wave data in loaded forecast");
    } else {
        if m.wave_limit_m > 0.0 && m.wave_limit_m < m.max_wave {
            let ly = y1 + ph * (1.0 - m.wave_limit_m / m.max_wave);
            cr.set_source_rgba(0.90, 0.45, 0.25, 0.78);
            cr.set_dash(&[4.0, 4.0], 0.0);
            cr.set_line_width(1.1);
            cr.move_to(x0, ly);
            cr.line_to(x0 + pw, ly);
            let _ = cr.stroke();
            cr.set_dash(&[], 0.0);
        }
        let wave_pts: Vec<(f64, f64)> = m.points.iter().filter_map(|p| Some((x0 + p.x * pw, y1 + ph * (1.0 - (p.wave? / m.max_wave).clamp(0.0, 1.0))))).collect();
        if wave_pts.len() >= 2 {
            cr.set_source_rgba(0.15, 0.68, 0.80, 0.26);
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

    // 3. Boat Speed (SOG, sail vs motor vs anchor)
    let y2 = py(2);
    draw_panel_frame(
        cr,
        x0,
        y2,
        pw,
        ph,
        "Boat speed (kn)",
        &[(0.22, 0.72, 0.42, "Sail"), (0.92, 0.58, 0.18, "Motor"), (0.20, 0.65, 0.55, "Anchor")],
        m.max_sog,
        "",
        m,
        text_col,
        muted_col,
        border_col,
    );
    cr.set_line_width(2.0);
    for pair in m.points.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        if b.anchored {
            cr.set_source_rgba(0.20, 0.65, 0.55, 0.85);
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
    draw_panel_frame(
        cr,
        x0,
        y3,
        pw,
        ph,
        "True wind angle (°)",
        &[(0.90, 0.35, 0.30, "Upwind"), (0.22, 0.72, 0.42, "Reach"), (0.22, 0.58, 0.92, "Run")],
        180.0,
        "°",
        m,
        text_col,
        muted_col,
        border_col,
    );
    cr.set_line_width(2.0);
    for pair in m.points.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        if a.anchored || b.anchored {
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
    cr.set_source_rgba(muted_col.0, muted_col.1, muted_col.2, 0.9);
    cr.set_font_size(10.0);
    for d in &m.days {
        let dx = x0 + d.x * pw;
        cr.move_to(dx + 2.0, y3 + ph + 14.0);
        let _ = cr.show_text(&d.label);
    }

    // Vertical playback cursor across all 4 panels + dots at active series.
    let cx = x0 + m.cursor_x * pw;
    cr.set_source_rgba(0.95, 0.80, 0.25, 0.95);
    cr.set_line_width(1.5);
    cr.move_to(cx, MARGIN_TOP);
    cr.line_to(cx, y3 + ph);
    let _ = cr.stroke();
    if let Some(p) = nearest_point(m, m.cursor_x) {
        draw_cursor_dot(cr, cx, y0 + ph * (1.0 - (p.tws / m.max_tws).clamp(0.0, 1.0)), 0.22, 0.58, 0.92);
        if let Some(hs) = p.wave {
            draw_cursor_dot(cr, cx, y1 + ph * (1.0 - (hs / m.max_wave).clamp(0.0, 1.0)), 0.15, 0.68, 0.80);
        }
        let sc = if p.anchored { (0.20, 0.65, 0.55) } else if p.motoring { (0.92, 0.58, 0.18) } else { (0.22, 0.72, 0.42) };
        draw_cursor_dot(cr, cx, y2 + ph * (1.0 - (p.sog / m.max_sog).clamp(0.0, 1.0)), sc.0, sc.1, sc.2);
        if !p.anchored {
            let tc = if p.twa < 55.0 { (0.90, 0.35, 0.30) } else if p.twa < 150.0 { (0.22, 0.72, 0.42) } else { (0.22, 0.58, 0.92) };
            draw_cursor_dot(cr, cx, y3 + ph * (1.0 - (p.twa / 180.0).clamp(0.0, 1.0)), tc.0, tc.1, tc.2);
        }
    }
}
