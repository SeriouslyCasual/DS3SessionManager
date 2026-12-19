//! The window's frame: the top bar (the title bar and the tabs in one), the
//! footer, the resize edges, and what a page shows when it has nothing to
//! list ([`empty`]: no player history, no players yet).
//!
//! # The top bar
//!
//! The window has no Windows title bar of its own (unless the fallback is
//! switched on, see `config::WindowSettings::native_title_bar`): the bar
//! drawn here is the title bar. Its empty parts drag the window, a
//! double-click maximises it, and the three buttons at the right minimise,
//! maximise and close. Dragging is handed to Windows
//! (`ViewportCommand::StartDrag`), so snapping to screen edges works as
//! for any window.
//!
//! From the left: the app's name, a mark for the build kind, the session's
//! status, the Leave button (`actions` feature, `actions.rs`), then the
//! tabs, the gear (Settings) and the window buttons. When the window is
//! narrow the bar gives up the status first, then the Leave button's label,
//! then the name ([`plan`]); the tabs and the button itself always stay.

use super::icons::{self, Icon};
use super::parts;
use super::theme;
use eframe::egui::{
    self, Color32, CornerRadius, CursorIcon, Pos2, Rect, ResizeDirection, Response, Role, Sense,
    Stroke, StrokeKind, Ui, Vec2, ViewportCommand, WidgetInfo,
};

/// Height of the top bar.
pub const BAR_HEIGHT: f32 = 40.0;
/// Height of the footer.
pub const FOOTER_HEIGHT: f32 = 30.0;
/// How close to the window's edge the pointer resizes it.
const EDGE: f32 = 6.0;
/// How far from a corner along an edge the pointer resizes both ways.
const CORNER: f32 = 14.0;
/// Width of a window button (minimise, maximise, close).
const WINDOW_BUTTON: f32 = 42.0;
/// Width of the gear.
const GEAR: f32 = 36.0;
/// Space left and right of a tab's label.
const TAB_PAD: f32 = 11.0;
/// The status is dropped when less than this is left for it.
const STATUS_MIN: f32 = 90.0;

/// A page of the window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Session,
    Players,
    Blocks,
    Connection,
    /// Behind the gear, not among the text tabs.
    Settings,
}

impl Tab {
    pub const fn label(self) -> &'static str {
        match self {
            Tab::Session => "Session",
            Tab::Players => "Players",
            Tab::Blocks => "Blocks",
            Tab::Connection => "Connection",
            Tab::Settings => "Settings",
        }
    }
}

/// The session's status at the left of the bar: an optional leading word in
/// the main text colour ("Host"), then the rest, muted ("4 players").
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub strong: Option<String>,
    pub rest: String,
}

/// What the bar shows this frame.
pub struct Bar<'a> {
    /// The text tabs, left to right.
    pub tabs: &'a [Tab],
    pub status: &'a Status,
    /// A mark beside the name for a build that is not the ordinary one
    /// ("read-only", "network only").
    pub mark: Option<&'a str>,
    /// The bar is the window's title bar (no Windows title bar above it).
    pub custom: bool,
    pub maximised: bool,
    /// The pointer is on a resize edge: the bar must not start a drag.
    pub on_edge: bool,
    /// A count shown after the Blocks tab's name (0: none): temporary
    /// blocks still on Steam.
    pub blocks_count: usize,
    /// The Leave button left of the tabs (`actions` feature; `None`: not
    /// shown).
    #[cfg(feature = "actions")]
    pub leave: Option<super::actions::BarLeave>,
}

/// What was pressed on the bar that the window carries out itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BarOut {
    /// The Leave button (`actions` feature).
    #[cfg(feature = "actions")]
    pub leave: bool,
}

/// What of the bar's left part fits.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Plan {
    pub brand: bool,
    pub mark: bool,
    /// Width for the status; 0 = not shown.
    pub status: f32,
    /// The button beside the tabs shows its icon only.
    pub compact: bool,
}

/// Decide what fits in `space` points left of the tabs. `button` is the
/// width of the button that stands right of the status, with its label and
/// as an icon only (`None`: no button). The status goes first, then the
/// button's label, then the name, then the mark; the button itself always
/// stays.
pub fn plan(space: f32, brand: f32, mark: f32, button: Option<(f32, f32)>) -> Plan {
    let (full, icon) = button.map_or((0.0, 0.0), |(f, i)| (f + theme::GAP_S, i + theme::GAP_S));
    let base = Plan {
        brand: true,
        mark: mark > 0.0,
        status: 0.0,
        compact: false,
    };
    if space >= brand + mark + full + STATUS_MIN {
        Plan {
            status: space - brand - mark - full,
            ..base
        }
    } else if space >= brand + mark + full {
        base
    } else if button.is_none() {
        Plan {
            brand: false,
            mark: mark > 0.0 && space >= mark,
            ..base
        }
    } else {
        // With the button as an icon the name often fits again; the mark
        // matters more and is placed first.
        let mark_fits = mark > 0.0 && space >= mark + icon;
        let taken = icon + if mark_fits { mark } else { 0.0 };
        Plan {
            brand: space >= brand + taken,
            mark: mark_fits,
            compact: true,
            ..base
        }
    }
}

/// Draw the top bar into the whole of `ui` and act on it: a tab click
/// changes `tab`; the window buttons and drags go to the window. What the
/// window carries out itself is returned.
pub fn bar(ui: &mut Ui, bar: &Bar, tab: &mut Tab) -> BarOut {
    #[cfg_attr(not(feature = "actions"), allow(unused_mut))]
    let mut out = BarOut::default();
    let rect = ui.max_rect();
    let id = ui.scope_id().with("bar");
    // The bar itself, under everything drawn on it, drags the window. It
    // senses clicks (the double-click) and drags but takes no keyboard
    // focus: there is nothing to do on it with the keyboard.
    let drag = ui.interact(rect, id, Sense::CLICK | Sense::DRAG);
    if bar.custom && !bar.on_edge {
        if drag.double_clicked() {
            ui.ctx()
                .send_viewport_cmd(ViewportCommand::Maximized(!bar.maximised));
        } else if drag.drag_started_by(egui::PointerButton::Primary) {
            ui.ctx().send_viewport_cmd(ViewportCommand::StartDrag);
        }
    }
    let painter = ui.painter().clone();
    painter.line_segment(
        [rect.left_bottom(), rect.right_bottom()],
        Stroke::new(1.0, theme::LINE),
    );

    // From the right: window buttons, gear, tabs. Their places are taken
    // here, right to left; they are registered with egui further down,
    // left to right, because that order is the order of the Tab key: tabs,
    // gear, minimise, maximise, close.
    let mut right = rect.right();
    let mut slot = |width: f32| {
        right -= width;
        Rect::from_min_size(
            Pos2::new(right, rect.top()),
            Vec2::new(width, rect.height()),
        )
    };
    // Close, maximise, minimise.
    let window_slots = bar.custom.then(|| {
        let slots = [
            slot(WINDOW_BUTTON),
            slot(WINDOW_BUTTON),
            slot(WINDOW_BUTTON),
        ];
        slot(theme::GAP_XS + 2.0);
        slots
    });
    let gear = slot(GEAR);
    let font = theme::text(theme::SIZE_BODY);
    let labels: Vec<_> = bar
        .tabs
        .iter()
        .map(|t| {
            let mut job = egui::text::LayoutJob::default();
            let plain = egui::TextFormat::simple(font.clone(), Color32::PLACEHOLDER);
            job.append(t.label(), 0.0, plain);
            if *t == Tab::Blocks && bar.blocks_count > 0 {
                let count =
                    egui::TextFormat::simple(theme::number(theme::SIZE_SMALL + 1.0), theme::WARN);
                job.append(&bar.blocks_count.to_string(), 5.0, count);
            }
            painter.layout_job(job)
        })
        .collect();
    let mut tab_rects = Vec::with_capacity(labels.len());
    for g in labels.iter().rev() {
        tab_rects.push(slot(g.size().x + 2.0 * TAB_PAD));
    }
    tab_rects.reverse();
    let tabs_left = right;

    // From the left: name, mark, status.
    let pad = 14.0;
    let brand = painter.layout_no_wrap(
        "ds3sm".to_owned(),
        theme::title(theme::SIZE_BODY),
        theme::EMBER,
    );
    let mark = bar
        .mark
        .map(|m| painter.layout_no_wrap(m.to_owned(), theme::text(11.0), theme::WARN));
    let brand_w = brand.size().x + theme::GAP_S;
    let mark_w = mark
        .as_ref()
        .map_or(0.0, |g| g.size().x + 10.0 + theme::GAP_S);
    let space = tabs_left - theme::GAP_L - (rect.left() + pad);
    #[cfg(feature = "actions")]
    let button = bar
        .leave
        .as_ref()
        .map(|l| super::actions::bar_widths(ui, l));
    #[cfg(not(feature = "actions"))]
    let button = None;
    let plan = plan(space, brand_w, mark_w, button);
    let mut x = rect.left() + pad;
    let mid = rect.center().y;
    if plan.brand {
        painter.galley(
            Pos2::new(x, mid - brand.size().y / 2.0),
            brand,
            theme::EMBER,
        );
        x += brand_w;
    }
    if let (true, Some(g)) = (plan.mark, mark) {
        let r = Rect::from_min_size(Pos2::new(x, mid - 9.0), Vec2::new(g.size().x + 10.0, 18.0));
        painter.rect_stroke(
            r,
            CornerRadius::same(3),
            Stroke::new(1.0, theme::WARN),
            StrokeKind::Inside,
        );
        painter.galley(
            Pos2::new(r.left() + 5.0, mid - g.size().y / 2.0),
            g,
            theme::WARN,
        );
        x += mark_w;
    }
    if plan.status > 0.0 {
        let mut job = egui::text::LayoutJob::default();
        let format = |color| egui::TextFormat {
            font_id: font.clone(),
            color,
            ..Default::default()
        };
        if let Some(strong) = &bar.status.strong {
            job.append(strong, 0.0, format(theme::TEXT));
            if !bar.status.rest.is_empty() {
                job.append(" · ", 0.0, format(theme::MUTED));
            }
        }
        job.append(&bar.status.rest, 0.0, format(theme::MUTED));
        job.wrap = egui::text::TextWrapping::truncate_at_width(plan.status);
        let g = ui.fonts_mut(|f| f.layout_job(job));
        painter.galley(Pos2::new(x, mid - g.size().y / 2.0), g, theme::MUTED);
    }

    for ((t, r), g) in bar.tabs.iter().zip(tab_rects).zip(labels) {
        let on = *tab == *t;
        let response = ui.interact(r, id.with(t.label()), Sense::click());
        response.widget_info(|| WidgetInfo::selected(Role::Tab, true, on, t.label()));
        parts::keep_in_view(&response);
        let ink = if on || response.hovered() || response.has_focus() {
            theme::TEXT
        } else {
            theme::MUTED
        };
        painter.galley(
            Pos2::new(r.left() + TAB_PAD, mid - g.size().y / 2.0),
            g,
            ink,
        );
        if on {
            // The mark of the open page sits on the bar's bottom line.
            let y = rect.bottom() - 0.5;
            painter.line_segment(
                [Pos2::new(r.left(), y), Pos2::new(r.right(), y)],
                Stroke::new(2.0, theme::TEXT),
            );
        }
        if response.has_focus() {
            painter.rect_stroke(
                r.shrink2(Vec2::new(2.0, 6.0)),
                CornerRadius::same(theme::RADIUS),
                theme::FOCUS,
                StrokeKind::Inside,
            );
        }
        if response.clicked() {
            *tab = *t;
        }
    }

    // The Leave button, just left of the tabs; after them in the Tab
    // key's order.
    #[cfg(feature = "actions")]
    if let (Some(leave), Some((full, icon))) = (&bar.leave, button) {
        let width = if plan.compact { icon } else { full };
        let slot = Rect::from_min_max(
            Pos2::new(tabs_left - theme::GAP_S - width, rect.top()),
            Pos2::new(tabs_left - theme::GAP_S, rect.bottom()),
        );
        out.leave = super::actions::bar_button(ui, slot, leave, plan.compact);
    }

    let on = *tab == Tab::Settings;
    let response = ui.interact(gear, id.with("gear"), Sense::click());
    response.widget_info(|| WidgetInfo::selected(Role::Tab, true, on, "Settings"));
    parts::keep_in_view(&response);
    let ink = if on || response.hovered() || response.has_focus() {
        theme::TEXT
    } else {
        theme::MUTED
    };
    icons::paint(
        &painter,
        Rect::from_center_size(gear.center(), Vec2::splat(16.0)),
        Icon::Gear,
        ink,
    );
    if response.has_focus() {
        painter.rect_stroke(
            gear.shrink2(Vec2::new(4.0, 6.0)),
            CornerRadius::same(theme::RADIUS),
            theme::FOCUS,
            StrokeKind::Inside,
        );
    }
    if parts::tooltip(response, "Settings").clicked() {
        *tab = Tab::Settings;
    }

    if let Some([close, max, min]) = window_slots {
        if window_button(ui, min, id.with("min"), Icon::Minimise, "Minimise", false).clicked() {
            ui.ctx().send_viewport_cmd(ViewportCommand::Minimized(true));
        }
        let (icon, label) = if bar.maximised {
            (Icon::Restore, "Restore")
        } else {
            (Icon::Maximise, "Maximise")
        };
        if window_button(ui, max, id.with("max"), icon, label, false).clicked() {
            ui.ctx()
                .send_viewport_cmd(ViewportCommand::Maximized(!bar.maximised));
        }
        if window_button(ui, close, id.with("close"), Icon::Close, "Close", true).clicked() {
            ui.ctx().send_viewport_cmd(ViewportCommand::Close);
        }
    }
    out
}

/// One of the three window buttons, filling `rect`.
fn window_button(
    ui: &Ui,
    rect: Rect,
    id: egui::Id,
    icon: Icon,
    label: &str,
    close: bool,
) -> Response {
    let response = ui.interact(rect, id, Sense::click());
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, label));
    let over = response.hovered() || response.has_focus();
    let (fill, ink) = match (over, close) {
        // Close turns red under the pointer, as on every Windows window.
        (true, true) => (theme::BAD, theme::BAR),
        (true, false) => (theme::PANEL_HOVER, theme::TEXT),
        (false, _) => (Color32::TRANSPARENT, theme::MUTED),
    };
    let fill = if response.is_pointer_button_down_on() {
        fill.gamma_multiply(0.8)
    } else {
        fill
    };
    ui.painter().rect_filled(rect, 0, fill);
    icons::paint(
        ui.painter(),
        Rect::from_center_size(rect.center(), Vec2::splat(16.0)),
        icon,
        ink,
    );
    // The same ring as the tabs'.
    if response.has_focus() {
        ui.painter().rect_stroke(
            rect.shrink2(Vec2::new(2.0, 6.0)),
            CornerRadius::same(theme::RADIUS),
            theme::FOCUS,
            StrokeKind::Inside,
        );
    }
    response
}

/// One fact in the footer: a muted label and its value ("Router", "1 ms").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FootItem {
    pub label: String,
    pub value: String,
    /// The value is drawn as a warning.
    pub warn: bool,
}

/// Draw the footer into `ui`: `items` from the left (cut off where the
/// width ends), and whatever `right` adds, from the right edge inwards.
pub fn footer(ui: &mut Ui, items: &[FootItem], right: impl FnOnce(&mut Ui)) {
    let rect = ui.max_rect();
    ui.painter().line_segment(
        [rect.left_top(), rect.right_top()],
        Stroke::new(1.0, theme::LINE),
    );
    ui.horizontal_centered(|ui| {
        ui.add_space(14.0);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add_space(14.0);
            right(ui);
            // What is left of the width goes to the items.
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.set_clip_rect(ui.max_rect().intersect(ui.clip_rect()));
                // Whole items only: the last ones drop first, none is cut.
                let font = theme::text(theme::SIZE_SMALL);
                let widths: Vec<f32> = items
                    .iter()
                    .map(|item| {
                        let label = ui
                            .painter()
                            .layout_no_wrap(item.label.clone(), font.clone(), theme::MUTED)
                            .size()
                            .x;
                        label + FOOT_INNER + parts::number_width(ui, &item.value, &font)
                    })
                    .collect();
                let fit = items_that_fit(&widths, ui.available_width());
                for item in &items[..fit] {
                    ui.spacing_mut().item_spacing.x = FOOT_INNER;
                    ui.label(
                        egui::RichText::new(&item.label)
                            .size(theme::SIZE_SMALL)
                            .color(theme::MUTED),
                    );
                    let ink = if item.warn { theme::WARN } else { theme::TEXT };
                    parts::number(ui, &item.value, theme::text(theme::SIZE_SMALL), ink);
                    ui.add_space(FOOT_GAP - FOOT_INNER);
                }
            });
        });
    });
}

/// The space between a footer item's label and value, and between items.
const FOOT_INNER: f32 = 5.0;
const FOOT_GAP: f32 = 18.0;

/// How many of the footer's items, `widths` wide, fit whole in `room`,
/// from the first.
fn items_that_fit(widths: &[f32], room: f32) -> usize {
    let mut used = 0.0;
    for (i, w) in widths.iter().enumerate() {
        used += w + if i > 0 { FOOT_GAP } else { 0.0 };
        if used > room {
            return i;
        }
    }
    widths.len()
}

/// A page with nothing to show: an icon, a title and one line, in the
/// middle.
pub fn empty(ui: &mut Ui, icon: Icon, title: &str, text: &str) {
    ui.vertical_centered(|ui| {
        ui.add_space((ui.available_height() / 2.0 - 60.0).max(theme::GAP_L));
        icons::show(ui, icon, 40.0, theme::LINE);
        ui.add_space(theme::GAP_S);
        ui.label(egui::RichText::new(title).font(theme::strong(theme::SIZE_HEADING - 2.0)));
        ui.label(egui::RichText::new(text).color(theme::MUTED));
    });
}

// ---------------------------------------------------------------------------
// Resize edges
// ---------------------------------------------------------------------------

/// Which way the window resizes when the pointer at `p` presses: `None`
/// away from the edges of `window`.
pub fn edge_at(window: Rect, p: Pos2) -> Option<ResizeDirection> {
    if !window.contains(p) {
        return None;
    }
    let (l, r) = (p.x - window.left(), window.right() - p.x);
    let (t, b) = (p.y - window.top(), window.bottom() - p.y);
    if l.min(r).min(t).min(b) > EDGE {
        return None;
    }
    // Near a corner, an edge resizes both ways.
    let (west, east) = (l <= CORNER, r <= CORNER);
    let (north, south) = (t <= CORNER, b <= CORNER);
    Some(match (north, south, west, east) {
        (true, _, true, _) => ResizeDirection::NorthWest,
        (true, _, _, true) => ResizeDirection::NorthEast,
        (_, true, true, _) => ResizeDirection::SouthWest,
        (_, true, _, true) => ResizeDirection::SouthEast,
        _ if t <= EDGE => ResizeDirection::North,
        _ if b <= EDGE => ResizeDirection::South,
        _ if l <= EDGE => ResizeDirection::West,
        _ => ResizeDirection::East,
    })
}

/// Show the resize pointer for `edge` and start the resize on a press.
/// Called last in a frame, so its pointer wins over a part's underneath.
pub fn resize(ctx: &egui::Context, edge: Option<ResizeDirection>) {
    let Some(edge) = edge else { return };
    ctx.set_cursor_icon(match edge {
        ResizeDirection::North | ResizeDirection::South => CursorIcon::ResizeVertical,
        ResizeDirection::East | ResizeDirection::West => CursorIcon::ResizeHorizontal,
        ResizeDirection::NorthWest | ResizeDirection::SouthEast => CursorIcon::ResizeNwSe,
        ResizeDirection::NorthEast | ResizeDirection::SouthWest => CursorIcon::ResizeNeSw,
    });
    if ctx.input(|i| i.pointer.primary_pressed()) {
        ctx.send_viewport_cmd(ViewportCommand::BeginResize(edge));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bar_gives_up_status_then_name_then_mark() {
        let plain = |brand, mark, status| Plan {
            brand,
            mark,
            status,
            compact: false,
        };
        // Wide: everything, the status takes the rest.
        assert_eq!(plan(400.0, 60.0, 70.0, None), plain(true, true, 270.0));
        // Not enough for a useful status.
        assert_eq!(plan(200.0, 60.0, 70.0, None), plain(true, true, 0.0));
        // Not enough for name and mark: the mark stays.
        assert_eq!(plan(100.0, 60.0, 70.0, None), plain(false, true, 0.0));
        assert_eq!(plan(50.0, 60.0, 70.0, None), plain(false, false, 0.0));
        // No mark to show.
        assert!(!plan(400.0, 60.0, 0.0, None).mark);
    }

    #[test]
    fn the_button_beside_the_tabs_shrinks_to_its_icon_and_never_goes() {
        // A button 92 points wide with its label, 28 as an icon; each
        // takes a gap of GAP_S beside it.
        let button = Some((92.0, 28.0));
        let (full, icon) = (92.0 + theme::GAP_S, 28.0 + theme::GAP_S);
        let at = |space| plan(space, 60.0, 0.0, button);
        // Wide: the status takes what the name and the button leave.
        let wide = at(400.0);
        assert!(wide.brand && !wide.compact);
        assert_eq!(wide.status, 400.0 - 60.0 - full);
        // The status goes first.
        let p = at(60.0 + full + STATUS_MIN - 1.0);
        assert!(p.brand && !p.compact && p.status == 0.0);
        // Then the label: the name stays beside the icon.
        let p = at(60.0 + full - 1.0);
        assert!(p.brand && p.compact);
        // Then the name: the icon stays, however little room is left.
        let p = at(60.0 + icon - 1.0);
        assert!(!p.brand && p.compact);
        assert!(at(0.0).compact);
        // With a mark: it goes after the label, when even the icon and it
        // don't fit.
        let p = plan(70.0 + full - 1.0, 60.0, 70.0, button);
        assert!(p.compact && p.mark);
        let p = plan(70.0 + icon - 1.0, 60.0, 70.0, button);
        assert!(p.compact && !p.mark);
        // No button: never compact.
        assert!(!plan(0.0, 60.0, 70.0, None).compact);
    }

    #[test]
    fn edges_and_corners_resize() {
        let w = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0));
        let at = |x, y| edge_at(w, Pos2::new(x, y));
        assert_eq!(at(400.0, 300.0), None);
        assert_eq!(at(400.0, 2.0), Some(ResizeDirection::North));
        assert_eq!(at(400.0, 598.0), Some(ResizeDirection::South));
        assert_eq!(at(2.0, 300.0), Some(ResizeDirection::West));
        assert_eq!(at(798.0, 300.0), Some(ResizeDirection::East));
        assert_eq!(at(2.0, 2.0), Some(ResizeDirection::NorthWest));
        // Along the top edge but near the right corner.
        assert_eq!(at(790.0, 3.0), Some(ResizeDirection::NorthEast));
        assert_eq!(at(3.0, 590.0), Some(ResizeDirection::SouthWest));
        assert_eq!(at(797.0, 597.0), Some(ResizeDirection::SouthEast));
        // Just inside the edge zone's limit, and outside the window.
        assert_eq!(at(400.0, 7.0), None);
        assert_eq!(at(-1.0, 300.0), None);
    }

    #[test]
    fn the_footer_drops_whole_items_from_the_right() {
        let widths = [150.0, 60.0, 110.0];
        assert_eq!(items_that_fit(&widths, 1000.0), 3);
        // Exactly the three with their gaps.
        assert_eq!(items_that_fit(&widths, 320.0 + 2.0 * FOOT_GAP), 3);
        // A little less: the last goes whole, never cut.
        assert_eq!(items_that_fit(&widths, 320.0 + 2.0 * FOOT_GAP - 1.0), 2);
        assert_eq!(items_that_fit(&widths, 150.0 + FOOT_GAP + 60.0 - 1.0), 1);
        assert_eq!(items_that_fit(&widths, 100.0), 0);
        assert_eq!(items_that_fit(&[], 10.0), 0);
    }
}
