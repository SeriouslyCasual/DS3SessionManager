//! A Session row's expanded part: what the player has equipped, their
//! health, level and attributes, and under those the user's note and tags
//! with the way to the Details panel (mockup 3b).
//!
//! ```text
//! | [R1] [R2] [R3]                | Health 1214 / 1380  ▬▬▬▬▬▬▬  |
//! | [L1] [L2] [L3]                | Level  Weapon  Focus  Stamina |
//! | [He] [Ch] [Ar] [Le]           | Vigor 27  Attunement 10  ...  |
//! | [R1] [R2] [R3] [R4]           | note icon  "note" [tag] [Details] |
//! ```
//!
//! The equipment is a grid as in the game's equipment menu: a picture tile
//! per slot with the item's name beside it (tiles alone when the cells get
//! too narrow). A row without a character (no game access, or the player
//! isn't in the world yet) shows the last line only. The last line stands
//! at the foot of the figures, level with the last line of equipment, so
//! five expanded rows fit a maximised window; in a narrow window the two
//! columns stack and it goes under them.

use super::detail::{self, Action};
use super::icons::{self, Icon};
use super::parts::{self, ButtonKind, Tone};
use super::people::{self, Person};
use super::rows::{Item, RowView, SLOTS, Sheet};
use super::theme;
use eframe::egui::text::{LayoutJob, TextWrapping};
use eframe::egui::{
    self, Align, CornerRadius, Layout, Pos2, Rect, Sense, Stroke, StrokeKind, Ui, UiBuilder, Vec2,
};

/// Space between the row and its expanded part, and under it.
const PAD_Y: f32 = 6.0;
/// Space between the equipment and the figures.
const COLUMN_GAP: f32 = 22.0;
/// Below this width the figures go under the equipment.
const STACK_BELOW: f32 = 430.0;
const SMALL: f32 = 12.5;
/// A figure's label and its value.
const STAT: f32 = 13.0;
/// The side of an item's picture tile. The game's pictures are kept at
/// 64 px, so this stays sharp up to 145 % scale.
const TILE: f32 = 44.0;
/// The smallest a tile shrinks to when even four bare tiles don't fit.
const TILE_MIN: f32 = 24.0;
/// Space between the columns of the grid: with names, and tiles only.
const CELL_GAP: f32 = 10.0;
const TILE_GAP: f32 = 6.0;
/// Space between the grid's lines.
const LINE_GAP: f32 = 4.0;
/// Space between a tile and its name.
const NAME_GAP: f32 = 8.0;
/// Narrower cells than this show the tiles alone (the name stays in the
/// tooltip); wider than the most, the grid stops growing.
const CELL_NAMED_MIN: f32 = 120.0;
const CELL_MAX: f32 = 210.0;
/// The attributes' full names, in the order of `Sheet::attributes`.
const ATTRIBUTES: [&str; 9] = [
    "Vigor",
    "Attunement",
    "Endurance",
    "Vitality",
    "Strength",
    "Dexterity",
    "Intelligence",
    "Faith",
    "Luck",
];
/// An attribute's cell (name at its left, figure at its right), the space
/// between two cells, and a line of them.
const ATTRIBUTE_W: f32 = 108.0;
const ATTRIBUTE_GAP: f32 = 22.0;
const ATTRIBUTE_H: f32 = 19.0;

/// One slot of the equipment grid in `rect`: a tile with the game's own
/// picture of the item (or our outline of its kind) and, when `named`, its
/// name over at most two lines with the upgrade in muted text. An empty
/// slot is a fainter tile alone.
fn cell(ui: &Ui, rect: Rect, slot: &str, item: Option<&Item>, named: bool, salt: (u64, usize)) {
    let side = rect.height();
    let tile = Rect::from_min_size(rect.min, Vec2::splat(side));
    let radius = CornerRadius::same(5);
    let (fill, line) = if item.is_some() {
        (theme::PANEL_HOVER, theme::LINE)
    } else {
        (theme::PANEL_HOVER.gamma_multiply(0.45), theme::LINE)
    };
    ui.painter().rect_filled(tile, radius, fill);
    ui.painter()
        .rect_stroke(tile, radius, Stroke::new(1.0, line), StrokeKind::Inside);
    let response = ui.interact(rect, ui.scope_id().with(("item", salt)), Sense::hover());
    let Some(item) = item else {
        parts::tooltip(response, &format!("{slot}: empty"));
        return;
    };
    // The outline keeps clear of the tile's edge; a picture fills it.
    if !parts::picture(ui, tile.shrink(1.0), item.picture) {
        icons::paint(
            ui.painter(),
            tile.shrink(side * 0.22),
            item.glyph,
            theme::MUTED,
        );
    }
    if named {
        let x = tile.right() + NAME_GAP;
        let room = (rect.right() - x).max(0.0);
        let font = theme::text(SMALL);
        let mut job = LayoutJob::default();
        let plain = |color| egui::TextFormat::simple(font.clone(), color);
        job.append(&item.name, 0.0, plain(theme::TEXT));
        if !item.plus.is_empty() {
            job.append(&item.plus, 5.0, plain(theme::MUTED));
        }
        job.wrap = TextWrapping {
            max_width: room,
            max_rows: 2,
            break_anywhere: false,
            overflow_character: Some('…'),
        };
        let name = ui.fonts_mut(|f| f.layout_job(job));
        let y = rect.center().y - name.size().y / 2.0;
        ui.painter().galley(Pos2::new(x, y), name, theme::TEXT);
    }
    let tip = if item.plus.is_empty() {
        format!("{slot}: {}", item.name)
    } else {
        format!("{slot}: {} {}", item.name, item.plus)
    };
    parts::tooltip(response, &tip);
}

/// The sizes of the equipment grid in `width`: the tile's side, a cell's
/// width, the gap between cells, and whether the names show.
fn grid(width: f32) -> (f32, f32, f32, bool) {
    let columns = SLOTS.iter().map(|l| l.len()).max().unwrap_or(4) as f32;
    let gaps = columns - 1.0;
    let named = ((width - gaps * CELL_GAP) / columns).min(CELL_MAX);
    if named >= CELL_NAMED_MIN {
        return (TILE, named, CELL_GAP, true);
    }
    let tile = ((width - gaps * TILE_GAP) / columns).clamp(TILE_MIN, TILE);
    (tile, tile, TILE_GAP, false)
}

/// The equipment laid out as the game's equipment menu: the right-hand
/// weapons, the left-hand weapons, the armour, the rings, one line each,
/// with every slot in its own column whether it holds something or not.
fn equipment(ui: &mut Ui, sheet: &Sheet, key: u64) {
    if sheet.items.is_empty() {
        ui.label(
            egui::RichText::new("Nothing equipped that ds3sm knows by name")
                .size(SMALL)
                .color(theme::MUTED),
        );
        return;
    }
    let width = ui.available_width();
    let (tile, cell_w, gap, named) = grid(width);
    for (line, names) in SLOTS.iter().enumerate() {
        if line > 0 {
            ui.add_space(LINE_GAP);
        }
        let (rect, _) = ui.allocate_exact_size(Vec2::new(width, tile), Sense::hover());
        for (col, slot) in names.iter().enumerate() {
            let held = sheet.items.iter().find(|i| i.place() == Some((line, col)));
            let left = rect.left() + col as f32 * (cell_w + gap);
            let r = Rect::from_min_size(Pos2::new(left, rect.top()), Vec2::new(cell_w, tile));
            cell(ui, r, slot, held, named, (key, line * 4 + col));
        }
    }
}

/// A muted label and its figure, side by side, both in the text face (the
/// narrow number face was hard to read at this size).
// One piece, so a line of them wraps between two and never inside one.
fn stat(ui: &mut Ui, label: &str, value: &str) {
    let label = ui
        .painter()
        .layout_no_wrap(label.to_owned(), theme::text(STAT), theme::MUTED);
    let value = ui
        .painter()
        .layout_no_wrap(value.to_owned(), theme::strong(STAT), theme::TEXT);
    let size = Vec2::new(label.size().x + 6.0 + value.size().x, ATTRIBUTE_H);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let y = |h: f32| rect.center().y - h / 2.0;
    let x = rect.left() + label.size().x + 6.0;
    ui.painter().galley(
        Pos2::new(rect.left(), y(label.size().y)),
        label,
        theme::MUTED,
    );
    ui.painter()
        .galley(Pos2::new(x, y(value.size().y)), value, theme::TEXT);
}

/// How many attributes stand on a line `width` wide: three as in the
/// game's own order (vigor, attunement, endurance; ...), fewer when narrow.
fn attribute_columns(width: f32) -> usize {
    (((width + ATTRIBUTE_GAP) / (ATTRIBUTE_W + ATTRIBUTE_GAP)).floor() as usize).clamp(1, 3)
}

/// The nine attributes by their full names, in columns: each name at the
/// left of its cell and its figure at the right, so the figures line up.
fn attributes(ui: &mut Ui, sheet: &Sheet) {
    let width = ui.available_width();
    let columns = attribute_columns(width);
    let cells: Vec<(&str, u32)> = ATTRIBUTES
        .iter()
        .zip(&sheet.attributes)
        .map(|(name, (_, value))| (*name, *value))
        .collect();
    for line in cells.chunks(columns) {
        let (rect, _) = ui.allocate_exact_size(Vec2::new(width, ATTRIBUTE_H), Sense::hover());
        for (col, (name, value)) in line.iter().enumerate() {
            let left = rect.left() + col as f32 * (ATTRIBUTE_W + ATTRIBUTE_GAP);
            ui.painter().text(
                Pos2::new(left, rect.center().y),
                egui::Align2::LEFT_CENTER,
                name,
                theme::text(STAT),
                theme::MUTED,
            );
            ui.painter().text(
                Pos2::new(left + ATTRIBUTE_W, rect.center().y),
                egui::Align2::RIGHT_CENTER,
                value.to_string(),
                theme::strong(STAT),
                theme::TEXT,
            );
        }
    }
}

/// Health, the four figures the game matches and shows, and the attributes.
fn figures(ui: &mut Ui, sheet: &Sheet) {
    stat(ui, "Health", &format!("{} / {}", sheet.hp, sheet.max_hp));
    ui.add_space(4.0);
    detail::health_bar(ui, sheet.hp, sheet.max_hp);
    ui.add_space(7.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(18.0, 2.0);
        // A level the attributes don't add up to (the stat check) is
        // shown with the one they do.
        let level = match sheet.real_level {
            Some(real) => format!("{} (attributes: {real})", sheet.level),
            None => sheet.level.to_string(),
        };
        stat(ui, "Level", &level);
        stat(ui, "Weapon", &format!("+{}", sheet.weapon_level));
        stat(ui, "Focus", &sheet.focus.to_string());
        stat(ui, "Stamina", &sheet.stamina.to_string());
    });
    ui.add_space(5.0);
    attributes(ui, sheet);
}

/// The words of the last line: earlier meetings, then the note in quotes.
fn remembered(row: &RowView, person: Option<&Person>) -> String {
    let mut parts = Vec::new();
    if let Some((times, last)) = row.met {
        let times = if times == 1 {
            "once".to_owned()
        } else {
            format!("{times} times")
        };
        parts.push(format!("Met {times}, last {}.", people::ago_now(last)));
    }
    if let Some(note) = person.map(|p| p.note.as_str()).filter(|n| !n.is_empty()) {
        parts.push(format!("“{note}”"));
    }
    if parts.is_empty() && row.steam_id.is_some() {
        parts.push("No note yet.".into());
    }
    parts.join(" ")
}

/// The last line: the note icon, what is remembered, the tags, and the
/// Details button at the right.
fn last_line(ui: &mut Ui, row: &RowView, person: Option<&Person>) -> Option<Action> {
    let mut out = None;
    let width = ui.available_width();
    ui.allocate_ui_with_layout(
        Vec2::new(width, theme::CONTROL_HEIGHT),
        Layout::right_to_left(Align::Center),
        |ui| {
            if parts::button(ui, ButtonKind::Quiet, Some(Icon::Panel), "Details").clicked() {
                out = Some(Action::Details(row.key, None, None));
            }
            let room = ui.available_width();
            ui.allocate_ui_with_layout(
                Vec2::new(room, theme::CONTROL_HEIGHT),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = theme::GAP_XS + 2.0;
                    let text = remembered(row, person);
                    if !text.is_empty() {
                        icons::show(ui, Icon::Note, 14.0, theme::MUTED);
                    }
                    let tags: &[String] = person.map_or(&[], |p| p.tags.as_slice());
                    // The tags keep their room; the words take the rest.
                    let tag_room: f32 = tags
                        .iter()
                        .map(|t| {
                            let g = ui.painter().layout_no_wrap(
                                t.clone(),
                                theme::text(theme::SIZE_SMALL),
                                theme::MUTED,
                            );
                            g.size().x + 2.0 * theme::GAP_S + theme::GAP_XS + 2.0
                        })
                        .sum();
                    let words = (ui.available_width() - tag_room).max(40.0);
                    let mut job = LayoutJob::simple_singleline(
                        text.clone(),
                        theme::text(SMALL),
                        theme::MUTED,
                    );
                    job.wrap = TextWrapping::truncate_at_width(words);
                    let galley = ui.fonts_mut(|f| f.layout_job(job));
                    let elided = galley.elided;
                    let (rect, response) = ui.allocate_exact_size(galley.size(), Sense::hover());
                    ui.painter().galley(rect.min, galley, theme::MUTED);
                    if elided {
                        parts::tooltip(response, &text);
                    }
                    for tag in tags {
                        parts::chip(ui, Tone::Neutral, tag);
                    }
                },
            );
        },
    );
    out
}

/// Draw the expanded part of `row` under it, from `left` (where the row's
/// name starts) to the row's right edge. `fill` is the row's own
/// background, when it has one.
pub fn show(
    ui: &mut Ui,
    row: &RowView,
    person: Option<&Person>,
    left: f32,
    right: f32,
    fill: Option<egui::Color32>,
) -> Option<Action> {
    let top = ui.cursor().top();
    let full = ui.max_rect();
    // The background comes first in the paint order, its size last.
    let background = ui.painter().add(egui::Shape::Noop);
    let inner = Rect::from_min_max(Pos2::new(left, top), Pos2::new(right, f32::INFINITY));
    // An id from the row's key alone. An `id_salt` would not do: egui
    // mixes the parent's widget count into the ids of the child's own
    // controls, so the Details button would get a new id, and lose the
    // focus, whenever a row above it changed.
    let mut child = ui.new_child(
        UiBuilder::new()
            .scope_id(ui.scope_id().with(("expanded", row.key)))
            .max_rect(inner)
            .layout(Layout::top_down(Align::Min)),
    );
    child.spacing_mut().item_spacing.y = 0.0;
    child.painter().line_segment(
        [Pos2::new(left, top), Pos2::new(right, top)],
        Stroke::new(1.0, theme::LINE),
    );
    child.add_space(PAD_Y);
    let mut out = None;
    let width = child.available_width();
    match &row.sheet {
        Some(sheet) if width >= STACK_BELOW => {
            // 1.3 parts to 1, as the mockup.
            let gear = (width - COLUMN_GAP) * 1.3 / 2.3;
            child.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.allocate_ui_with_layout(
                    Vec2::new(gear, 0.0),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        ui.set_width(gear);
                        equipment(ui, sheet, row.key);
                    },
                );
                ui.add_space(COLUMN_GAP);
                let rest = width - gear - COLUMN_GAP;
                ui.allocate_ui_with_layout(
                    Vec2::new(rest, 0.0),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        ui.set_width(rest);
                        let top = ui.cursor().top();
                        figures(ui, sheet);
                        // The last line ends level with the equipment.
                        let lines = SLOTS.len() as f32;
                        let gear_h = lines * grid(gear).0 + (lines - 1.0) * LINE_GAP;
                        let foot = top + gear_h - theme::CONTROL_HEIGHT;
                        ui.add_space((foot - ui.cursor().top()).max(4.0));
                        out = last_line(ui, row, person);
                    },
                );
            });
        }
        Some(sheet) => {
            equipment(&mut child, sheet, row.key);
            child.add_space(6.0);
            figures(&mut child, sheet);
            child.add_space(6.0);
            out = last_line(&mut child, row, person);
        }
        None => out = last_line(&mut child, row, person),
    }
    child.add_space(PAD_Y);
    let bottom = child.min_rect().bottom();
    let whole = Rect::from_min_max(Pos2::new(full.left(), top), Pos2::new(full.right(), bottom));
    if let Some(fill) = fill {
        ui.painter()
            .set(background, egui::Shape::rect_filled(whole, 0, fill));
    }
    ui.allocate_rect(whole, Sense::hover());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_equipment_grid_drops_the_names_when_narrow() {
        // Wide: names beside full-size tiles, the cells capped.
        assert_eq!(grid(2000.0), (TILE, CELL_MAX, CELL_GAP, true));
        let (tile, w, _, named) = grid(4.0 * 130.0 + 3.0 * CELL_GAP);
        assert!(named && tile == TILE && (w - 130.0).abs() < 0.01);
        // Too narrow for a readable name: tiles alone, still full size.
        assert_eq!(grid(300.0), (TILE, TILE, TILE_GAP, false));
        // Very narrow: the tiles shrink, never below the least.
        assert_eq!(grid(100.0).0, TILE_MIN);
    }

    #[test]
    fn the_attributes_stand_three_to_a_line_when_there_is_room() {
        assert_eq!(
            attribute_columns(3.0 * ATTRIBUTE_W + 2.0 * ATTRIBUTE_GAP),
            3
        );
        assert_eq!(attribute_columns(2000.0), 3);
        assert_eq!(attribute_columns(3.0 * ATTRIBUTE_W + ATTRIBUTE_GAP), 2);
        assert_eq!(attribute_columns(50.0), 1);
    }

    #[test]
    fn the_last_line_says_what_is_remembered() {
        let mut row = crate::gui::rows::tests_support::plain_row(7, "Moth Vicar");
        assert_eq!(remembered(&row, None), "No note yet.");
        let person = Person {
            note: "Bows first".into(),
            ..Person::default()
        };
        assert_eq!(remembered(&row, Some(&person)), "“Bows first”");
        // Met once, a moment ago.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as i128);
        row.met = Some((1, now));
        assert_eq!(
            remembered(&row, Some(&person)),
            "Met once, last today. “Bows first”"
        );
        // A player the game has without a session: nothing to remember by.
        row.steam_id = None;
        row.met = None;
        assert_eq!(remembered(&row, None), "");
    }
}
