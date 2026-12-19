//! The Session page: the players of the current session, one row each, or
//! the waiting screen when there is nobody to list.
//!
//! `rows.rs` decides what each row says; this file only places and paints
//! it. A row is laid out on fixed columns, as the approved mockups (3a, 3c,
//! 3d) draw it:
//!
//! ```text
//! |edge| avatar | name, level      | place     | [graph] | ping | [jitter lost] | path | menu |
//! |    |        | other name       | badges    |         |      |               |      |      |
//! |    |        | ! a line for what needs action                                              |
//! ```
//!
//! The three row modes differ only in the columns between place and path.
//! Every row's height follows from its content alone, so a row is given
//! its space first and painted into it.
//!
//! A click on a row (or Enter with the keyboard on it) expands it in place
//! (`expand.rs`); the "…" at its end and a right-click open the player's
//! menu. What the user asks for is returned as [`Action`]s; the window
//! carries them out.

use std::sync::OnceLock;

use super::detail::{Action, Focus, Tab};
use super::expand;
use super::icons::{self, Icon, Polyline};
use super::parts::{self, ButtonKind, ItemKind, Tone};
use super::people::People;
use super::rows::{HISTORY_S, Opens, PingHistory, PingTone, RowView};
use super::theme;
use crate::config::RowMode;
use eframe::egui::text::{LayoutJob, TextWrapping};
use eframe::egui::{
    self, Align, Color32, CornerRadius, FontId, Galley, Layout, Pos2, Rect, Sense, Stroke,
    StrokeKind, Ui, UiBuilder, Vec2,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Space above and below a row's content.
const PAD_Y: f32 = 7.0;
/// Space between columns.
const GAP: f32 = 12.0;
/// Space at the right end of a row.
const PAD_RIGHT: f32 = 10.0;
const EDGE: f32 = 3.0;
const AVATAR: f32 = 34.0;
const PING_W: f32 = 78.0;
const GRAPH_W: f32 = 110.0;
const GRAPH_H: f32 = 26.0;
const FIGURE_W: f32 = 54.0;
const PATH_W: f32 = 92.0;
const MENU_W: f32 = 24.0;
/// A row's content with badges under the place: the place's line, a gap
/// and a chip.
const WITH_BADGES: f32 = 41.0;
/// One alert line and the gap above it.
const LINE_H: f32 = 18.0;
const LINE_GAP: f32 = 4.0;
const HEAD_H: f32 = 26.0;
/// The side icon beside a name.
const NAME_ICON: f32 = 15.0;
/// The covenant's picture after the level: as tall as the name's line
/// allows without touching the second line.
const COVENANT_ICON: f32 = 22.0;
const NAME_GAP: f32 = 7.0;
/// The ping figure (design brief: "ping about 18 px").
const PING_SIZE: f32 = 18.0;
/// A break in the graph's line where no measurement came for this long,
/// seconds.
const GRAPH_BREAK_S: f64 = 4.0;

/// What a column holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Col {
    Edge,
    Avatar,
    Who,
    Place,
    Graph,
    Ping,
    Jitter,
    Lost,
    Path,
    Menu,
}

/// The columns of a row in `mode`, left to right, each with its fixed
/// width or (negative) its share of the width left over.
fn columns(mode: RowMode) -> Vec<(Col, f32)> {
    // A share is written as a negative number: -1.5 is 1.5 parts.
    let mut v = vec![(Col::Edge, EDGE), (Col::Avatar, AVATAR), (Col::Who, -1.5)];
    match mode {
        RowMode::Simple => v.extend([(Col::Place, -1.1), (Col::Ping, PING_W)]),
        RowMode::Graph => v.extend([
            (Col::Place, -1.0),
            (Col::Graph, GRAPH_W),
            (Col::Ping, PING_W),
        ]),
        RowMode::Detailed => v.extend([
            (Col::Place, -1.0),
            (Col::Ping, PING_W),
            (Col::Jitter, FIGURE_W),
            (Col::Lost, FIGURE_W),
        ]),
    }
    v.extend([(Col::Path, PATH_W), (Col::Menu, MENU_W)]);
    v
}

/// Where each column of `mode` lies in a row from `left` to `right`: its
/// kind and its left and right edge.
fn spans(mode: RowMode, left: f32, right: f32) -> Vec<(Col, f32, f32)> {
    let cols = columns(mode);
    let fixed: f32 = cols.iter().map(|(_, w)| w.max(0.0)).sum();
    let parts: f32 = cols.iter().map(|(_, w)| (-w).max(0.0)).sum();
    let gaps = GAP * (cols.len() - 1) as f32;
    let spare = (right - PAD_RIGHT - left - fixed - gaps).max(0.0);
    let mut x = left;
    cols.into_iter()
        .map(|(col, w)| {
            let width = if w < 0.0 { spare * -w / parts } else { w };
            let span = (col, x, x + width);
            x += width + GAP;
            span
        })
        .collect()
}

/// The height of a row: its content, its alert lines and the padding.
fn row_height(row: &RowView) -> f32 {
    let content = if row.badges.is_empty() {
        AVATAR
    } else {
        WITH_BADGES
    };
    2.0 * PAD_Y + content + row.lines.len() as f32 * (LINE_H + LINE_GAP)
}

/// `text` on one line, cut with "…" at `width`.
fn cut(ui: &Ui, text: &str, font: FontId, color: Color32, width: f32) -> Arc<Galley> {
    let mut job = LayoutJob::simple_singleline(text.to_owned(), font, color);
    job.wrap = TextWrapping::truncate_at_width(width.max(0.0));
    ui.fonts_mut(|f| f.layout_job(job))
}

/// Paint `galley` with its left edge at `x`, centred on `y`. Returns the
/// rectangle it covers.
fn paint_left(ui: &Ui, galley: Arc<Galley>, x: f32, y: f32) -> Rect {
    let pos = Pos2::new(x, y - galley.size().y / 2.0);
    let rect = Rect::from_min_size(pos, galley.size());
    ui.painter().galley(pos, galley, theme::TEXT);
    rect
}

/// A tooltip over `rect` (nothing else reacts there).
fn hint(ui: &Ui, rect: Rect, salt: (u64, &str), text: &str) {
    if text.is_empty() {
        return;
    }
    let response = ui.interact(rect, ui.scope_id().with(salt), Sense::hover());
    parts::tooltip(response, text);
}

/// A place to add parts inside `rect`, laid out by `layout`, cut at its
/// edges.
fn cell(ui: &mut Ui, rect: Rect, salt: (u64, &str), layout: Layout) -> Ui {
    let mut child = ui.new_child(UiBuilder::new().id_salt(salt).max_rect(rect).layout(layout));
    child.set_clip_rect(rect.expand(1.0).intersect(ui.clip_rect()));
    child
}

/// A figure at the right edge of `rect`, with an optional small unit after
/// it.
fn figure(
    ui: &mut Ui,
    rect: Rect,
    salt: (u64, &str),
    text: &str,
    font: FontId,
    color: Color32,
    unit: Option<&str>,
) {
    let mut c = cell(ui, rect, salt, Layout::right_to_left(Align::Center));
    c.spacing_mut().item_spacing.x = 2.0;
    if let Some(unit) = unit {
        // Lowered a little, so the small unit sits on the figure's
        // baseline rather than at its middle.
        let galley = c
            .painter()
            .layout_no_wrap(unit.to_owned(), theme::text(11.0), theme::MUTED);
        let (r, _) = c.allocate_exact_size(galley.size(), Sense::hover());
        c.painter()
            .galley(r.min + Vec2::new(0.0, 2.5), galley, theme::MUTED);
    }
    parts::number(&mut c, text, font, color);
}

/// The column titles.
fn head(ui: &mut Ui, mode: RowMode) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), HEAD_H), Sense::hover());
    let painter = ui.painter();
    painter.line_segment(
        [rect.left_bottom(), rect.right_bottom()],
        Stroke::new(1.0, theme::LINE),
    );
    let font = theme::text(theme::SIZE_SMALL);
    for (col, a, b) in spans(mode, rect.left(), rect.right()) {
        let (title, right) = match col {
            Col::Who => ("Player", false),
            Col::Place => ("Place", false),
            Col::Graph => ("Last 60 s", false),
            Col::Ping => ("Ping", true),
            Col::Jitter => ("Jitter", true),
            Col::Lost => ("Lost", true),
            Col::Path => ("Path", false),
            Col::Edge | Col::Avatar | Col::Menu => continue,
        };
        let (x, align) = if right {
            (b, egui::Align2::RIGHT_CENTER)
        } else {
            (a, egui::Align2::LEFT_CENTER)
        };
        painter.text(
            Pos2::new(x, rect.center().y),
            align,
            title,
            font.clone(),
            theme::MUTED,
        );
    }
}

/// The warning mark after a level the stat check found wrong.
const LEVEL_MARK: f32 = 11.0;
const LEVEL_MARK_GAP: f32 = 3.0;

/// The name, level and icons on the first line and the other name beneath.
fn who(ui: &mut Ui, row: &RowView, area: Rect, out: &mut Vec<Action>) {
    let name_font = if row.quiet {
        theme::text(theme::SIZE_BODY)
    } else {
        theme::strong(theme::SIZE_BODY)
    };
    let name_ink = if row.quiet { theme::MUTED } else { theme::TEXT };
    let two = row.second.is_some();
    let y1 = if two {
        area.center().y - 9.0
    } else {
        area.center().y
    };
    let mut x = area.left();
    let mut tail = 0.0;
    let level = row.character.as_ref().map(|c| c.level.to_string());
    let covenant = row.character.as_ref().and_then(|c| c.covenant.as_deref());
    let small = theme::text(theme::SIZE_SMALL);
    // A level the attributes can't have (the stat check) is a warning: in
    // the warning colour with its mark, and a click opens the findings.
    let wrong = row
        .character
        .as_ref()
        .and_then(|c| c.level_wrong.as_deref());
    let level_ink = if wrong.is_some() {
        theme::BAD
    } else {
        theme::MUTED
    };
    let level_galley = level.map(|l| ui.painter().layout_no_wrap(l, small.clone(), level_ink));
    if let Some(g) = &level_galley {
        tail += NAME_GAP + g.size().x;
        if wrong.is_some() {
            tail += LEVEL_MARK_GAP + LEVEL_MARK;
        }
    }
    if covenant.is_some() {
        tail += NAME_GAP + COVENANT_ICON;
    }
    if let Some(c) = &row.character {
        let r = Rect::from_center_size(Pos2::new(x + NAME_ICON / 2.0, y1), Vec2::splat(NAME_ICON));
        icons::paint(ui.painter(), r, c.side.icon(), c.side.color());
        hint(ui, r, (row.key, "side"), &c.side_label);
        x += NAME_ICON + NAME_GAP;
    }
    let galley = cut(ui, &row.lead, name_font, name_ink, area.right() - x - tail);
    let elided = galley.elided;
    let r = paint_left(ui, galley, x, y1);
    if elided {
        hint(ui, r, (row.key, "name"), &row.lead);
    }
    x = r.right();
    if let Some(g) = level_galley {
        x += NAME_GAP;
        let mut r = paint_left(ui, g, x, y1 + 0.5);
        match wrong {
            None => hint(ui, r, (row.key, "level"), "Soul level"),
            Some(why) => {
                let mark = Rect::from_center_size(
                    Pos2::new(r.right() + LEVEL_MARK_GAP + LEVEL_MARK / 2.0, y1),
                    Vec2::splat(LEVEL_MARK),
                );
                icons::paint(ui.painter(), mark, Icon::Alert, theme::BAD);
                r = r.union(mark);
                let press = ui
                    .interact(r, ui.scope_id().with((row.key, "level")), Sense::click())
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                if press.clicked() {
                    out.push(Action::Details(row.key, Some(Tab::Character), None));
                }
                parts::tooltip(
                    press,
                    &format!("Invalid stats. {why} Click for the details."),
                );
            }
        }
        x = r.right();
    }
    if let Some(name) = covenant {
        x += NAME_GAP;
        let r = Rect::from_center_size(
            Pos2::new(x + COVENANT_ICON / 2.0, y1),
            Vec2::splat(COVENANT_ICON),
        );
        let picture = row.character.as_ref().and_then(|c| c.covenant_picture);
        if !parts::picture(ui, r, picture) {
            icons::paint(ui.painter(), r, Icon::Shield, theme::MUTED);
        }
        hint(ui, r, (row.key, "covenant"), name);
    }
    if let Some(second) = &row.second {
        let galley = cut(ui, second, theme::text(12.5), theme::MUTED, area.width());
        let elided = galley.elided;
        let r = paint_left(ui, galley, area.left(), area.center().y + 10.0);
        if elided {
            hint(ui, r, (row.key, "second"), second);
        }
    }
}

/// Space between two badges.
const BADGE_GAP: f32 = 4.0;

/// How many of the badges (their widths, in order) fit in `width`. When
/// not all do, room is kept for the "+N" chip (`more` wide) that stands
/// for the rest.
fn badges_shown(widths: &[f32], width: f32, more: f32) -> usize {
    let all: f32 = widths.iter().sum::<f32>() + BADGE_GAP * widths.len().saturating_sub(1) as f32;
    if all <= width {
        return widths.len();
    }
    let mut used = 0.0;
    for (i, w) in widths.iter().enumerate() {
        used += w + BADGE_GAP;
        if used + more > width {
            return i;
        }
    }
    widths.len()
}

/// The place, and the badges under it. A badge that leads somewhere (the
/// "shared copy" one) is a button.
fn place(ui: &mut Ui, row: &RowView, area: Rect, out: &mut Vec<Action>) {
    let ink = if row.place_muted || row.quiet {
        theme::MUTED
    } else {
        theme::TEXT
    };
    let badges = !row.badges.is_empty();
    let y = if badges {
        area.top() + 9.0
    } else {
        area.center().y
    };
    if !row.place.is_empty() {
        let galley = cut(
            ui,
            &row.place,
            theme::text(theme::SIZE_BODY),
            ink,
            area.width(),
        );
        let r = paint_left(ui, galley, area.left(), y);
        if let Some(tip) = &row.place_tip {
            hint(ui, r, (row.key, "place"), tip);
        }
    }
    if badges {
        let line = Rect::from_min_max(Pos2::new(area.left(), area.bottom() - 20.0), area.max);
        let mut c = cell(
            ui,
            line,
            (row.key, "badges"),
            Layout::left_to_right(Align::Center),
        );
        c.spacing_mut().item_spacing.x = BADGE_GAP;
        // A chip is its text and a margin each side.
        let chip_width = |text: &str| {
            let font = theme::text(theme::SIZE_SMALL);
            let galley = ui
                .painter()
                .layout_no_wrap(text.to_owned(), font, theme::MUTED);
            galley.size().x + 2.0 * theme::GAP_S
        };
        let widths: Vec<f32> = row.badges.iter().map(|b| chip_width(&b.text)).collect();
        let shown = badges_shown(&widths, area.width(), chip_width("+9"));
        for (i, b) in row.badges[..shown].iter().enumerate() {
            let chip = parts::chip(&mut c, b.tone, &b.text);
            if let Some(opens) = b.opens {
                let id = c.scope_id().with(("badge", i));
                let press = c
                    .interact(chip.rect, id, Sense::click())
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                if press.clicked() {
                    let tab = match opens {
                        Opens::History => Tab::History,
                        Opens::Character => Tab::Character,
                    };
                    out.push(Action::Details(row.key, Some(tab), None));
                }
                parts::tooltip(press, &b.tip);
            } else {
                parts::tooltip(chip, &b.tip);
            }
        }
        // The ones that don't fit are counted, and named on hover.
        if shown < row.badges.len() {
            let rest: Vec<&str> = row.badges[shown..]
                .iter()
                .map(|b| b.text.as_str())
                .collect();
            let more = format!("+{}", rest.len());
            parts::tooltip(parts::chip(&mut c, Tone::Neutral, &more), &rest.join(", "));
        }
    }
}

/// The ping figure and, in the modes without the figures' own columns, the
/// "unstable" mark under it.
fn ping(ui: &mut Ui, row: &RowView, mode: RowMode, area: Rect) {
    let Some(ms) = row.ping else {
        ui.painter().text(
            area.right_center(),
            egui::Align2::RIGHT_CENTER,
            "–",
            theme::text(theme::SIZE_BODY),
            theme::MUTED,
        );
        return;
    };
    let ink = match row.ping_tone {
        PingTone::Neutral => theme::TEXT,
        PingTone::Warm => theme::WARN,
        PingTone::Bad => theme::BAD,
    };
    let mark = row.unstable && mode != RowMode::Detailed;
    let top = if mark {
        area.center().y - 18.0
    } else {
        area.center().y - 11.0
    };
    let line = Rect::from_min_max(
        Pos2::new(area.left(), top),
        Pos2::new(area.right(), top + 22.0),
    );
    figure(
        ui,
        line,
        (row.key, "ping"),
        &format!("{ms:.0}"),
        theme::number_strong(PING_SIZE),
        ink,
        Some("ms"),
    );
    hint(ui, line, (row.key, "ping-tip"), "Typical ping");
    if mark {
        let y = top + 22.0 + 7.0;
        let galley =
            ui.painter()
                .layout_no_wrap("unstable".to_owned(), theme::text(11.0), theme::WARN);
        let x = area.right() - galley.size().x;
        let text = paint_left(ui, galley, x, y);
        let icon = Rect::from_center_size(Pos2::new(x - 9.0, y), Vec2::splat(12.0));
        icons::paint(ui.painter(), icon, Icon::Wave, theme::WARN);
        hint(
            ui,
            text.union(icon),
            (row.key, "unstable"),
            &unstable_tip(row),
        );
    }
}

/// Why the row is marked unstable, in figures.
fn unstable_tip(row: &RowView) -> String {
    let mut parts = Vec::new();
    if let Some(j) = row.jitter_ms {
        parts.push(format!("jitter {j:.0} ms"));
    }
    if let Some(l) = row.loss_pct {
        parts.push(if row.loss_resent {
            format!("{l:.0} % of the data sent again")
        } else {
            format!("{l:.0} % of checks unanswered")
        });
    }
    parts.join(", ")
}

/// A small figure in its own column (jitter, lost), warm when `high`.
fn small_figure(ui: &mut Ui, area: Rect, salt: (u64, &str), text: Option<String>, high: bool) {
    let ink = if high { theme::WARN } else { theme::MUTED };
    match text {
        Some(t) => figure(ui, area, salt, &t, theme::text(13.0), ink, None),
        None => {
            ui.painter().text(
                area.right_center(),
                egui::Align2::RIGHT_CENTER,
                "–",
                theme::text(13.0),
                theme::MUTED,
            );
        }
    }
}

/// The last minute of ping as a line: time runs left to right and ends at
/// `now`; the height is the ping, from 0 to the highest shown (at least
/// 60 ms, so a steady low ping stays a calm line near the bottom).
fn graph(ui: &Ui, area: Rect, samples: &[(f64, f32)], now: f64, hot: bool) {
    let rect = Rect::from_center_size(area.center(), Vec2::new(area.width(), GRAPH_H));
    let top = samples.iter().map(|(_, v)| *v).fold(60.0, f32::max);
    let ink = if hot { theme::BAD } else { theme::MUTED };
    let stroke = Stroke::new(1.3, ink);
    let at = |(t, v): (f64, f32)| {
        let age = ((now - t) / HISTORY_S).clamp(0.0, 1.0) as f32;
        Pos2::new(
            rect.right() - age * rect.width(),
            rect.bottom() - 2.0 - (v / top).clamp(0.0, 1.0) * (rect.height() - 4.0),
        )
    };
    let mut run: Vec<Pos2> = Vec::new();
    let mut last_t = f64::NEG_INFINITY;
    let flush = |run: &mut Vec<Pos2>| {
        match run.len() {
            0 => {}
            // One measurement alone is a dot.
            1 => {
                ui.painter().circle_filled(run[0], 1.2, ink);
            }
            _ => {
                ui.painter()
                    .add(egui::Shape::line(std::mem::take(run), stroke));
            }
        }
        run.clear();
    };
    for &(t, v) in samples {
        if t - last_t > GRAPH_BREAK_S {
            flush(&mut run);
        }
        run.push(at((t, v)));
        last_t = t;
    }
    flush(&mut run);
}

/// The id the row with `key` answers clicks and the keyboard under.
pub fn row_id(key: u64) -> egui::Id {
    egui::Id::unique(("session-row", key))
}

/// The id egui keeps a row's open-or-folded animation under.
fn expand_id(key: u64) -> egui::Id {
    egui::Id::unique(("session-row-expanded", key))
}

/// Whether the row with `key` still shows any of its expanded part (it is
/// open, or still folding).
pub fn showing_expanded(ctx: &egui::Context, key: u64) -> bool {
    egui::collapsing_header::CollapsingState::load(ctx, expand_id(key))
        .is_some_and(|s| s.openness(ctx) > 0.0)
}

/// The player's menu: the same under the "…" and on a right-click.
fn player_menu(ui: &mut Ui, row: &RowView, listed: bool, out: &mut Vec<Action>) {
    let Some(id) = row.steam_id else { return };
    let called = row.called();
    if parts::menu_item(ui, ItemKind::Plain, Some(Icon::User), "Open Steam profile").clicked() {
        out.push(Action::OpenProfile(id));
    }
    if parts::menu_item(ui, ItemKind::Plain, Some(Icon::Copy), "Copy Steam ID").clicked() {
        out.push(Action::CopyId(id));
    }
    if parts::menu_item(ui, ItemKind::Plain, Some(Icon::Note), "Edit note").clicked() {
        out.push(Action::Details(
            row.key,
            Some(Tab::History),
            Some(Focus::Note),
        ));
    }
    if parts::menu_item(ui, ItemKind::Plain, Some(Icon::Tag), "Tags").clicked() {
        out.push(Action::Details(
            row.key,
            Some(Tab::History),
            Some(Focus::Tag),
        ));
    }
    if parts::menu_item(ui, ItemKind::Plain, Some(Icon::Panel), "Details").clicked() {
        out.push(Action::Details(row.key, None, None));
    }
    parts::menu_separator(ui);
    if listed {
        if parts::menu_item(ui, ItemKind::Plain, Some(Icon::Block), "Unblock").clicked() {
            out.push(Action::Unblock(id, called.clone()));
        }
    } else if parts::menu_item(ui, ItemKind::Danger, Some(Icon::Block), "Block").clicked() {
        out.push(Action::Block(id, called.clone()));
    }
    if parts::menu_item(ui, ItemKind::Plain, Some(Icon::Clock), "Temporary block").clicked() {
        out.push(Action::TempBlock(id, called));
    }
}

/// One player's row, and under it its expanded part when open.
fn row(ui: &mut Ui, page: &Page<'_>, row: &RowView, out: &mut Vec<Action>) {
    let (mode, history, now) = (page.mode, page.history, page.now);
    // The row answers under an id of its own, made from its key: the
    // keyboard stays on it while rows above it come, go or change.
    let (rect, _) = ui.allocate_exact_size(
        Vec2::new(ui.available_width(), row_height(row)),
        Sense::hover(),
    );
    let response = ui.interact(rect, row_id(row.key), Sense::click());
    if response.gained_focus() {
        response.scroll_to_me(None);
    }
    let open = page.open.contains(&row.key);
    let selected = page.selected == Some(row.key);
    response.widget_info(|| {
        let state = if open { "expanded" } else { "folded" };
        egui::WidgetInfo::labeled(
            egui::Role::Button,
            true,
            format!("{}, {state}", row.called()),
        )
    });
    if response.clicked() {
        out.push(Action::Toggle(row.key));
    }
    let listed = page.listed.contains(&row.key);
    if row.steam_id.is_some() {
        parts::context_menu(&response, |ui| player_menu(ui, row, listed, out));
    }
    let fill = if selected {
        Some(theme::PANEL)
    } else if ui.rect_contains_pointer(rect) {
        Some(theme::tint(theme::PANEL, 0.55))
    } else {
        None
    };
    if let Some(fill) = fill {
        ui.painter().rect_filled(rect, 0, fill);
    }
    if response.has_focus() {
        ui.painter()
            .rect_stroke(rect.shrink(1.0), 0, theme::FOCUS, StrokeKind::Inside);
    }
    let content = if row.badges.is_empty() {
        AVATAR
    } else {
        WITH_BADGES
    };
    let top = rect.top() + PAD_Y;
    let mut who_left = rect.left();
    let mut edge_x = (rect.left(), rect.left() + EDGE);
    for (col, a, b) in spans(mode, rect.left(), rect.right()) {
        let area = Rect::from_min_max(Pos2::new(a, top), Pos2::new(b, top + content));
        match col {
            // Painted last, down the row and its expanded part.
            Col::Edge => edge_x = (a, b),
            Col::Avatar => {
                let r = Rect::from_center_size(area.center(), Vec2::splat(AVATAR));
                let radius = CornerRadius::same(theme::RADIUS);
                match page.avatars.get(&row.key) {
                    // The player's Steam avatar, its corners rounded.
                    Some(texture) => {
                        let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
                        let picture = egui::epaint::RectShape::filled(r, radius, Color32::WHITE)
                            .with_texture(*texture, uv);
                        ui.painter().add(picture);
                    }
                    // Until Steam has it: the name's first letters.
                    None => {
                        ui.painter().rect_filled(r, radius, theme::PANEL_HOVER);
                        ui.painter().text(
                            r.center(),
                            egui::Align2::CENTER_CENTER,
                            &row.initials,
                            theme::text(theme::SIZE_SMALL),
                            theme::MUTED,
                        );
                    }
                }
                ui.painter().rect_stroke(
                    r,
                    radius,
                    Stroke::new(1.0, theme::LINE),
                    StrokeKind::Inside,
                );
            }
            Col::Who => {
                who_left = a;
                who(ui, row, area, out);
            }
            Col::Place => place(ui, row, area, out),
            Col::Graph => {
                if let Some(id) = row.steam_id {
                    let samples: Vec<(f64, f32)> = history.samples(id).collect();
                    graph(ui, area, &samples, now, row.unstable);
                }
            }
            Col::Ping => ping(ui, row, mode, area),
            Col::Jitter => small_figure(
                ui,
                area,
                (row.key, "jitter"),
                row.jitter_ms.map(|j| format!("{j:.0} ms")),
                row.jitter_ms.is_some_and(super::rows::jitter_high),
            ),
            Col::Lost => {
                small_figure(
                    ui,
                    area,
                    (row.key, "lost"),
                    row.loss_pct.map(|l| format!("{l:.0} %")),
                    row.loss_pct.is_some_and(super::rows::loss_high),
                );
                if row.loss_resent {
                    hint(
                        ui,
                        area,
                        (row.key, "lost-tip"),
                        "On the TCP fallback: the share of data sent again",
                    );
                }
            }
            Col::Path => {
                if let Some(p) = &row.path {
                    let mut c = cell(
                        ui,
                        area,
                        (row.key, "path"),
                        Layout::left_to_right(Align::Center),
                    );
                    parts::tooltip(parts::path_tag(&mut c, p.path, &p.text), &p.tip);
                }
            }
            Col::Menu => {
                if row.steam_id.is_some() {
                    let r =
                        Rect::from_center_size(area.center(), Vec2::splat(theme::CONTROL_HEIGHT));
                    let mut c = ui.new_child(
                        UiBuilder::new()
                            .scope_id(egui::Id::unique(("session-row-menu", row.key)))
                            .max_rect(r)
                            .layout(Layout::left_to_right(Align::Center)),
                    );
                    let button = parts::icon_button(&mut c, Icon::Dots, "Player actions");
                    parts::menu(&button, |ui| player_menu(ui, row, listed, out));
                }
            }
        }
    }
    let mut y = top + content;
    for (i, line) in row.lines.iter().enumerate() {
        y += LINE_GAP;
        let ink = if line.bad { theme::BAD } else { theme::WARN };
        let mid = y + LINE_H / 2.0;
        let icon = Rect::from_center_size(Pos2::new(who_left + 7.0, mid), Vec2::splat(14.0));
        icons::paint(ui.painter(), icon, Icon::Alert, ink);
        let x = who_left + 14.0 + 6.0;
        let galley = cut(
            ui,
            &line.text,
            theme::text(12.5),
            ink,
            rect.right() - PAD_RIGHT - x,
        );
        let elided = galley.elided;
        let r = paint_left(ui, galley, x, mid);
        if elided {
            let salt = if i == 0 { "line0" } else { "line" };
            let response = ui.interact(r, ui.scope_id().with((row.key, salt, i)), Sense::hover());
            parts::tooltip(response, &line.text);
        }
        y += LINE_H;
    }

    // The expanded part, sliding open and shut.
    let mut state = egui::collapsing_header::CollapsingState::load_with_default_open(
        ui.ctx(),
        expand_id(row.key),
        false,
    );
    state.set_open(open);
    let person = row.steam_id.and_then(|id| page.people.get(id));
    let right = rect.right() - PAD_RIGHT;
    let shown = state.show_body_unindented(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        expand::show(ui, row, person, who_left, right, fill)
    });
    if let Some(action) = shown.and_then(|s| s.inner) {
        out.push(action);
    }

    // Under everything: the side's colour down the left edge, and the line
    // that ends the row.
    let bottom = ui.cursor().top().max(rect.bottom());
    let edge = Rect::from_min_max(
        Pos2::new(edge_x.0, rect.top()),
        Pos2::new(edge_x.1, bottom - 1.0),
    );
    let ink = row
        .character
        .as_ref()
        .map_or(theme::LINE, |c| c.side.color());
    let radius = CornerRadius {
        nw: 0,
        ne: 2,
        sw: 0,
        se: 2,
    };
    ui.painter().rect_filled(edge, radius, ink);
    ui.painter().line_segment(
        [
            Pos2::new(rect.left(), bottom),
            Pos2::new(rect.right(), bottom),
        ],
        Stroke::new(1.0, theme::LINE),
    );
}

// ---------------------------------------------------------------------------
// The waiting screen
// ---------------------------------------------------------------------------

/// The waiting mark, drawn for ds3sm (no game art): the app icon's drawing
/// (`assets/icon/ds3sm.svg`) without its tile, on a line: a flame with a
/// hollow core under two signal arcs that share the centre of the flame's
/// round foot. On an 84-unit square; each stroke with the colour it takes.
const MARK: [(&str, Color32); 3] = [
    ("M13.72 24.97a40 40 0 0 1 56.56 0", theme::LINE),
    ("M20.79 32.04a30 30 0 0 1 42.42 0", theme::MUTED),
    ("M27 70.75h30", theme::MUTED),
];
/// The mark's flame, filled: its outline, then the hollow inside it.
const MARK_FLAME: [&str; 2] = [
    "M42 29.5c2.375 9.5 11.875 11.875 11.875 23.75a11.875 11.875 0 0 1-23.75 0c0-4.75 2.375-7.125 4.75-9.5 0 4.75 2.375 7.125 4.75 7.125 2.375-7.125-2.375-11.875 2.375-21.375z",
    "M42 44.8125c1.1875 4.75 5.9375 5.9375 5.9375 11.875a5.9375 5.9375 0 0 1-11.875 0c0-2.375 1.1875-3.5625 2.375-4.75 0 2.375 1.1875 3.5625 2.375 3.5625 1.1875-3.5625-1.1875-5.9375 1.1875-10.6875z",
];
const MARK_GRID: f32 = 84.0;
/// The width of the mark's strokes on its grid.
const MARK_STROKE: f32 = 3.0;

fn mark_shapes() -> &'static [(Vec<Polyline>, Color32)] {
    static SHAPES: OnceLock<Vec<(Vec<Polyline>, Color32)>> = OnceLock::new();
    SHAPES.get_or_init(|| {
        MARK.iter()
            // The unit test parses every stroke; one that failed anyway is
            // drawn as nothing.
            .map(|(path, ink)| (icons::parse(path).unwrap_or_default(), *ink))
            .collect()
    })
}

fn mark(ui: &mut Ui, size: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    let scale = size / MARK_GRID;
    for (lines, ink) in mark_shapes() {
        for line in lines {
            let points: Vec<Pos2> = line
                .points
                .iter()
                .map(|p| rect.min + p.to_vec2() * scale)
                .collect();
            ui.painter().add(egui::Shape::line(
                points,
                Stroke::new(MARK_STROKE * scale, *ink),
            ));
        }
    }
    let rings: Vec<Vec<Pos2>> = flame_rings()
        .iter()
        .map(|ring| {
            ring.iter()
                .map(|p| rect.min + p.to_vec2() * scale)
                .collect()
        })
        .collect();
    fill_even_odd(ui.painter(), &rings, theme::EMBER);
}

/// The outlines of the mark's flame on its grid, each a closed ring.
fn flame_rings() -> &'static [Vec<Pos2>] {
    static RINGS: OnceLock<Vec<Vec<Pos2>>> = OnceLock::new();
    RINGS.get_or_init(|| {
        MARK_FLAME
            .iter()
            .flat_map(|path| icons::parse(path).unwrap_or_default())
            .map(|line| line.points)
            .collect()
    })
}

/// Where a row at height `y` is inside the rings, as pairs of x: a point is
/// inside when a line to it from the left crosses the rings an odd number
/// of times, so a ring within a ring is a hole.
fn inside(rings: &[Vec<Pos2>], y: f32) -> Vec<(f32, f32)> {
    let mut xs: Vec<f32> = Vec::new();
    for ring in rings {
        for (k, a) in ring.iter().enumerate() {
            let b = ring[(k + 1) % ring.len()];
            // An edge counts at its upper end only, so a row through a
            // corner meets it once.
            if (a.y <= y) != (b.y <= y) {
                xs.push(a.x + (y - a.y) / (b.y - a.y) * (b.x - a.x));
            }
        }
    }
    xs.sort_by(f32::total_cmp);
    xs.as_chunks::<2>().0.iter().map(|p| (p[0], p[1])).collect()
}

/// Fill what lies inside the rings. The painter fills convex shapes only,
/// and a flame is not one, so the area goes in rows one screen pixel high;
/// a thin line along each ring smooths the rows' ends.
fn fill_even_odd(painter: &egui::Painter, rings: &[Vec<Pos2>], ink: Color32) {
    let ys = rings.iter().flatten().map(|p| p.y);
    let (top, bottom) = ys.fold((f32::MAX, f32::MIN), |(lo, hi), y| (lo.min(y), hi.max(y)));
    if top >= bottom {
        return;
    }
    let step = 1.0 / painter.ctx().pixels_per_point().max(0.5);
    let mut mesh = egui::Mesh::default();
    let mut y = top;
    while y < bottom {
        for (x0, x1) in inside(rings, y + step / 2.0) {
            let row = Rect::from_min_max(Pos2::new(x0, y), Pos2::new(x1, y + step));
            mesh.add_colored_rect(row, ink);
        }
        y += step;
    }
    painter.add(egui::Shape::mesh(mesh));
    for ring in rings {
        painter.add(egui::Shape::closed_line(
            ring.clone(),
            Stroke::new(step.max(0.75), ink),
        ));
    }
}

/// What the page says when there is nobody to list, or when nothing is
/// monitored.
#[derive(Clone, Debug, PartialEq)]
pub struct Waiting {
    pub title: String,
    pub text: String,
    /// Something is wrong: an alert mark stands in for the waiting mark.
    pub trouble: bool,
    /// The monitor's own words about what went wrong, small, under the
    /// text.
    pub detail: Option<String>,
    /// The button that leads out of this state, and what it asks for.
    pub action: Option<(&'static str, Action)>,
}

/// The widest the text under a waiting screen's title runs.
const WAITING_WIDTH: f32 = 420.0;

/// Draw a waiting or stopped state in the middle of `ui`. Returns what its
/// button asks for when pressed.
pub fn waiting(ui: &mut Ui, w: &Waiting) -> Option<Action> {
    let mut asked = None;
    ui.vertical_centered(|ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        let extra = if w.action.is_some() { 30.0 } else { 0.0 };
        ui.add_space((ui.available_height() / 2.0 - 90.0 - extra).max(theme::GAP_L));
        if w.trouble {
            ui.add_space(20.0);
            icons::show(ui, Icon::Alert, 44.0, theme::WARN);
            ui.add_space(20.0);
        } else {
            mark(ui, 84.0);
        }
        ui.add_space(theme::GAP_M);
        ui.label(
            egui::RichText::new(&w.title)
                .font(theme::strong(16.0))
                .color(theme::TEXT),
        );
        ui.add_space(theme::GAP_XS);
        let width = WAITING_WIDTH.min((ui.available_width() - 2.0 * theme::GAP_L).max(0.0));
        let wrapped = |ui: &mut Ui, text: egui::RichText| {
            ui.scope(|ui| {
                ui.set_max_width(width);
                ui.add(egui::Label::new(text).wrap().halign(Align::Center));
            });
        };
        if !w.text.is_empty() {
            wrapped(ui, egui::RichText::new(&w.text).color(theme::MUTED));
        }
        if let Some(detail) = w.detail.as_deref().filter(|d| !d.is_empty()) {
            ui.add_space(theme::GAP_S);
            let text = egui::RichText::new(detail)
                .size(theme::SIZE_SMALL)
                .color(theme::MUTED);
            wrapped(ui, text);
        }
        if let Some((label, action)) = &w.action {
            ui.add_space(theme::GAP_L);
            if parts::button(ui, ButtonKind::Primary, None, label).clicked() {
                asked = Some(action.clone());
            }
        }
    });
    asked
}

// ---------------------------------------------------------------------------
// The page
// ---------------------------------------------------------------------------

/// Everything the Session page shows at one moment.
pub struct Page<'a> {
    /// Messages about the whole session, under the bar.
    pub strips: &'a [String],
    pub rows: &'a [RowView],
    /// How strongly a row that is fading in or out is drawn (0 to 1); a
    /// row not named here is drawn in full.
    pub fades: &'a HashMap<u64, f32>,
    /// The rows that have left the session and are only fading out: drawn,
    /// not used.
    pub gone: &'a HashSet<u64>,
    pub mode: RowMode,
    pub history: &'a PingHistory,
    /// The time on the history's clock, seconds.
    pub now: f64,
    /// Shown when there are no rows.
    pub waiting: Waiting,
    /// The keys of the rows that are expanded.
    pub open: &'a HashSet<u64>,
    /// The key of the row the Details panel is open for.
    pub selected: Option<u64>,
    /// The keys of the rows whose player is on ds3sm's block list.
    pub listed: &'a HashSet<u64>,
    /// The players' Steam avatars, by row key.
    pub avatars: &'a HashMap<u64, egui::TextureId>,
    /// Notes and tags, for the expanded rows.
    pub people: &'a People,
}

/// Draw the page into `ui` (the whole area between the bar and the
/// footer). Returns what the user asked for.
pub fn show(ui: &mut Ui, page: &Page<'_>) -> Vec<Action> {
    let mut out = Vec::new();
    ui.spacing_mut().item_spacing.y = 0.0;
    let line_under = |ui: &mut Ui| {
        let below = ui.cursor().left_top();
        ui.painter().line_segment(
            [below, Pos2::new(ui.max_rect().right(), below.y)],
            Stroke::new(1.0, theme::LINE),
        );
    };
    for text in page.strips {
        parts::strip(ui, Tone::Warn, Icon::Alert, text, None);
        line_under(ui);
    }
    if page.rows.is_empty() {
        out.extend(waiting(ui, &page.waiting));
        return out;
    }
    head(ui, page.mode);
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for r in page.rows {
                let gone = page.gone.contains(&r.key);
                let Some(strength) = page.fades.get(&r.key).filter(|_| !gone).copied() else {
                    if gone {
                        // What a leaving row still shows is not for use.
                        let strength = page.fades.get(&r.key).copied().unwrap_or(0.0);
                        ui.scope_builder(UiBuilder::new().disabled(), |ui| {
                            ui.multiply_opacity(strength);
                            row(ui, page, r, &mut Vec::new());
                        });
                    } else {
                        row(ui, page, r, &mut out);
                    }
                    continue;
                };
                ui.scope(|ui| {
                    ui.multiply_opacity(strength);
                    row(ui, page, r, &mut out);
                });
            }
        });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_columns_fill_the_row_and_keep_their_fixed_widths() {
        for mode in [RowMode::Simple, RowMode::Graph, RowMode::Detailed] {
            let s = spans(mode, 0.0, 900.0);
            assert_eq!(
                s.first().map(|c| (c.0, c.1, c.2)),
                Some((Col::Edge, 0.0, EDGE))
            );
            let last = s.last().expect("columns");
            assert_eq!(last.0, Col::Menu);
            assert!((last.2 - (900.0 - PAD_RIGHT)).abs() < 0.01, "{mode:?}");
            for pair in s.windows(2) {
                assert!((pair[1].1 - pair[0].2 - GAP).abs() < 0.01);
            }
            let width = |col| {
                s.iter()
                    .find(|c| c.0 == col)
                    .map(|c| c.2 - c.1)
                    .expect("the column")
            };
            assert!((width(Col::Ping) - PING_W).abs() < 0.01);
            assert!((width(Col::Path) - PATH_W).abs() < 0.01);
            // The name gets more of the spare width than the place.
            assert!(width(Col::Who) > width(Col::Place));
        }
        // Too narrow: the shares shrink to nothing, never below.
        assert!(
            spans(RowMode::Detailed, 0.0, 100.0)
                .iter()
                .all(|c| c.2 >= c.1)
        );
    }

    #[test]
    fn badges_that_do_not_fit_make_room_for_the_count_of_the_rest() {
        let w = [100.0, 80.0, 60.0];
        // All fit: 100 + 4 + 80 + 4 + 60.
        assert_eq!(badges_shown(&w, 248.0, 30.0), 3);
        // Two would fit alone, but not with the "+1" chip beside them.
        assert_eq!(badges_shown(&w, 200.0, 30.0), 1);
        assert_eq!(badges_shown(&w, 220.0, 30.0), 2);
        assert_eq!(badges_shown(&w, 50.0, 30.0), 0);
        assert_eq!(badges_shown(&[], 0.0, 30.0), 0);
    }

    #[test]
    fn the_waiting_mark_parses_and_stays_on_its_square() {
        for path in MARK.iter().map(|(path, _)| *path).chain(MARK_FLAME) {
            let lines = icons::parse(path).unwrap_or_else(|e| panic!("{path}: {e}"));
            assert!(!lines.is_empty());
            for p in lines.iter().flat_map(|l| &l.points) {
                assert!((0.0..=MARK_GRID).contains(&p.x) && (0.0..=MARK_GRID).contains(&p.y));
            }
        }
    }

    #[test]
    fn the_flame_is_filled_around_its_hollow() {
        let rings = flame_rings();
        assert_eq!(rings.len(), 2);
        // Above the hollow the flame is one piece; through it, two walls
        // with the gap between them; below the flame, nothing.
        assert_eq!(inside(rings, 40.0).len(), 1);
        let walls = inside(rings, 56.0);
        assert_eq!(walls.len(), 2);
        assert!(walls[0].1 < 42.0 && walls[1].0 > 42.0);
        assert!((walls[0].0 - 30.4).abs() < 0.5 && (walls[1].1 - 53.6).abs() < 0.5);
        assert!(inside(rings, 66.0).is_empty());
        assert!(inside(rings, 20.0).is_empty());
    }
}
