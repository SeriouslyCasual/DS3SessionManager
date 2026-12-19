//! The window's building blocks: button, switch, chip, path tag, number,
//! card. Pages are put together from these and never draw a control of
//! their own, so every control looks and behaves the same everywhere.
//!
//! Each part follows the same rules:
//! - colours, sizes and spacing come from `theme.rs`;
//! - it answers the press at once (the pressed look is drawn on
//!   pointer-down, not on release);
//! - it can be reached and used with the keyboard, and shows the focus
//!   ring ([`theme::FOCUS`]) when it has keyboard focus;
//! - it tells assistive technology what it is (`widget_info`).
//!
//! The parts: button, icon button, key button, link, switch, chip, path
//! tag, number, card, section item, field, menu, dropdown, tooltip, strip,
//! toast, table, slider.

use super::icons::{self, Icon};
use super::theme;
use eframe::egui::{
    self, Color32, CornerRadius, Pos2, Rect, Response, Role, Sense, Stroke, StrokeKind, Ui, Vec2,
    WidgetInfo,
};

/// Side of the square an icon takes inside a control.
const ICON: f32 = 16.0;

/// Draw the focus ring around `rect` if `response` has keyboard focus.
pub(super) fn focus_ring(ui: &Ui, response: &Response, rect: Rect, radius: CornerRadius) {
    if response.has_focus() {
        ui.painter()
            .rect_stroke(rect.expand(2.0), radius, theme::FOCUS, StrokeKind::Outside);
    }
}

/// Scroll a part into view when it has just taken the keyboard focus, so
/// Tab never lands on something out of sight. Outside a scroll area this
/// does nothing. Called whether or not the part is drawn this frame: a
/// part out of sight is exactly the one that needs it.
pub(super) fn keep_in_view(response: &Response) {
    if response.gained_focus() {
        response.scroll_to_me(None);
    }
}

/// Show `text` as a tooltip while `response`'s part has keyboard focus
/// (egui shows tooltips on hover only). Not while the pointer is on it
/// (the hover tooltip is shown then) or while a menu is open.
fn focus_tooltip(response: &Response, text: &str) {
    if !response.has_focus() || response.hovered() || egui::Popup::is_any_open(&response.ctx) {
        return;
    }
    let mut tip = egui::Tooltip::for_widget(response);
    tip.popup = tip.popup.open(true);
    tip.show(|ui| {
        ui.set_max_width(ui.spacing().tooltip_width);
        ui.label(text);
    });
}

// ---------------------------------------------------------------------------
// Button
// ---------------------------------------------------------------------------

/// How much a button stands out. One primary button per view at most.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonKind {
    /// The view's main action: filled, light on dark.
    Primary,
    /// An ordinary action: outlined.
    Plain,
    /// A minor action: text only until hovered.
    Quiet,
    /// An action that removes or blocks something: outlined in red.
    Danger,
    /// An action waiting for its confirmation: outlined in the warning
    /// colour.
    Warn,
}

/// The width [`button`] takes for `label`, with or without an icon.
pub fn button_width(ui: &Ui, icon: bool, label: &str) -> f32 {
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        theme::strong(theme::SIZE_BODY),
        Color32::PLACEHOLDER,
    );
    let icon_w = if icon { ICON + theme::GAP_XS } else { 0.0 };
    galley.size().x + icon_w + 2.0 * theme::GAP_M
}

/// A button's fill, outline and ink for its kind and state.
fn button_look(kind: ButtonKind, enabled: bool, hovered: bool, pressed: bool) -> [Color32; 3] {
    let [fill, line, ink] = match kind {
        ButtonKind::Primary => {
            // Light on dark, as in the mockups: the one filled button.
            let fill = if pressed {
                theme::TEXT.gamma_multiply(0.8)
            } else if hovered {
                theme::TEXT.gamma_multiply(0.9)
            } else {
                theme::TEXT
            };
            // Switched off, it steps back to an outline's weight.
            if !enabled {
                [theme::LINE, Color32::TRANSPARENT, theme::MUTED]
            } else {
                [fill, Color32::TRANSPARENT, theme::BAR]
            }
        }
        ButtonKind::Plain | ButtonKind::Quiet | ButtonKind::Danger | ButtonKind::Warn => {
            let ink = match kind {
                ButtonKind::Danger => theme::BAD,
                ButtonKind::Warn => theme::WARN,
                _ => theme::TEXT,
            };
            let fill = if pressed {
                theme::LINE
            } else if hovered {
                theme::PANEL_HOVER
            } else if kind == ButtonKind::Quiet {
                Color32::TRANSPARENT
            } else {
                theme::PANEL
            };
            let line = match kind {
                ButtonKind::Quiet => Color32::TRANSPARENT,
                ButtonKind::Danger => theme::tint(theme::BAD, 0.5),
                ButtonKind::Warn => theme::tint(theme::WARN, 0.6),
                _ => theme::LINE,
            };
            [fill, line, ink]
        }
    };
    [fill, line, if enabled { ink } else { theme::MUTED }]
}

/// A button with a label and an optional icon before it.
pub fn button(ui: &mut Ui, kind: ButtonKind, icon: Option<Icon>, label: &str) -> Response {
    let font = theme::strong(theme::SIZE_BODY);
    // Laid out in white; the colour is chosen when drawing (it depends on
    // hover and press, known only after the space is taken).
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, Color32::PLACEHOLDER);
    let icon_w = if icon.is_some() {
        ICON + theme::GAP_XS
    } else {
        0.0
    };
    let size = Vec2::new(
        button_width(ui, icon.is_some(), label),
        theme::CONTROL_HEIGHT,
    );
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response.widget_info(|| WidgetInfo::labeled(Role::Button, ui.is_enabled(), label));
    keep_in_view(&response);
    if ui.is_rect_visible(rect) {
        let [fill, line, ink] = button_look(
            kind,
            ui.is_enabled(),
            response.hovered(),
            response.is_pointer_button_down_on(),
        );
        let radius = CornerRadius::same(theme::RADIUS);
        ui.painter().rect_filled(rect, radius, fill);
        ui.painter()
            .rect_stroke(rect, radius, Stroke::new(1.0, line), StrokeKind::Inside);
        let mut x = rect.left() + theme::GAP_M;
        if let Some(icon) = icon {
            let r = Rect::from_center_size(
                Pos2::new(x + ICON / 2.0, rect.center().y),
                Vec2::splat(ICON),
            );
            icons::paint(ui.painter(), r, icon, ink);
            x += icon_w;
        }
        let pos = Pos2::new(x, rect.center().y - galley.size().y / 2.0);
        ui.painter().galley(pos, galley, ink);
        focus_ring(ui, &response, rect, radius);
    }
    response
}

/// A key button (Settings, Hotkeys): `width` wide, showing a key in small
/// text, muted when it says there is none (`set` false), and outlined in the
/// warning colour while it waits for a key press (`waiting`). Text too long
/// for it ends in "…". `label` names it for assistive technology.
pub fn key_button(
    ui: &mut Ui,
    width: f32,
    text: &str,
    set: bool,
    waiting: bool,
    label: &str,
) -> Response {
    let size = Vec2::new(width, theme::CONTROL_HEIGHT);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response.widget_info(|| {
        WidgetInfo::labeled(Role::Button, ui.is_enabled(), format!("{label}: {text}"))
    });
    keep_in_view(&response);
    if ui.is_rect_visible(rect) {
        let kind = if waiting {
            ButtonKind::Warn
        } else {
            ButtonKind::Plain
        };
        let [fill, line, ink] = button_look(
            kind,
            ui.is_enabled(),
            response.hovered(),
            response.is_pointer_button_down_on(),
        );
        let ink = if set || waiting { ink } else { theme::MUTED };
        let radius = CornerRadius::same(theme::RADIUS);
        ui.painter().rect_filled(rect, radius, fill);
        ui.painter()
            .rect_stroke(rect, radius, Stroke::new(1.0, line), StrokeKind::Inside);
        let mut job = egui::text::LayoutJob::single_section(
            text.to_owned(),
            egui::TextFormat::simple(theme::text(theme::SIZE_SMALL), ink),
        );
        job.wrap = egui::text::TextWrapping::truncate_at_width(width - 2.0 * theme::GAP_S);
        let galley = ui.painter().layout_job(job);
        let pos = rect.center() - galley.size() / 2.0;
        ui.painter().galley(pos, galley, ink);
        focus_ring(ui, &response, rect, radius);
    }
    response
}

/// [`button`] with its label left out: a square of the control height with
/// the icon in the middle, in the kind's look. `label` is what it does, for
/// assistive technology (the caller gives the tooltip). Used by the Leave
/// button (`actions`).
#[cfg(feature = "actions")]
pub fn button_icon_only(ui: &mut Ui, kind: ButtonKind, icon: Icon, label: &str) -> Response {
    let (rect, response) =
        ui.allocate_exact_size(Vec2::splat(theme::CONTROL_HEIGHT), Sense::click());
    response.widget_info(|| WidgetInfo::labeled(Role::Button, ui.is_enabled(), label));
    keep_in_view(&response);
    if ui.is_rect_visible(rect) {
        let [fill, line, ink] = button_look(
            kind,
            ui.is_enabled(),
            response.hovered(),
            response.is_pointer_button_down_on(),
        );
        let radius = CornerRadius::same(theme::RADIUS);
        ui.painter().rect_filled(rect, radius, fill);
        ui.painter()
            .rect_stroke(rect, radius, Stroke::new(1.0, line), StrokeKind::Inside);
        let r = Rect::from_center_size(rect.center(), Vec2::splat(ICON));
        icons::paint(ui.painter(), r, icon, ink);
        focus_ring(ui, &response, rect, radius);
    }
    response
}

/// A square button showing only an icon. `label` is what it does, for
/// assistive technology and the tooltip (shown on hover and on keyboard
/// focus).
pub fn icon_button(ui: &mut Ui, icon: Icon, label: &str) -> Response {
    icon_button_sized(ui, icon, label, theme::CONTROL_HEIGHT, ICON)
}

/// [`icon_button`] `side` points square, its icon `icon_side` points.
pub fn icon_button_sized(
    ui: &mut Ui,
    icon: Icon,
    label: &str,
    side: f32,
    icon_side: f32,
) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(side), Sense::click());
    response.widget_info(|| WidgetInfo::labeled(Role::Button, ui.is_enabled(), label));
    keep_in_view(&response);
    if ui.is_rect_visible(rect) {
        let radius = CornerRadius::same(theme::RADIUS);
        let fill = if response.is_pointer_button_down_on() {
            theme::LINE
        } else if response.hovered() {
            theme::PANEL_HOVER
        } else {
            Color32::TRANSPARENT
        };
        ui.painter().rect_filled(rect, radius, fill);
        let ink = if response.hovered() || response.has_focus() {
            theme::TEXT
        } else {
            theme::MUTED
        };
        icons::paint(
            ui.painter(),
            Rect::from_center_size(rect.center(), Vec2::splat(icon_side)),
            icon,
            ink,
        );
        focus_ring(ui, &response, rect, radius);
    }
    tooltip(response, label)
}

// ---------------------------------------------------------------------------
// Switch
// ---------------------------------------------------------------------------

/// An on/off switch. `label` names the setting for assistive technology;
/// the visible label is the caller's (a settings row puts it on the left).
pub fn switch(ui: &mut Ui, on: &mut bool, label: &str) -> Response {
    let size = Vec2::new(36.0, 20.0);
    let (rect, mut response) = ui.allocate_exact_size(size, Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    response.widget_info(|| WidgetInfo::selected(Role::Switch, ui.is_enabled(), *on, label));
    keep_in_view(&response);
    if ui.is_rect_visible(rect) {
        // 0 = off, 1 = on, moving between them in about a tenth of a second.
        let t = ui.ctx().animate_bool_responsive(response.id, *on);
        let radius = CornerRadius::same(10);
        let track = lerp_color(theme::LINE, theme::EMBER, t);
        ui.painter().rect_filled(rect, radius, track);
        let knob_r = rect.height() / 2.0 - 3.0;
        let x = egui::lerp(
            (rect.left() + knob_r + 3.0)..=(rect.right() - knob_r - 3.0),
            t,
        );
        // Muted when off, dark on the ember track when on.
        let knob = lerp_color(theme::MUTED, theme::BAR, t);
        ui.painter()
            .circle_filled(Pos2::new(x, rect.center().y), knob_r, knob);
        focus_ring(ui, &response, rect, radius);
    }
    response
}

/// The colour `t` of the way from `a` to `b`.
fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let mix = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8;
    Color32::from_rgb(mix(a.r(), b.r()), mix(a.g(), b.g()), mix(a.b(), b.b()))
}

// ---------------------------------------------------------------------------
// Chip and path tag
// ---------------------------------------------------------------------------

/// What a chip says about its text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Tone {
    /// A plain fact ("met 3×", "note").
    Neutral,
    /// Worth a look ("VPN").
    Warn,
    /// Needs action ("blocked").
    Bad,
}

/// A small label in a rounded outline. Not clickable.
pub fn chip(ui: &mut Ui, tone: Tone, text: &str) -> Response {
    let (ink, line) = match tone {
        Tone::Neutral => (theme::MUTED, theme::LINE),
        Tone::Warn => (theme::WARN, theme::tint(theme::WARN, 0.45)),
        Tone::Bad => (theme::BAD, theme::tint(theme::BAD, 0.45)),
    };
    pill(ui, text, ink, line, None)
}

/// A chip that filters a list: pressed (`on`) it is drawn in ember.
/// Returns the click.
pub fn filter_chip(ui: &mut Ui, on: bool, text: &str) -> Response {
    let font = theme::text(theme::SIZE_SMALL);
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font, Color32::PLACEHOLDER);
    let size = Vec2::new(galley.size().x + 2.0 * theme::GAP_S + 2.0, 24.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response.widget_info(|| WidgetInfo::selected(Role::CheckBox, true, on, text));
    keep_in_view(&response);
    if ui.is_rect_visible(rect) {
        let radius = CornerRadius::same(12);
        let (ink, line, fill) = if on {
            (
                theme::EMBER,
                theme::tint(theme::EMBER, 0.7),
                Some(theme::tint(theme::EMBER, 0.14)),
            )
        } else if response.hovered() {
            (theme::TEXT, theme::MUTED, None)
        } else {
            (theme::MUTED, theme::LINE, None)
        };
        if let Some(fill) = fill {
            ui.painter().rect_filled(rect, radius, fill);
        }
        ui.painter()
            .rect_stroke(rect, radius, Stroke::new(1.0, line), StrokeKind::Inside);
        let pos = Pos2::new(
            rect.center().x - galley.size().x / 2.0,
            rect.center().y - galley.size().y / 2.0,
        );
        ui.painter().galley(pos, galley, ink);
        focus_ring(ui, &response, rect, radius);
    }
    response
}

/// A short muted remark that ends a wrapping row of tools ("312
/// players"): at the row's right end when it fits there, else whole on a
/// row of its own. Never broken in two.
pub fn row_end(ui: &mut Ui, text: &str) -> Response {
    let font = theme::text(theme::SIZE_SMALL + 1.0);
    let width = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font.clone(), theme::MUTED)
        .size()
        .x;
    let spare = ui.available_size_before_wrap().x - width - ui.spacing().item_spacing.x;
    if spare >= 0.0 {
        ui.add_space(spare);
    } else {
        ui.end_row();
    }
    ui.add(
        egui::Label::new(egui::RichText::new(text).font(font).color(theme::MUTED))
            .wrap_mode(egui::TextWrapMode::Extend),
    )
}

/// The way between this PC and a player's: direct, relayed or neither.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Path {
    /// Straight between the two PCs: blue, solid outline.
    Direct,
    /// Through a Steam relay: ember, dashed outline. The colour is never
    /// the only sign; the dashes and the word say it too.
    Relayed,
    /// Neither yet, or Steam's TCP fallback: muted, solid outline.
    Plain,
}

/// The path tag of a session row: "direct", or "relay" with its site.
pub fn path_tag(ui: &mut Ui, path: Path, text: &str) -> Response {
    match path {
        Path::Direct => pill(ui, text, theme::BLUE, theme::tint(theme::BLUE, 0.6), None),
        Path::Relayed => pill(
            ui,
            text,
            theme::EMBER,
            theme::tint(theme::EMBER, 0.7),
            Some(3.0),
        ),
        Path::Plain => pill(ui, text, theme::MUTED, theme::tint(theme::MUTED, 0.6), None),
    }
}

/// The shared shape of chips and tags: small text in a rounded outline,
/// dashed when `dash` gives the dash length.
fn pill(ui: &mut Ui, text: &str, ink: Color32, line: Color32, dash: Option<f32>) -> Response {
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), theme::text(theme::SIZE_SMALL), ink);
    let size = Vec2::new(galley.size().x + 2.0 * theme::GAP_S, 20.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
    response.widget_info(|| WidgetInfo::labeled(Role::Label, true, text));
    if ui.is_rect_visible(rect) {
        let radius = CornerRadius::same(theme::RADIUS);
        let stroke = Stroke::new(1.0, line);
        match dash {
            None => {
                ui.painter()
                    .rect_stroke(rect, radius, stroke, StrokeKind::Inside);
            }
            Some(len) => {
                // A dashed outline along the rectangle's edges (square
                // corners: at this size the dashes hide the difference).
                let r = rect.shrink(0.5);
                let corners = vec![
                    r.left_top(),
                    r.right_top(),
                    r.right_bottom(),
                    r.left_bottom(),
                    r.left_top(),
                ];
                ui.painter()
                    .extend(egui::Shape::dashed_line(&corners, stroke, len, len));
            }
        }
        let pos = Pos2::new(
            rect.left() + theme::GAP_S,
            rect.center().y - galley.size().y / 2.0,
        );
        ui.painter().galley(pos, galley, ink);
    }
    response
}

// ---------------------------------------------------------------------------
// Number
// ---------------------------------------------------------------------------

/// A number whose digits all take the same width, so values that change
/// (ping, jitter) don't shift what stands beside them, and columns of
/// numbers line up.
///
/// Barlow Condensed's digits have different widths and egui can't switch on
/// a font's equal-width digits, so each character is placed by hand: every
/// digit is centred in a cell as wide as the widest digit; other characters
/// (`.`, `%`, a unit) keep their own width.
pub fn number(ui: &mut Ui, text: &str, font: egui::FontId, color: Color32) -> Response {
    let (cell, widths): (f32, Vec<f32>) = ui.fonts_mut(|f| {
        let cell = ('0'..='9')
            .map(|d| f.glyph_width(&font, d))
            .fold(0.0, f32::max);
        let widths = text.chars().map(|c| f.glyph_width(&font, c)).collect();
        (cell, widths)
    });
    let advance = |c: char, w: f32| if c.is_ascii_digit() { cell } else { w };
    let width = number_width(ui, text, &font);
    let height = ui.fonts_mut(|f| f.row_height(&font));
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    response.widget_info(|| WidgetInfo::labeled(Role::Label, true, text));
    if ui.is_rect_visible(rect) {
        let mut x = rect.left();
        for (c, w) in text.chars().zip(&widths) {
            let adv = advance(c, *w);
            ui.painter().text(
                Pos2::new(x + (adv - w) / 2.0, rect.top()),
                egui::Align2::LEFT_TOP,
                c,
                font.clone(),
                color,
            );
            x += adv;
        }
    }
    response
}

/// How wide [`number`] draws `text`: wider than plain text, since every
/// digit takes the widest digit's room. Columns of such numbers size
/// themselves with this.
pub fn number_width(ui: &Ui, text: &str, font: &egui::FontId) -> f32 {
    ui.fonts_mut(|f| {
        let cell = ('0'..='9')
            .map(|d| f.glyph_width(font, d))
            .fold(0.0, f32::max);
        text.chars()
            .map(|c| {
                if c.is_ascii_digit() {
                    cell
                } else {
                    f.glyph_width(font, c)
                }
            })
            .sum()
    })
}

// ---------------------------------------------------------------------------
// Card
// ---------------------------------------------------------------------------

/// A raised surface holding related content.
pub fn card<R>(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui) -> R) -> R {
    egui::Frame::new()
        .fill(theme::PANEL)
        .stroke(Stroke::new(1.0, theme::LINE))
        .corner_radius(CornerRadius::same(theme::RADIUS_PANEL))
        .inner_margin(theme::GAP_L)
        .show(ui, add_contents)
        .inner
}

// ---------------------------------------------------------------------------
// Link
// ---------------------------------------------------------------------------

/// A text action inside a sentence, a toast or a strip: underlined, no box.
pub fn link(ui: &mut Ui, label: &str) -> Response {
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        theme::text(theme::SIZE_SMALL),
        Color32::PLACEHOLDER,
    );
    let (rect, response) = ui.allocate_exact_size(galley.size(), Sense::click());
    response.widget_info(|| WidgetInfo::labeled(Role::Link, ui.is_enabled(), label));
    keep_in_view(&response);
    if ui.is_rect_visible(rect) {
        let ink = if response.is_pointer_button_down_on() {
            theme::MUTED
        } else if response.hovered() {
            theme::WARN
        } else {
            theme::TEXT
        };
        ui.painter().galley(rect.min, galley, ink);
        let y = rect.bottom() - 1.0;
        ui.painter().line_segment(
            [Pos2::new(rect.left(), y), Pos2::new(rect.right(), y)],
            Stroke::new(1.0, ink),
        );
        focus_ring(ui, &response, rect, CornerRadius::same(2));
    }
    response
}

// ---------------------------------------------------------------------------
// Section item
// ---------------------------------------------------------------------------

/// One entry of a page's own list of sections (the categories of
/// Settings), as wide as the space it is given: the chosen one stands on a
/// raised surface.
pub fn section_item(ui: &mut Ui, chosen: bool, label: &str) -> Response {
    let size = Vec2::new(ui.available_width(), 30.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response.widget_info(|| WidgetInfo::selected(Role::Tab, ui.is_enabled(), chosen, label));
    keep_in_view(&response);
    if ui.is_rect_visible(rect) {
        let radius = CornerRadius::same(theme::RADIUS);
        let fill = if response.is_pointer_button_down_on() {
            theme::LINE
        } else if chosen {
            theme::PANEL
        } else if response.hovered() {
            theme::tint(theme::PANEL, 0.6)
        } else {
            Color32::TRANSPARENT
        };
        ui.painter().rect_filled(rect, radius, fill);
        let ink = if chosen || response.hovered() || response.has_focus() {
            theme::TEXT
        } else {
            theme::MUTED
        };
        let galley =
            ui.painter()
                .layout_no_wrap(label.to_owned(), theme::text(theme::SIZE_BODY), ink);
        let pos = Pos2::new(rect.left() + 10.0, rect.center().y - galley.size().y / 2.0);
        ui.painter().galley(pos, galley, ink);
        focus_ring(ui, &response, rect, radius);
    }
    response
}

// ---------------------------------------------------------------------------
// Field
// ---------------------------------------------------------------------------

/// A one-line text field `width` wide, with an optional icon before the
/// text. `hint` shows while the field is empty and names it for assistive
/// technology.
pub fn field(
    ui: &mut Ui,
    text: &mut String,
    hint: &str,
    icon: Option<Icon>,
    width: f32,
) -> Response {
    field_in(ui, icon, width, |child, inner| {
        child.add(text_edit(text, hint, inner.width()))
    })
}

/// The text edit inside a field.
fn text_edit<'t>(text: &'t mut String, hint: &str, width: f32) -> egui::TextEdit<'t> {
    egui::TextEdit::singleline(text)
        .hint_text(egui::RichText::new(hint.to_owned()).color(theme::MUTED))
        .frame(egui::Frame::NONE)
        .margin(egui::Margin::ZERO)
        .align(egui::Align2::LEFT_CENTER)
        .desired_width(width)
}

/// The most height a field's list of choices takes before it scrolls.
const CHOICES_H: f32 = 220.0;

/// A [`field`] with a list of choices under it while it has the keyboard:
/// `choices` gives them for the text typed so far, each as (the text it
/// stands for, what the list shows). The first is marked; the Up and Down
/// keys move the mark, Enter or a click takes the marked one, Escape
/// closes the list (the field keeps the keyboard). While the field has the
/// keyboard and holds text, `tail` (a quiet hint, such as "Enter to add")
/// shows at its right end when there is room. Returns the field and the
/// choice taken this frame.
#[allow(clippy::too_many_arguments)]
pub fn field_with_choices(
    ui: &mut Ui,
    id_salt: &str,
    text: &mut String,
    hint: &str,
    icon: Option<Icon>,
    width: f32,
    tail: &str,
    choices: impl FnOnce(&str) -> Vec<(String, String)>,
) -> (Response, Option<String>) {
    let id = ui.scope_id().with(id_salt);
    let mut taken = None;
    let response = field_in(ui, icon, width, |child, inner| {
        // As tall as the field, so the list opens just under it.
        let edit = text_edit(text, hint, inner.width()).min_size(inner.size());
        let out = egui::CompletionPopup::new(id)
            .word_boundary(|_| false)
            .align(egui::RectAlign::BOTTOM_START)
            .accept_keys([egui::Key::Enter])
            .max_height(CHOICES_H)
            .show(child, edit, |query| {
                choices(query.text)
                    .into_iter()
                    .map(|(insert, shown)| egui::Suggestion::new(insert).content(shown))
                    .collect()
            });
        taken = out.accepted.map(|s| s.insert);
        let typed_w = out.text_edit.galley.size().x;
        let response = out.text_edit.response.response;
        if response.has_focus() && !out.text_edit.galley.is_empty() && !tail.is_empty() {
            let galley = child.painter().layout_no_wrap(
                tail.to_owned(),
                theme::text(theme::SIZE_SMALL),
                theme::MUTED,
            );
            let r = response.rect;
            if typed_w + theme::GAP_M + galley.size().x <= r.width() {
                let pos = Pos2::new(
                    r.right() - galley.size().x,
                    r.center().y - galley.size().y / 2.0,
                );
                child.painter().galley(pos, galley, theme::MUTED);
            }
        }
        response
    });
    (response, taken)
}

/// A field's box, icon and outline around the text edit `edit` adds (given
/// the room inside the box).
fn field_in(
    ui: &mut Ui,
    icon: Option<Icon>,
    width: f32,
    edit: impl FnOnce(&mut Ui, Rect) -> Response,
) -> Response {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, theme::CONTROL_HEIGHT), Sense::hover());
    let radius = CornerRadius::same(theme::RADIUS);
    ui.painter().rect_filled(rect, radius, theme::BAR);
    let mut inner = rect.shrink2(Vec2::new(theme::GAP_S, 0.0));
    if let Some(icon) = icon {
        let r = Rect::from_center_size(
            Pos2::new(inner.left() + ICON / 2.0, rect.center().y),
            Vec2::splat(ICON),
        );
        icons::paint(ui.painter(), r, icon, theme::MUTED);
        inner.min.x += ICON + theme::GAP_XS;
    }
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(inner)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    let response = edit(&mut child, inner);
    keep_in_view(&response);
    let line = if response.has_focus() {
        theme::FOCUS
    } else if ui.rect_contains_pointer(rect) {
        Stroke::new(1.0, theme::MUTED)
    } else {
        Stroke::new(1.0, theme::LINE)
    };
    ui.painter()
        .rect_stroke(rect, radius, line, StrokeKind::Inside);
    response
}

// ---------------------------------------------------------------------------
// Menu and dropdown
// ---------------------------------------------------------------------------

/// The surface of a menu, a dropdown's list and a toast: one step above a
/// card, with a soft shadow so it reads as floating.
fn floating_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(theme::PANEL_HOVER)
        .stroke(Stroke::new(1.0, theme::LINE))
        .corner_radius(CornerRadius::same(theme::RADIUS))
        .inner_margin(theme::GAP_XS)
        .shadow(theme::SHADOW)
}

/// A menu that opens under `opener` (the response of the button that was
/// pressed) and closes on a choice, a click elsewhere or Escape. Fill it
/// with [`menu_item`]s. The arrow keys move between the items; when the
/// menu closes from the keyboard, the focus goes back to `opener`.
pub fn menu(opener: &Response, add_contents: impl FnOnce(&mut Ui)) {
    menu_at_least(opener, 160.0, add_contents);
}

/// The same menu where the pointer is, opened by a right-click on
/// `response`'s part. It has no key of its own: a part with a context menu
/// also offers the same menu behind a button (the "…" of a row), which is
/// the keyboard's way in.
pub fn context_menu(response: &Response, add_contents: impl FnOnce(&mut Ui)) {
    show_menu(
        response,
        egui::Popup::context_menu(response),
        160.0,
        add_contents,
    );
}

/// [`menu`], at least `min_width` wide.
fn menu_at_least(opener: &Response, min_width: f32, add_contents: impl FnOnce(&mut Ui)) {
    show_menu(
        opener,
        egui::Popup::menu(opener).gap(theme::GAP_XS),
        min_width,
        add_contents,
    );
}

/// Show `popup`, the menu of `opener`, and give the focus back to `opener`
/// when the menu closes from the keyboard.
///
/// "From the keyboard" means: the menu was open when this frame began
/// (egui's popup memory), it is closed now, the keyboard focus was on
/// `opener` or on one of the menu's items when it closed or on the frame
/// before (kept in egui's temporary data under the popup's id, because
/// Escape clears the focus before the menu sees the key), and no pointer
/// button was pressed or clicked this frame. A menu closed by a click
/// elsewhere therefore leaves the focus where the click put it.
fn show_menu(
    opener: &Response,
    popup: egui::Popup<'_>,
    min_width: f32,
    add_contents: impl FnOnce(&mut Ui),
) {
    let ctx = opener.ctx.clone();
    let popup_id = popup.get_id();
    let keys_id = popup_id.with("keyboard");
    let was_open = egui::Popup::is_id_open(&ctx, popup_id);
    let keys_before: bool = ctx.data(|d| d.get_temp(keys_id)).unwrap_or(false);
    let shown = popup.frame(floating_frame()).show(|ui| {
        ui.set_min_width(min_width - 2.0 * theme::GAP_XS);
        ui.spacing_mut().item_spacing.y = 0.0;
        add_contents(ui);
    });
    let layer = shown.map(|r| r.response.layer_id);
    let keys_now = ctx.memory(|m| m.focused()).is_some_and(|f| {
        f == opener.id
            || layer.is_some_and(|l| ctx.read_response(f).is_some_and(|r| r.layer_id == l))
    });
    if egui::Popup::is_id_open(&ctx, popup_id) {
        ctx.data_mut(|d| d.insert_temp(keys_id, keys_now));
        return;
    }
    ctx.data_mut(|d| d.remove::<bool>(keys_id));
    let pointer = ctx.input(|i| i.pointer.any_pressed() || i.pointer.any_click());
    if was_open && (keys_before || keys_now) && !pointer {
        opener.request_focus();
    }
}

/// What a menu item is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemKind {
    Plain,
    /// The current choice of a dropdown: marked with a check.
    Chosen,
    /// Removes or blocks something: red.
    Danger,
}

/// One line of a menu. A click closes the menu.
pub fn menu_item(ui: &mut Ui, kind: ItemKind, icon: Option<Icon>, label: &str) -> Response {
    let ink = if kind == ItemKind::Danger {
        theme::BAD
    } else {
        theme::TEXT
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), theme::text(theme::SIZE_BODY), ink);
    // Every item keeps room for an icon, so labels line up.
    let lead = ICON + theme::GAP_S;
    let wanted = theme::GAP_S + lead + galley.size().x + theme::GAP_L;
    // The first time a menu is shown egui measures it: each item then asks
    // for what it needs, and afterwards fills the width the widest one set.
    let available = ui.available_width();
    let width = if ui.is_sizing_pass() || !available.is_finite() {
        wanted
    } else {
        wanted.max(available)
    };
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(width, theme::CONTROL_HEIGHT), Sense::click());
    response.widget_info(|| WidgetInfo::labeled(Role::MenuItem, ui.is_enabled(), label));
    if ui.is_rect_visible(rect) {
        let radius = CornerRadius::same(theme::RADIUS - 2);
        if response.is_pointer_button_down_on() {
            ui.painter().rect_filled(rect, radius, theme::BG);
        } else if response.hovered() || response.has_focus() {
            ui.painter().rect_filled(rect, radius, theme::LINE);
        }
        let shown = match kind {
            ItemKind::Chosen => Some(Icon::Check),
            _ => icon,
        };
        if let Some(icon) = shown {
            let r = Rect::from_center_size(
                Pos2::new(rect.left() + theme::GAP_S + ICON / 2.0, rect.center().y),
                Vec2::splat(ICON),
            );
            let c = if kind == ItemKind::Chosen {
                theme::EMBER
            } else {
                ink
            };
            icons::paint(ui.painter(), r, icon, c);
        }
        let pos = Pos2::new(
            rect.left() + theme::GAP_S + lead,
            rect.center().y - galley.size().y / 2.0,
        );
        ui.painter().galley(pos, galley, ink);
    }
    if response.clicked() {
        ui.close();
    }
    response
}

/// A thin line between groups of menu items.
pub fn menu_separator(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(
        Vec2::new(
            if ui.is_sizing_pass() {
                0.0
            } else {
                ui.available_width()
            },
            theme::GAP_S + 1.0,
        ),
        Sense::hover(),
    );
    ui.painter().line_segment(
        [rect.left_center(), rect.right_center()],
        Stroke::new(1.0, theme::LINE),
    );
}

/// A dropdown: shows the chosen one of `options` and lets the user pick
/// another. `label` names the choice for assistive technology. Returns
/// true when the choice changed.
pub fn dropdown(ui: &mut Ui, selected: &mut usize, options: &[&str], label: &str) -> bool {
    let current = options.get(*selected).copied().unwrap_or("");
    let font = theme::text(theme::SIZE_BODY);
    let layout = |s: &str| {
        ui.painter()
            .layout_no_wrap(s.to_owned(), font.clone(), theme::TEXT)
    };
    // As wide as the widest option, so the control doesn't change size
    // with the choice.
    let widest = options
        .iter()
        .map(|o| layout(o).size().x)
        .fold(0.0, f32::max);
    let galley = layout(current);
    let size = Vec2::new(
        theme::GAP_S + widest + theme::GAP_S + ICON + theme::GAP_S,
        theme::CONTROL_HEIGHT,
    );
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response.widget_info(|| {
        WidgetInfo::labeled(
            Role::ComboBox,
            ui.is_enabled(),
            format!("{label}: {current}"),
        )
    });
    keep_in_view(&response);
    if ui.is_rect_visible(rect) {
        let radius = CornerRadius::same(theme::RADIUS);
        let fill = if response.is_pointer_button_down_on() {
            theme::LINE
        } else if response.hovered() {
            theme::PANEL_HOVER
        } else {
            theme::PANEL
        };
        ui.painter().rect_filled(rect, radius, fill);
        ui.painter().rect_stroke(
            rect,
            radius,
            Stroke::new(1.0, theme::LINE),
            StrokeKind::Inside,
        );
        let pos = Pos2::new(
            rect.left() + theme::GAP_S,
            rect.center().y - galley.size().y / 2.0,
        );
        ui.painter().galley(pos, galley, theme::TEXT);
        let r = Rect::from_center_size(
            Pos2::new(rect.right() - theme::GAP_S - ICON / 2.0, rect.center().y),
            Vec2::splat(ICON),
        );
        icons::paint(ui.painter(), r, Icon::Down, theme::MUTED);
        focus_ring(ui, &response, rect, radius);
    }
    let mut changed = false;
    // The list is as wide as the control.
    menu_at_least(&response, rect.width(), |ui| {
        for (i, option) in options.iter().enumerate() {
            let kind = if i == *selected {
                ItemKind::Chosen
            } else {
                ItemKind::Plain
            };
            if menu_item(ui, kind, None, option).clicked() && i != *selected {
                *selected = i;
                changed = true;
            }
        }
    });
    changed
}

// ---------------------------------------------------------------------------
// Tooltip
// ---------------------------------------------------------------------------

/// Draw the game's own picture of an item or covenant in `rect`, if it has
/// been read from the installed game (`gameicons.rs`; `number` is its
/// picture number). `false`: nothing was drawn, and the caller draws its
/// own outline icon.
pub fn picture(ui: &Ui, rect: Rect, number: Option<u16>) -> bool {
    #[cfg(feature = "game")]
    if let Some(texture) = number.and_then(|n| super::gameicons::texture(ui.ctx(), n)) {
        let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
        ui.painter().image(texture.id(), rect, uv, Color32::WHITE);
        return true;
    }
    let _ = (ui, rect, number);
    false
}

/// Explain `response`'s part when the pointer rests on it or it has
/// keyboard focus. The tooltip's look is set once in `theme::install`.
pub fn tooltip(response: Response, text: &str) -> Response {
    focus_tooltip(&response, text);
    response.on_hover_text(text)
}

// ---------------------------------------------------------------------------
// Strip and toast
// ---------------------------------------------------------------------------

fn tone_ink(tone: Tone) -> Color32 {
    match tone {
        Tone::Neutral => theme::MUTED,
        Tone::Warn => theme::WARN,
        Tone::Bad => theme::BAD,
    }
}

/// A band across the full width, for a state of the whole window ("Steam
/// is not running"). `action` is an optional text action at the right;
/// returns true when it was pressed.
pub fn strip(ui: &mut Ui, tone: Tone, icon: Icon, text: &str, action: Option<&str>) -> bool {
    let ink = tone_ink(tone);
    let mut pressed = false;
    egui::Frame::new()
        .fill(mix(theme::BG, ink, 0.11))
        .inner_margin(egui::Margin::symmetric(14, 7))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let gap = ui.spacing().item_spacing.x;
            let link_size = action.map(|a| link_size(ui, a));
            // The text wraps short of the action, never past the edge.
            let room = link_size.map_or(0.0, |s| s.x + theme::GAP_M);
            let text_w = (ui.available_width() - ICON - gap - room).max(1.0);
            let galley = ui.painter().layout(
                text.to_owned(),
                theme::text(theme::SIZE_SMALL + 1.0),
                ink,
                text_w,
            );
            let first_h = galley
                .rows
                .first()
                .map_or(galley.size().y, |r| r.rect().height());
            let line = strip_line(first_h, link_size.map_or(0.0, |s| s.y));
            let height = line + (galley.size().y - first_h).max(0.0);
            let (rect, _) =
                ui.allocate_exact_size(Vec2::new(ui.available_width(), height), Sense::hover());
            // The icon and the action are centred on the first line.
            let mid = rect.top() + line / 2.0;
            let icon_rect =
                Rect::from_center_size(Pos2::new(rect.left() + ICON / 2.0, mid), Vec2::splat(ICON));
            if ui.is_rect_visible(icon_rect) {
                icons::paint(ui.painter(), icon_rect, icon, ink);
            }
            let text_pos = Pos2::new(icon_rect.right() + gap, mid - first_h / 2.0);
            ui.put(
                Rect::from_min_size(text_pos, galley.size()),
                egui::Label::new(galley),
            );
            if let (Some(action), Some(size)) = (action, link_size) {
                let at =
                    Rect::from_min_size(Pos2::new(rect.right() - size.x, mid - size.y / 2.0), size);
                pressed = ui.put(at, |ui: &mut Ui| link(ui, action)).clicked();
            }
        });
    pressed
}

/// What happened on a toast this frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ToastOut {
    /// The index of the action pressed.
    pub pressed: Option<usize>,
    /// The user is on the toast: the pointer rests on it or one of its
    /// actions has keyboard focus. Its time should not run meanwhile.
    pub held: bool,
}

/// [`toast`], also telling whether the user is on it. `compact`: about one
/// row high, for a narrow window (see [`toast_compact`]).
pub fn toast_card(
    ui: &mut Ui,
    tone: Tone,
    title: Option<&str>,
    text: &str,
    actions: &[&str],
    opacity: f32,
    compact: bool,
) -> ToastOut {
    // Its own scope, so a fading toast leaves the next one's opacity alone.
    ui.scope(|ui| {
        ui.multiply_opacity(opacity);
        if compact {
            toast_compact(ui, tone, title, text, actions)
        } else {
            toast_body(ui, tone, title, text, actions)
        }
    })
    .inner
}

/// The size of a [`link`] with `label`.
fn link_size(ui: &Ui, label: &str) -> Vec2 {
    ui.painter()
        .layout_no_wrap(
            label.to_owned(),
            theme::text(theme::SIZE_SMALL),
            Color32::PLACEHOLDER,
        )
        .size()
}

/// The width of a [`link`] with `label`.
fn link_width(ui: &Ui, label: &str) -> f32 {
    link_size(ui, label).x
}

/// The height of a strip's first line: its text's first row, the icon or
/// the action, whichever is tallest (as a row of the three always was).
fn strip_line(first_row: f32, link_h: f32) -> f32 {
    first_row.max(ICON).max(link_h)
}

/// Whether a compact toast's links stand on the same line as its first
/// line: when they take no more than this share of the toast's width (the
/// line is cut to make room), else they go directly below.
const LINKS_INLINE_SHARE: f32 = 0.4;

/// The width a compact toast keeps for its first line, and whether its
/// links stand beside it, for links `links_w` wide in all (0: none).
fn compact_line(links_w: f32) -> (f32, bool) {
    let inline = links_w > 0.0 && links_w + theme::GAP_M <= TOAST_WIDTH * LINKS_INLINE_SHARE;
    if inline {
        (TOAST_WIDTH - links_w - theme::GAP_M, true)
    } else {
        (TOAST_WIDTH, false)
    }
}

/// A toast about one row high: the title (or the text, with none) on one
/// line, cut where it is too long, with the links beside it when they fit
/// and directly below otherwise. The whole toast shows on hover.
fn toast_compact(
    ui: &mut Ui,
    tone: Tone,
    title: Option<&str>,
    text: &str,
    actions: &[&str],
) -> ToastOut {
    let mut pressed = None;
    let mut focused = false;
    let size = theme::SIZE_SMALL + 1.0;
    let (first, font) = match title {
        Some(t) => (t, theme::strong(size)),
        None => (text, theme::text(size)),
    };
    let links_w = actions.iter().map(|a| link_width(ui, a)).sum::<f32>()
        + theme::GAP_M * actions.len().saturating_sub(1) as f32;
    let (first_w, inline) = compact_line(links_w);
    let mut links = |ui: &mut Ui| {
        ui.spacing_mut().item_spacing.x = theme::GAP_M;
        for (i, action) in actions.iter().enumerate() {
            let response = link(ui, action);
            focused |= response.has_focus();
            if response.clicked() {
                pressed = Some(i);
            }
        }
    };
    let out = floating_frame()
        .inner_margin(egui::Margin {
            left: 14,
            right: 11,
            top: 6,
            bottom: 6,
        })
        .show(ui, |ui| {
            ui.set_width(TOAST_WIDTH);
            ui.spacing_mut().item_spacing.y = theme::GAP_XS;
            // One line: the first line, cut to its room, and the links,
            // both centred on it.
            let mut job =
                egui::text::LayoutJob::simple_singleline(first.to_owned(), font, theme::TEXT);
            job.wrap = egui::text::TextWrapping::truncate_at_width(first_w);
            let galley = ui.fonts_mut(|f| f.layout_job(job));
            let link_h = actions.first().map_or(0.0, |a| link_size(ui, a).y);
            let line = galley.size().y.max(if inline { link_h } else { 0.0 });
            let (rect, _) = ui.allocate_exact_size(Vec2::new(TOAST_WIDTH, line), Sense::hover());
            let mid = rect.center().y;
            let size = galley.size();
            ui.put(
                Rect::from_min_size(Pos2::new(rect.left(), mid - size.y / 2.0), size),
                egui::Label::new(galley).selectable(false),
            );
            if inline {
                let at = Rect::from_min_size(
                    Pos2::new(rect.right() - links_w, mid - link_h / 2.0),
                    Vec2::new(links_w, link_h),
                );
                ui.scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(at)
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                    &mut links,
                );
            } else if !actions.is_empty() {
                ui.horizontal(&mut links);
            }
        });
    let r = out.response.rect;
    tone_bar(ui, r, tone);
    let whole = match title {
        Some(t) => format!("{t}\n{text}"),
        None => text.to_owned(),
    };
    let held = focused || ui.rect_contains_pointer(r);
    out.response.on_hover_text(whole);
    ToastOut { pressed, held }
}

/// The tone's bar down the left edge of a toast at `r`.
fn tone_bar(ui: &Ui, r: Rect, tone: Tone) {
    let bar = Rect::from_min_max(r.min, Pos2::new(r.left() + 3.0, r.bottom()));
    ui.painter().rect_filled(
        bar,
        CornerRadius {
            nw: theme::RADIUS,
            sw: theme::RADIUS,
            ne: 0,
            se: 0,
        },
        tone_ink(tone),
    );
}

fn toast_body(
    ui: &mut Ui,
    tone: Tone,
    title: Option<&str>,
    text: &str,
    actions: &[&str],
) -> ToastOut {
    let mut pressed = None;
    let mut focused = false;
    let size = theme::SIZE_SMALL + 1.0;
    let out = floating_frame()
        .inner_margin(egui::Margin {
            left: 14,
            right: 11,
            top: 9,
            bottom: 9,
        })
        .show(ui, |ui| {
            // Text above actions, whatever layout the toast sits in.
            ui.vertical(|ui| {
                ui.set_width(TOAST_WIDTH);
                ui.spacing_mut().item_spacing.y = theme::GAP_XS + 2.0;
                // The title sits right above its text, as one block.
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    if let Some(title) = title {
                        ui.label(egui::RichText::new(title).font(theme::strong(size)));
                    }
                    ui.label(egui::RichText::new(text).size(size));
                });
                if !actions.is_empty() {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = theme::GAP_M;
                        for (i, action) in actions.iter().enumerate() {
                            let response = link(ui, action);
                            focused |= response.has_focus();
                            if response.clicked() {
                                pressed = Some(i);
                            }
                        }
                    });
                }
            });
        });
    let r = out.response.rect;
    tone_bar(ui, r, tone);
    ToastOut {
        pressed,
        held: focused || ui.rect_contains_pointer(r),
    }
}

/// Width of a toast's text.
const TOAST_WIDTH: f32 = 280.0;

/// Height of [`toast_more`]'s pill, as a chip.
pub const MORE_H: f32 = 20.0;

/// A small pill on a toast's surface, its right edge at `right` and its
/// top at `top`: how many toasts wait above the stack ("+2 more").
pub fn toast_more(ui: &mut Ui, text: &str, right: f32, top: f32) {
    let galley = ui.painter().layout_no_wrap(
        text.to_owned(),
        theme::text(theme::SIZE_SMALL),
        theme::MUTED,
    );
    let size = Vec2::new(galley.size().x + 2.0 * theme::GAP_S, MORE_H);
    let rect = Rect::from_min_size(Pos2::new(right - size.x, top), size);
    let response = ui.interact(rect, ui.scope_id().with("toast-more"), Sense::hover());
    response.widget_info(|| WidgetInfo::labeled(Role::Label, true, text));
    if ui.is_rect_visible(rect) {
        let radius = CornerRadius::same(theme::RADIUS);
        ui.painter().rect(
            rect,
            radius,
            theme::PANEL_HOVER,
            Stroke::new(1.0, theme::LINE),
            StrokeKind::Inside,
        );
        let pos = Pos2::new(
            rect.left() + theme::GAP_S,
            rect.center().y - galley.size().y / 2.0,
        );
        ui.painter().galley(pos, galley, theme::MUTED);
    }
}

// ---------------------------------------------------------------------------
// Table
// ---------------------------------------------------------------------------

/// How wide a table column is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Width {
    /// This many points.
    Fixed(f32),
    /// A share of what the fixed columns leave, by weight.
    Fill(f32),
}

/// One column of a [`table`].
#[derive(Clone, Copy, Debug)]
pub struct Column {
    pub title: &'static str,
    pub width: Width,
    /// Right-aligned (numbers).
    pub right: bool,
}

const TABLE_HEADER: f32 = 24.0;
const TABLE_ROW: f32 = 32.0;

/// Each column's left edge and width inside `total` points, `gap` apart.
/// Fill columns share what the fixed ones leave; none goes below zero.
fn column_spans(columns: &[Column], total: f32, gap: f32) -> Vec<(f32, f32)> {
    let gaps = gap * columns.len().saturating_sub(1) as f32;
    let fixed: f32 = columns
        .iter()
        .map(|c| match c.width {
            Width::Fixed(w) => w,
            Width::Fill(_) => 0.0,
        })
        .sum();
    let weight: f32 = columns
        .iter()
        .map(|c| match c.width {
            Width::Fixed(_) => 0.0,
            Width::Fill(w) => w,
        })
        .sum();
    let spare = (total - gaps - fixed).max(0.0);
    let mut x = 0.0;
    columns
        .iter()
        .map(|c| {
            let w = match c.width {
                Width::Fixed(w) => w,
                Width::Fill(f) if weight > 0.0 => spare * f / weight,
                Width::Fill(_) => 0.0,
            };
            let span = (x, w);
            x += w + gap;
            span
        })
        .collect()
}

/// What a [`table_with`] shows besides its cells.
#[derive(Clone, Copy, Debug, Default)]
pub struct TableLook<'a> {
    /// The columns whose title sorts the table when clicked.
    pub sortable: &'a [usize],
    /// The column the rows are sorted by, and whether largest comes first.
    pub sort: Option<(usize, bool)>,
    /// The row that is selected (its details are open).
    pub selected: Option<usize>,
    /// The table is the page's list: the Up and Down keys, Page Up, Page
    /// Down, Home and End move the keyboard focus along its rows, from the
    /// row that has it, or with nothing else holding the keyboard from the
    /// selected row (the first row if none).
    pub keys: bool,
}

/// What was clicked in a [`table_with`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TableClick {
    pub row: Option<usize>,
    /// A sortable column's title.
    pub title: Option<usize>,
    /// The row the keys moved the focus to.
    pub moved: Option<usize>,
}

/// The keys that move along a list's rows (see [`TableLook::keys`]).
const ROW_KEYS: [egui::Key; 6] = [
    egui::Key::ArrowDown,
    egui::Key::ArrowUp,
    egui::Key::PageDown,
    egui::Key::PageUp,
    egui::Key::Home,
    egui::Key::End,
];

/// The row `key` moves to from `at` (`None`: no row yet, which goes to the
/// first) in a table of `rows` rows, `page` of them in sight at once.
fn row_after(key: egui::Key, at: Option<usize>, rows: usize, page: usize) -> Option<usize> {
    use egui::Key;
    let last = rows.checked_sub(1)?;
    let Some(at) = at else {
        return Some(if key == Key::End { last } else { 0 });
    };
    let to = match key {
        Key::ArrowDown => at.saturating_add(1),
        Key::ArrowUp => at.saturating_sub(1),
        Key::PageDown => at.saturating_add(page.max(1)),
        Key::PageUp => at.saturating_sub(page.max(1)),
        Key::Home => 0,
        Key::End => last,
        _ => at,
    };
    Some(to.min(last))
}

/// `row` with the header's height above it: scrolled to, a row is never
/// left under the header that stays at the top.
fn with_header(row: Rect) -> Rect {
    Rect::from_min_max(Pos2::new(row.left(), row.top() - TABLE_HEADER), row.max)
}

/// A [`table_with`] whose rows open a menu on a right-click, where the
/// pointer is: `menu(ui, row)` fills it ([`context_menu`]).
pub fn table_menu(
    ui: &mut Ui,
    id_salt: &str,
    columns: &[Column],
    rows: usize,
    look: &TableLook<'_>,
    cell: impl FnMut(&mut Ui, usize, usize),
    mut menu: impl FnMut(&mut Ui, usize),
) -> TableClick {
    table_rows(ui, id_salt, columns, rows, look, cell, Some(&mut menu))
}

/// What fills a table row's right-click menu: `menu(ui, row)`.
type RowMenu<'a> = &'a mut dyn FnMut(&mut Ui, usize);

/// The table of [`table_with`] and [`table_menu`].
fn table_rows(
    ui: &mut Ui,
    id_salt: &str,
    columns: &[Column],
    rows: usize,
    look: &TableLook<'_>,
    mut cell: impl FnMut(&mut Ui, usize, usize),
    mut menu: Option<RowMenu<'_>>,
) -> TableClick {
    let width = ui.available_width();
    let height = TABLE_HEADER + TABLE_ROW * rows as f32;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let pad = theme::GAP_S;
    let spans = column_spans(columns, width - 2.0 * pad, theme::GAP_M);
    let hairline = Stroke::new(1.0, theme::LINE);
    let cell_rect = |top: f32, h: f32, (x, w): (f32, f32)| {
        Rect::from_min_size(Pos2::new(rect.left() + pad + x, top), Vec2::new(w, h))
    };
    let layout = |c: &Column| {
        if c.right {
            egui::Layout::right_to_left(egui::Align::Center)
        } else {
            egui::Layout::left_to_right(egui::Align::Center)
        }
    };

    let id = ui.scope_id().with(id_salt);
    let mut out = TableClick::default();
    // The header stays at the top of the scroll area's view while the
    // table runs on under it; the rows are clipped below it.
    let clip = ui.clip_rect();
    let header_top = rect.top().max(clip.top()).min(rect.bottom() - TABLE_HEADER);
    let header = Rect::from_min_size(
        Pos2::new(rect.left(), header_top),
        Vec2::new(width, TABLE_HEADER),
    );
    let body_clip = Rect::from_min_max(
        Pos2::new(clip.left(), clip.top().max(header.bottom())),
        clip.max,
    );

    let focus_key = id.with("focused row");
    let had_focus: Option<usize> = ui.data(|d| d.get_temp(focus_key)).filter(|r| *r < rows);
    // The keys of a page's list: from the row with the focus, or with
    // nothing holding the keyboard from the selected row. Not while a text
    // field has the keyboard or a menu is open; egui's own move of the
    // focus is called off for a key taken here.
    let mut target = None;
    if look.keys && rows > 0 {
        let free = ui.memory(|m| m.focused().is_none());
        let busy = ui.ctx().text_edit_focused() || egui::Popup::is_any_open(ui.ctx());
        if (had_focus.is_some() || free) && !busy {
            let anchor = had_focus.or(look.selected.filter(|r| *r < rows));
            let page = ((body_clip.height() / TABLE_ROW).floor() as usize).max(1);
            for key in ROW_KEYS {
                let n = ui.input_mut(|i| i.count_and_consume_key(egui::Modifiers::NONE, key));
                for _ in 0..n {
                    target = row_after(key, target.or(anchor), rows, page);
                }
            }
            if target.is_some() {
                ui.memory_mut(|m| m.move_focus(egui::FocusDirection::None));
            }
        }
    }
    out.moved = target;

    // Only the rows in sight are drawn, and only those plus one on each
    // side (and the row that has the focus, or that the keys move it to,
    // wherever it is) are registered with egui: Tab and the arrow keys can
    // then always step one row out of sight, which scrolls it in, while a
    // table of thousands of rows still costs what it shows.
    let (from, to) = rows_in_play(body_clip.y_range(), rect.top() + TABLE_HEADER, rows);
    let mut extra: Vec<usize> = had_focus
        .into_iter()
        .chain(target)
        .filter(|r| !(from..to).contains(r))
        .collect();
    extra.sort_unstable();
    extra.dedup();
    let order = extra
        .iter()
        .copied()
        .filter(|r| *r < from)
        .chain(from..to)
        .chain(extra.iter().copied().filter(|r| *r >= to));
    let mut focused_row = None;
    ui.set_clip_rect(body_clip);
    for row in order {
        let top = rect.top() + TABLE_HEADER + TABLE_ROW * row as f32;
        let row_rect =
            Rect::from_min_size(Pos2::new(rect.left(), top), Vec2::new(width, TABLE_ROW));
        // The row takes the click first, so a control in a cell (drawn
        // after it) still gets its own.
        let response = ui.interact(row_rect, id.with(row), Sense::click());
        if target == Some(row) {
            response.request_focus();
            ui.scroll_to_rect(with_header(row_rect), None);
        } else if response.gained_focus() {
            ui.scroll_to_rect(with_header(row_rect), None);
        }
        if ui.memory(|m| m.has_focus(response.id)) {
            focused_row = Some(row);
        }
        if response.clicked() {
            out.row = Some(row);
        }
        if let Some(menu) = menu.as_deref_mut() {
            context_menu(&response, |ui| menu(ui, row));
        }
        if !ui.is_rect_visible(row_rect) {
            continue;
        }
        let selected = look.selected == Some(row);
        let focused = ui.memory(|m| m.has_focus(response.id));
        if response.is_pointer_button_down_on() {
            ui.painter().rect_filled(row_rect, 0, theme::LINE);
        } else if response.hovered() || focused {
            ui.painter().rect_filled(row_rect, 0, theme::PANEL_HOVER);
        } else if selected {
            ui.painter().rect_filled(row_rect, 0, theme::PANEL);
        }
        if selected {
            let mark = Rect::from_min_size(row_rect.min, Vec2::new(2.0, TABLE_ROW));
            ui.painter().rect_filled(mark, 0, theme::EMBER);
        }
        if focused {
            ui.painter()
                .rect_stroke(row_rect, 0, theme::FOCUS, StrokeKind::Inside);
        }
        for (col, (c, span)) in columns.iter().zip(&spans).enumerate() {
            let r = cell_rect(top, TABLE_ROW, *span);
            // An id of its own, so what a cell holds keeps its focus and
            // state when rows above it come and go out of sight.
            let mut child = ui.new_child(
                egui::UiBuilder::new()
                    .scope_id(id.with(("cell", row, col)))
                    .max_rect(r)
                    .layout(layout(c)),
            );
            child.set_clip_rect(r.intersect(ui.clip_rect()));
            cell(&mut child, row, col);
        }
        let y = row_rect.bottom();
        ui.painter().line_segment(
            [Pos2::new(rect.left(), y), Pos2::new(rect.right(), y)],
            hairline,
        );
    }
    ui.set_clip_rect(clip);
    ui.data_mut(|d| match focused_row {
        Some(row) => {
            d.insert_temp(focus_key, row);
        }
        None => d.remove::<usize>(focus_key),
    });

    // The header, last: over the rows that scrolled under it.
    for (col, (c, span)) in columns.iter().zip(&spans).enumerate() {
        let r = cell_rect(header.top(), TABLE_HEADER, *span);
        let sorted = look.sort.filter(|(by, _)| *by == col);
        let mut ink = theme::MUTED;
        if look.sortable.contains(&col) {
            let response = ui.interact(r, id.with(("title", col)), Sense::click());
            response.widget_info(|| WidgetInfo::labeled(Role::Button, true, c.title));
            keep_in_view(&response);
            if response.hovered() || response.has_focus() || sorted.is_some() {
                ink = theme::TEXT;
            }
            if response.has_focus() {
                ui.painter().rect_stroke(
                    r,
                    CornerRadius::same(theme::RADIUS),
                    theme::FOCUS,
                    StrokeKind::Inside,
                );
            }
            if response.clicked() {
                out.title = Some(col);
            }
        }
        let galley =
            ui.painter()
                .layout_no_wrap(c.title.to_owned(), theme::text(theme::SIZE_SMALL), ink);
        // The arrow of the sorted column: down for largest first.
        let arrow = if sorted.is_some() { 12.0 } else { 0.0 };
        let text_w = galley.size().x;
        let left = if c.right {
            r.right() - text_w - arrow
        } else {
            r.left()
        };
        let painter = ui.painter().with_clip_rect(r.intersect(clip));
        painter.galley(
            Pos2::new(left, r.center().y - galley.size().y / 2.0),
            galley,
            ink,
        );
        if let Some((_, descending)) = sorted {
            let c = Pos2::new(left + text_w + 7.0, r.center().y);
            let dy = if descending { 2.0 } else { -2.0 };
            painter.line(
                vec![
                    Pos2::new(c.x - 3.5, c.y - dy),
                    Pos2::new(c.x, c.y + dy),
                    Pos2::new(c.x + 3.5, c.y - dy),
                ],
                Stroke::new(1.4, ink),
            );
        }
    }
    let y = header.bottom();
    ui.painter().line_segment(
        [Pos2::new(rect.left(), y), Pos2::new(rect.right(), y)],
        hairline,
    );
    out
}

/// The rows of a table worth registering: those that cross `seen` (the
/// visible span, top to bottom) when the first row starts at `body_top`,
/// plus one on each side, as the range `from..to` of `rows`.
fn rows_in_play(seen: egui::Rangef, body_top: f32, rows: usize) -> (usize, usize) {
    // A float cast to usize saturates: below zero is 0, infinity the most.
    let first = ((seen.min - body_top) / TABLE_ROW).floor().max(0.0) as usize;
    let end = ((seen.max - body_top) / TABLE_ROW).ceil().max(0.0) as usize;
    let from = first.saturating_sub(1).min(rows);
    let to = end.saturating_add(1).min(rows);
    (from, to.max(from))
}

/// The colour `t` of the way from `a` to `b` (an opaque stand-in for
/// laying `b` over `a` at `t` strength).
fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    lerp_color(a, b, t)
}

// ---------------------------------------------------------------------------
// Slider
// ---------------------------------------------------------------------------

/// The handle's radius, and the track's height.
const SLIDER_KNOB: f32 = 7.0;
const SLIDER_TRACK: f32 = 4.0;

/// `value` put on the nearest step of `range` (steps counted from its
/// start), inside the range.
pub fn snap(value: f32, range: &std::ops::RangeInclusive<f32>, step: f32) -> f32 {
    let (lo, hi) = (*range.start(), *range.end());
    if !value.is_finite() {
        return lo;
    }
    let v = if step > 0.0 {
        lo + ((value - lo) / step).round() * step
    } else {
        value
    };
    // Rounded to a thousandth, so steps of 0.5 or 0.1 stay exact figures.
    ((v.clamp(lo, hi)) * 1000.0).round() / 1000.0
}

/// A slider `width` wide: a track with the chosen part in ember, a handle,
/// and the value written at the right by `text` in the number face. It
/// moves by `step`: with the pointer, with the arrow keys, ten steps with
/// Page Up and Page Down, to the ends with Home and End. `label` names it
/// for assistive technology. The response's `changed()` says the value
/// moved; `is_pointer_button_down_on()` says it is still held.
pub fn slider(
    ui: &mut Ui,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    step: f32,
    width: f32,
    label: &str,
    text: impl Fn(f32) -> String,
) -> Response {
    let font = theme::number(theme::SIZE_BODY + 1.0);
    let text_w = [*range.start(), *range.end()]
        .iter()
        .map(|v| number_width(ui, &text(*v), &font))
        .fold(0.0, f32::max);
    let size = Vec2::new(width, theme::CONTROL_HEIGHT);
    let (rect, mut response) = ui.allocate_exact_size(size, Sense::click_and_drag());
    let track = Rect::from_min_max(
        Pos2::new(rect.left() + SLIDER_KNOB, rect.top()),
        Pos2::new(
            (rect.right() - text_w - theme::GAP_S - SLIDER_KNOB).max(rect.left() + SLIDER_KNOB),
            rect.bottom(),
        ),
    );
    let (lo, hi) = (*range.start(), *range.end());
    // A value off the steps (written into the file by hand) is shown as it
    // is, inside the range, and changed only by the user.
    let shown_before = if value.is_finite() {
        value.clamp(lo, hi)
    } else {
        lo
    };
    let mut v = shown_before;
    if let Some(pos) = response.interact_pointer_pos()
        && track.width() > 0.0
    {
        let t = ((pos.x - track.left()) / track.width()).clamp(0.0, 1.0);
        v = snap(lo + t * (hi - lo), &range, step);
    }
    if response.has_focus() {
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                response.id,
                egui::EventFilter {
                    horizontal_arrows: true,
                    ..Default::default()
                },
            );
        });
        let steps = ui.input(|i| {
            let n = |k: egui::Key| i.num_presses(k) as f32;
            n(egui::Key::ArrowRight) - n(egui::Key::ArrowLeft)
                + 10.0 * (n(egui::Key::PageUp) - n(egui::Key::PageDown))
        });
        if steps != 0.0 {
            v = snap(v + steps * step, &range, step);
        }
        if ui.input(|i| i.key_pressed(egui::Key::Home)) {
            v = lo;
        }
        if ui.input(|i| i.key_pressed(egui::Key::End)) {
            v = hi;
        }
    }
    if v != shown_before {
        *value = v;
        response.mark_changed();
    }
    response.widget_info(|| WidgetInfo::slider(ui.is_enabled(), f64::from(v), label));
    keep_in_view(&response);
    if ui.is_rect_visible(rect) {
        let t = if hi > lo { (v - lo) / (hi - lo) } else { 0.0 };
        let x = track.left() + t * track.width();
        let y = rect.center().y;
        let rail = Rect::from_min_max(
            Pos2::new(track.left(), y - SLIDER_TRACK / 2.0),
            Pos2::new(track.right(), y + SLIDER_TRACK / 2.0),
        );
        let rail_radius = CornerRadius::same((SLIDER_TRACK / 2.0) as u8);
        ui.painter().rect_filled(rail, rail_radius, theme::LINE);
        let ink = if ui.is_enabled() {
            theme::EMBER
        } else {
            theme::MUTED
        };
        let mut filled = rail;
        filled.max.x = x;
        ui.painter().rect_filled(filled, rail_radius, ink);
        let held = response.is_pointer_button_down_on();
        let r = if held || response.hovered() {
            SLIDER_KNOB + 1.0
        } else {
            SLIDER_KNOB
        };
        ui.painter().circle_filled(Pos2::new(x, y), r, ink);
        // A dark core, as the switch's knob on its ember track.
        ui.painter()
            .circle_filled(Pos2::new(x, y), r - 4.0, theme::BAR);
        let knob = Rect::from_center_size(Pos2::new(x, y), Vec2::splat(2.0 * r));
        focus_ring(ui, &response, knob, CornerRadius::same(r as u8 + 2));
        let shown = text(v);
        let w = number_width(ui, &shown, &font);
        let h = ui.fonts_mut(|f| f.row_height(&font));
        let at = Rect::from_min_size(Pos2::new(rect.right() - w, y - h / 2.0), Vec2::new(w, h));
        let ink = if ui.is_enabled() {
            theme::TEXT
        } else {
            theme::MUTED
        };
        // A child of its own, so the figure takes no room in `ui`.
        let mut figure = ui.new_child(egui::UiBuilder::new().max_rect(at));
        number(&mut figure, &shown, font.clone(), ink);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_compact_toast_keeps_short_links_beside_its_line_and_long_ones_below() {
        // No links: the line has the whole width.
        assert_eq!(compact_line(0.0), (TOAST_WIDTH, false));
        // "Details": beside the line, which gives up their room.
        let (w, inline) = compact_line(40.0);
        assert!(inline);
        assert_eq!(w, TOAST_WIDTH - 40.0 - theme::GAP_M);
        // "Temporary block  Dismiss": below, the line keeps the whole width.
        assert_eq!(compact_line(150.0), (TOAST_WIDTH, false));
    }

    #[test]
    fn colour_mix_reaches_both_ends() {
        assert_eq!(lerp_color(theme::LINE, theme::EMBER, 0.0), theme::LINE);
        assert_eq!(lerp_color(theme::LINE, theme::EMBER, 1.0), theme::EMBER);
        let mid = lerp_color(
            Color32::from_rgb(0, 0, 0),
            Color32::from_rgb(200, 100, 50),
            0.5,
        );
        assert_eq!(mid, Color32::from_rgb(100, 50, 25));
    }

    fn col(width: Width) -> Column {
        Column {
            title: "",
            width,
            right: false,
        }
    }

    #[test]
    fn fill_columns_share_what_fixed_ones_leave() {
        // 400 wide, two gaps of 10: 380 for columns; 80 fixed, 300 shared 2:1.
        let cols = [
            col(Width::Fill(2.0)),
            col(Width::Fixed(80.0)),
            col(Width::Fill(1.0)),
        ];
        let spans = column_spans(&cols, 400.0, 10.0);
        assert_eq!(spans, vec![(0.0, 200.0), (210.0, 80.0), (300.0, 100.0)]);
        // The last column ends at the table's edge.
        let (x, w) = spans[2];
        assert_eq!(x + w, 400.0);
    }

    #[test]
    fn a_table_registers_the_rows_in_sight_and_one_each_side() {
        let span = |a: f32, b: f32| egui::Rangef::new(a, b);
        // Rows of 32 from y = 100; in sight 164..260: rows 2 to 4 (row 5
        // starts at 260, just out), plus 1 and 5.
        assert_eq!(rows_in_play(span(164.0, 260.0), 100.0, 1000), (1, 6));
        // The top of the table: nothing before row 0.
        assert_eq!(rows_in_play(span(0.0, 150.0), 100.0, 1000), (0, 3));
        // The end of the table, and a short table.
        assert_eq!(
            rows_in_play(span(31_000.0, 32_200.0), 100.0, 1000),
            (964, 1000)
        );
        assert_eq!(rows_in_play(span(0.0, 10_000.0), 100.0, 4), (0, 4));
        // Out of sight altogether, or nothing to show.
        assert_eq!(rows_in_play(span(0.0, 50.0), 100.0, 10), (0, 1));
        assert_eq!(rows_in_play(span(0.0, 500.0), 100.0, 0), (0, 0));
        // No clip at all (everything in sight).
        let all = egui::Rangef::new(f32::NEG_INFINITY, f32::INFINITY);
        assert_eq!(rows_in_play(all, 100.0, 7), (0, 7));
    }

    #[test]
    fn the_keys_move_along_a_list_and_stop_at_its_ends() {
        use egui::Key;
        let go = |key, at| row_after(key, at, 10, 4);
        // No row yet: the first (End: the last).
        assert_eq!(go(Key::ArrowDown, None), Some(0));
        assert_eq!(go(Key::ArrowUp, None), Some(0));
        assert_eq!(go(Key::End, None), Some(9));
        assert_eq!(go(Key::ArrowDown, Some(3)), Some(4));
        assert_eq!(go(Key::ArrowUp, Some(3)), Some(2));
        assert_eq!(go(Key::ArrowUp, Some(0)), Some(0));
        assert_eq!(go(Key::ArrowDown, Some(9)), Some(9));
        assert_eq!(go(Key::PageDown, Some(3)), Some(7));
        assert_eq!(go(Key::PageDown, Some(8)), Some(9));
        assert_eq!(go(Key::PageUp, Some(2)), Some(0));
        assert_eq!(go(Key::Home, Some(5)), Some(0));
        assert_eq!(go(Key::End, Some(5)), Some(9));
        // A page of none still moves one row; an empty table has no row.
        assert_eq!(row_after(Key::PageDown, Some(0), 10, 0), Some(1));
        assert_eq!(row_after(Key::ArrowDown, None, 0, 4), None);
    }

    #[test]
    fn a_row_scrolled_to_keeps_clear_of_the_header() {
        let row = Rect::from_min_size(Pos2::new(0.0, 100.0), Vec2::new(50.0, TABLE_ROW));
        let r = with_header(row);
        assert_eq!(r.top(), 100.0 - TABLE_HEADER);
        assert_eq!(r.bottom(), row.bottom());
    }

    #[test]
    fn a_table_too_narrow_gives_fill_columns_nothing() {
        let cols = [col(Width::Fixed(80.0)), col(Width::Fill(1.0))];
        let spans = column_spans(&cols, 50.0, 10.0);
        assert_eq!(spans, vec![(0.0, 80.0), (90.0, 0.0)]);
        assert!(column_spans(&[], 100.0, 10.0).is_empty());
    }

    #[test]
    fn a_slider_value_lands_on_a_step_inside_its_range() {
        let r = 0.0..=45.0;
        assert_eq!(snap(1.3, &r, 0.5), 1.5);
        assert_eq!(snap(1.2, &r, 0.5), 1.0);
        assert_eq!(snap(-3.0, &r, 0.5), 0.0);
        assert_eq!(snap(99.0, &r, 0.5), 45.0);
        assert_eq!(snap(f32::NAN, &r, 0.5), 0.0);
        // Steps count from the range's start.
        assert_eq!(snap(51.0, &(50.0..=250.0), 5.0), 50.0);
        assert_eq!(snap(53.0, &(50.0..=250.0), 5.0), 55.0);
        // Many small steps add up to an exact figure.
        let mut v = 0.0;
        for _ in 0..7 {
            v = snap(v + 0.5, &r, 0.5);
        }
        assert_eq!(v, 3.5);
    }
}
