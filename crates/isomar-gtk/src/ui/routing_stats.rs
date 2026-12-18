//! The statistics of the alternatives of a weather-route search, side by side.

use adw::prelude::*;
use isomar_app::vm::stats::Section;
use std::cell::RefCell;
use std::collections::HashMap;

struct CachedPanel {
    panel: super::float::Panel,
    heads: Vec<String>,
    sections: Vec<Section>,
}

thread_local! {
    static PANELS: RefCell<HashMap<String, CachedPanel>> = RefCell::new(HashMap::new());
}

/// The heading of the alternative drawn in token `colour`: its swatch and its number.
pub fn head(colour: &str, n: usize) -> String {
    use isomar_app::tokens::{self, Token};
    let token = Token::ALL.iter().copied().find(|t| t.name() == colour).unwrap_or(Token::Route);
    let (r, g, b, _) = tokens::color(token, super::theme::token_theme());
    let hex = format!("#{:02x}{:02x}{:02x}", (r * 255.0).round() as u8, (g * 255.0).round() as u8, (b * 255.0).round() as u8);
    format!("<span foreground=\"{hex}\" size=\"large\">●</span> <b>{n}</b>")
}

fn build_content(heads: &[String], sections: &[Section]) -> adw::ToolbarView {
    let grid = gtk::Grid::builder().column_spacing(18).row_spacing(6).margin_top(12).margin_bottom(12).margin_start(18).margin_end(18).build();
    let mut row = 0;
    for (k, markup) in heads.iter().enumerate() {
        let head = gtk::Label::builder().xalign(0.0).build();
        head.set_markup(markup);
        grid.attach(&head, k as i32 + 1, row, 1, 1);
    }
    row += 1;
    for section in sections {
        let title = gtk::Label::builder().label(&section.title).xalign(0.0).css_classes(["heading"]).margin_top(10).build();
        grid.attach(&title, 0, row, heads.len() as i32 + 1, 1);
        row += 1;
        for (label, cells) in &section.rows {
            grid.attach(&gtk::Label::builder().label(label).xalign(0.0).hexpand(true).wrap(true).max_width_chars(34).build(), 0, row, 1, 1);
            for (k, cell) in cells.iter().enumerate() {
                grid.attach(&gtk::Label::builder().label(cell).xalign(0.0).css_classes(["numeric"]).wrap(true).max_width_chars(24).build(), k as i32 + 1, row, 1, 1);
            }
            row += 1;
        }
    }
    let scroller = gtk::ScrolledWindow::builder().child(&grid).vexpand(true).build();
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::new());
    toolbar.set_content(Some(&scroller));
    toolbar
}

fn open_or_update(title: &str, heads: &[String], sections: &[Section], toggle: bool) {
    if heads.is_empty() {
        return;
    }
    let cached = PANELS.with(|p| {
        let map = p.borrow();
        map.get(title).map(|c| (c.panel.clone(), c.heads == heads && c.sections == sections))
    });
    if let Some((panel, same)) = cached {
        if same {
            if toggle && panel.is_mapped() {
                panel.close();
            } else {
                panel.present();
            }
            return;
        }
        panel.set_content(Some(&build_content(heads, sections)));
        PANELS.with(|p| {
            if let Some(c) = p.borrow_mut().get_mut(title) {
                c.heads = heads.to_vec();
                c.sections = sections.to_vec();
            }
        });
        panel.present();
        return;
    }
    let panel = super::float::window(title, 240 + 190 * heads.len() as i32, 640);
    panel.set_content(Some(&build_content(heads, sections)));
    PANELS.with(|p| {
        p.borrow_mut().insert(
            title.to_string(),
            CachedPanel { panel: panel.clone(), heads: heads.to_vec(), sections: sections.to_vec() },
        );
    });
    panel.present();
}

/// Toggles a table of `sections`, a column under each of `heads` (Pango markup).
/// Reuses the cached panel for the same data; rebuilds only when `heads` or `sections` change.
pub fn show_sections(title: &str, heads: &[String], sections: &[Section]) {
    open_or_update(title, heads, sections, true);
}

/// Opens or updates a table of `sections` without toggling it closed if already visible.
pub fn present_sections(title: &str, heads: &[String], sections: &[Section]) {
    open_or_update(title, heads, sections, false);
}

