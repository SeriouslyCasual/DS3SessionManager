//! A block to egui shapes, laid out with the window's theme, fonts and
//! icons, without any window: an egui context of its own that is only
//! ever asked for shapes.
//!
//! One line per player (the default; mockup A of the design brief), every
//! field in its own column, aligned across the rows:
//!
//! ```text
//! | icon | lead name [marks] | other name | SL 120 | ping |
//! ```
//!
//! Two lines per player (mockup D):
//!
//! ```text
//! | icon | lead name [marks]               | ping |
//! |      | other name · SL 120             |      |
//! ```
//!
//! Alert lines (mockup G) close the block, as wide as the panel. The
//! columns have fixed widths (the name width setting), so a name or a
//! figure that changes never changes the size; a column no row has data
//! for is left out.
//!
//! Text is laid out at the picture's own pixels per point and every edge
//! sits on a whole pixel, so the picture is crisp at any scale.

use super::super::icons::{self, Icon};
use super::super::rows::{PingTone, Side};
use super::super::theme;
use super::block::{Block, Mark, Row};
use crate::config::{OverlayFont, OverlayLayout, OverlayLook, OverlayNameWidth, OverlayTheme};
use eframe::egui::text::{LayoutJob, TextFormat, TextWrapping};
use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontFamily, FontId, Galley, Pos2, Rect, Vec2,
};
use std::sync::{Arc, OnceLock};

// ---------------------------------------------------------------------------
// Layout numbers, in points at 100 %
// ---------------------------------------------------------------------------

/// The panel's corner radius.
const RADIUS: f32 = 8.0;
/// Space between the panel's left and right edges and what it holds.
const PAD_X: f32 = 10.0;
/// Space between the panel's top and bottom edges and what it holds.
const PAD_Y: f32 = 6.0;
/// Space between two columns.
const GAP: f32 = 10.0;
/// Names and texts.
const TEXT_SIZE: f32 = 14.0;
/// A player's line (one-line layout).
const ROW_H: f32 = 24.0;
/// The side icon.
const ICON: f32 = 16.0;
/// The side bar that may stand in for the icon: its width (its height is
/// [`ICON`]).
const SIDE_BAR: f32 = 3.0;
/// The level ("SL 120"), number face.
const LEVEL_SIZE: f32 = 15.0;
/// The ping, strong number face.
const PING_SIZE: f32 = 18.0;
/// The widest level and ping the columns are sized for.
const LEVEL_WIDEST: &str = "SL 802";
const PING_WIDEST: &str = "9999";
/// Two-line layout: the first line (name, ping), the second (other name,
/// level) and the space between two players.
const LINE1_H: f32 = 22.0;
const LINE2_H: f32 = 17.0;
const PLAYER_GAP: f32 = 3.0;
/// The second line's text, and its level in the number face (a size up:
/// the condensed face looks smaller at the same size).
const LINE2_SIZE: f32 = 12.0;
const LINE2_LEVEL_SIZE: f32 = 13.0;
/// What separates the second line's parts.
const SEPARATOR: &str = " · ";
/// A mark after a name, the space before the first and between two.
const MARK: f32 = 15.0;
const MARK_LEAD: f32 = 6.0;
const MARK_GAP: f32 = 3.0;
/// An alert line: its height, the space above the first one, the bar at
/// its left edge, its icon and the space between icon and text.
const ALERT_H: f32 = 24.0;
const ALERT_TOP: f32 = 4.0;
const ALERT_BAR: f32 = 3.0;
const ALERT_ICON: f32 = 15.0;
const ALERT_ICON_GAP: f32 = 8.0;
/// The alert line's background: its colour at this strength over the
/// panel.
const ALERT_TINT: f32 = 0.14;
/// The narrowest panel that holds alert lines.
const ALERT_MIN_W: f32 = 260.0;
/// The status line (shown while alone): text size, line height, widest.
const STATUS_SIZE: f32 = 13.0;
const STATUS_H: f32 = 20.0;
const STATUS_MAX_W: f32 = 360.0;
/// Below this panel opacity, texts and icons get a dark outline.
const OUTLINE_BELOW: f32 = 0.35;
/// The outline's colour.
const OUTLINE: Color32 = Color32::from_black_alpha(200);
/// Capital height as a share of the font size: text is centred on its
/// capitals, so faces of different sizes sit level in a line.
const CAP: f32 = 0.7;
/// The side of the square the shapes are laid out in (far larger than any
/// block).
const SPACE: f32 = 8192.0;
/// Segments of a quarter circle where an alert line follows the panel's
/// corner.
const ARC_STEPS: usize = 8;

/// The family of Windows' own UI face (Segoe UI), with the window's faces
/// as fallbacks.
const SYSTEM_FAMILY: &str = "overlay-system";
const SYSTEM_FACE: &str = "overlay-segoe";

// ---------------------------------------------------------------------------
// The painter
// ---------------------------------------------------------------------------

/// What one block looks like: its size in pixels and the shapes to fill.
///
/// `textures` must be handed to the rasterizer's texture store (in the
/// order the blocks were painted), never dropped: the meshes of later
/// blocks refer to the font atlas it builds up.
pub struct Painted {
    pub size: [u32; 2],
    pub primitives: Vec<egui::ClippedPrimitive>,
    pub textures: egui::TexturesDelta,
    pub pixels_per_point: f32,
}

/// Lays blocks out. Holds the egui context (fonts, style); make one and
/// keep it: each new one loads the fonts again.
pub struct Painter {
    ctx: egui::Context,
    /// Windows' own UI face was found ([`OverlayFont::System`]).
    system: bool,
}

impl Default for Painter {
    fn default() -> Self {
        Self::new()
    }
}

impl Painter {
    pub fn new() -> Self {
        let ctx = egui::Context::default();
        theme::install(&ctx);
        let system = add_system_face(&ctx);
        Painter { ctx, system }
    }

    /// Lay `block` out for `look` at `pixels_per_point`: the block's
    /// top-left corner at the origin, `size` the tight size in pixels.
    pub fn paint(&mut self, block: &Block, look: &OverlayLook, pixels_per_point: f32) -> Painted {
        let ppp = if pixels_per_point.is_finite() && pixels_per_point > 0.0 {
            pixels_per_point
        } else {
            1.0
        };
        if block.is_empty() {
            return Painted {
                size: [0, 0],
                primitives: Vec::new(),
                textures: egui::TexturesDelta::default(),
                pixels_per_point: ppp,
            };
        }
        // The viewport's pixels per point is what egui lays text out at
        // (zoom stays 1): glyphs are rasterized at the picture's scale.
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::splat(SPACE))),
            viewports: std::iter::once((
                egui::ViewportId::ROOT,
                egui::ViewportInfo {
                    native_pixels_per_point: Some(ppp),
                    ..Default::default()
                },
            ))
            .collect(),
            ..Default::default()
        };
        let style = Style::of(look, self.system);
        let mut size = Vec2::ZERO;
        let mut out = self.ctx.run_ui(input, |ui| {
            let pen = Pen {
                painter: ui.painter(),
                ppp,
                outline: look.opacity() < OUTLINE_BELOW,
            };
            size = draw(&pen, block, look, &style);
        });
        let primitives = self
            .ctx
            .tessellate(std::mem::take(&mut out.shapes), out.pixels_per_point);
        let px = |v: f32| (v * ppp).round().max(0.0) as u32;
        Painted {
            size: [px(size.x), px(size.y)],
            primitives,
            textures: std::mem::take(&mut out.textures_delta),
            pixels_per_point: ppp,
        }
    }
}

/// Add the family [`SYSTEM_FAMILY`]: Segoe UI first, then the window's
/// text face and its fallbacks. False when this PC lacks Segoe UI.
fn add_system_face(ctx: &egui::Context) -> bool {
    static SEGOE: OnceLock<Option<&'static [u8]>> = OnceLock::new();
    let bytes = *SEGOE.get_or_init(|| {
        let dir = std::env::var_os("WINDIR")
            .map_or_else(|| "C:\\Windows".into(), std::path::PathBuf::from)
            .join("Fonts");
        theme::map_file(&dir.join("segoeui.ttf"))
    });
    let Some(bytes) = bytes else {
        return false;
    };
    let mut defs = ctx.fonts(|f| f.definitions().clone());
    let mut family = vec![SYSTEM_FACE.to_owned()];
    family.extend(
        defs.families
            .get(&FontFamily::Proportional)
            .cloned()
            .unwrap_or_default(),
    );
    defs.font_data
        .insert(SYSTEM_FACE.into(), Arc::new(FontData::from_static(bytes)));
    defs.families
        .insert(FontFamily::Name(SYSTEM_FAMILY.into()), family);
    ctx.set_fonts(defs);
    true
}

// ---------------------------------------------------------------------------
// Colours and faces
// ---------------------------------------------------------------------------

/// The colours of one look: the theme's, with the single colours set over
/// them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Colors {
    pub(super) panel: Color32,
    pub(super) text: Color32,
    pub(super) muted: Color32,
    pub(super) ping: Color32,
    pub(super) warm: Color32,
    pub(super) bad: Color32,
}

impl Colors {
    pub(super) fn of(look: &OverlayLook) -> Self {
        let rgb = |v: u32| Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8);
        let mut c = match look.theme {
            OverlayTheme::Ember => Colors {
                panel: theme::PANEL,
                text: theme::TEXT,
                muted: theme::MUTED,
                ping: theme::TEXT,
                warm: theme::WARN,
                bad: theme::BAD,
            },
            OverlayTheme::Neutral => Colors {
                panel: rgb(0x1E1E1E),
                text: Color32::WHITE,
                muted: rgb(0xA8A8A8),
                ping: Color32::WHITE,
                warm: theme::WARN,
                bad: theme::BAD,
            },
            OverlayTheme::Contrast => Colors {
                panel: Color32::BLACK,
                text: Color32::WHITE,
                muted: rgb(0xD0D0D0),
                ping: Color32::WHITE,
                warm: rgb(0xFFC83D),
                bad: rgb(0xFF5A4D),
            },
        };
        for (slot, set) in [
            (&mut c.panel, &look.color_panel),
            (&mut c.text, &look.color_text),
            (&mut c.muted, &look.color_muted),
            (&mut c.ping, &look.color_ping),
            (&mut c.warm, &look.color_ping_warm),
            (&mut c.bad, &look.color_ping_bad),
        ] {
            if let Some(color) = set.as_deref().and_then(parse_color) {
                *slot = color;
            }
        }
        c
    }

    fn ping(&self, tone: PingTone) -> Color32 {
        match tone {
            PingTone::Neutral => self.ping,
            PingTone::Warm => self.warm,
            PingTone::Bad => self.bad,
        }
    }
}

/// A colour written `"#RRGGBB"` (any case, the `#` optional). `None` for
/// anything else.
pub(super) fn parse_color(text: &str) -> Option<Color32> {
    let hex = text.trim();
    let hex = hex.strip_prefix('#').unwrap_or(hex);
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let v = u32::from_str_radix(hex, 16).ok()?;
    Some(Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8))
}

/// Everything a block is drawn with, besides the layout numbers.
struct Style {
    colors: Colors,
    /// Names and texts.
    text: FontId,
    /// The second line of the two-line layout.
    small: FontId,
    status: FontId,
    level: FontId,
    small_level: FontId,
    ping: FontId,
    /// The two name columns' widths.
    lead_w: f32,
    other_w: f32,
    /// The panel's opacity, 0 to 1.
    opacity: f32,
}

impl Style {
    fn of(look: &OverlayLook, system: bool) -> Self {
        let face = |size: f32| match look.font {
            OverlayFont::Inter => theme::text(size),
            OverlayFont::Condensed => theme::number(size),
            OverlayFont::System if system => {
                FontId::new(size, FontFamily::Name(SYSTEM_FAMILY.into()))
            }
            OverlayFont::System => theme::text(size),
        };
        let (lead_w, other_w) = match look.name_width {
            OverlayNameWidth::Narrow => (110.0, 90.0),
            OverlayNameWidth::Normal => (150.0, 118.0),
            OverlayNameWidth::Wide => (200.0, 160.0),
        };
        Style {
            colors: Colors::of(look),
            text: face(TEXT_SIZE),
            small: face(LINE2_SIZE),
            status: face(STATUS_SIZE),
            level: theme::number(LEVEL_SIZE),
            small_level: theme::number(LINE2_LEVEL_SIZE),
            ping: theme::number_strong(PING_SIZE),
            lead_w,
            other_w,
            opacity: look.opacity(),
        }
    }
}

// ---------------------------------------------------------------------------
// Drawing primitives
// ---------------------------------------------------------------------------

/// Draws onto the frame's painter, on whole pixels, with the outline when
/// the panel is too faint to carry the text.
struct Pen<'a> {
    painter: &'a egui::Painter,
    ppp: f32,
    outline: bool,
}

/// A figure laid out one character at a time: every digit takes the
/// widest digit's room (as `parts::number` draws them), so figures line
/// up and a changing one does not shift.
struct Figure {
    /// Each character's galley and its left edge.
    glyphs: Vec<(f32, Arc<Galley>)>,
    width: f32,
}

impl Pen<'_> {
    /// `v` on the nearest whole pixel.
    fn snap(&self, v: f32) -> f32 {
        (v * self.ppp).round() / self.ppp
    }

    /// `v` up to a whole pixel (a size).
    fn ceil(&self, v: f32) -> f32 {
        (v * self.ppp - 1e-3).ceil().max(0.0) / self.ppp
    }

    /// The outline's offsets: one pixel in the eight directions.
    fn offsets(&self) -> [Vec2; 8] {
        let d = 1.0 / self.ppp;
        [
            Vec2::new(-d, -d),
            Vec2::new(0.0, -d),
            Vec2::new(d, -d),
            Vec2::new(-d, 0.0),
            Vec2::new(d, 0.0),
            Vec2::new(-d, d),
            Vec2::new(0.0, d),
            Vec2::new(d, d),
        ]
    }

    /// `text` on one line, cut with "…" to `max` points wide.
    fn line(&self, text: &str, font: &FontId, max: f32) -> Arc<Galley> {
        let mut job = LayoutJob::single_section(
            text.to_owned(),
            TextFormat::simple(font.clone(), Color32::PLACEHOLDER),
        );
        job.wrap = TextWrapping::truncate_at_width(max.max(0.0));
        job.break_on_newline = false;
        self.painter.layout_job(job)
    }

    /// Draw `galley` from `x`, its capitals centred on `mid`.
    fn text(&self, x: f32, mid: f32, galley: &Arc<Galley>, color: Color32) {
        if galley.is_empty() {
            return;
        }
        let size = galley
            .job
            .sections
            .first()
            .map_or(TEXT_SIZE, |s| s.format.font_id.size);
        let pos = Pos2::new(
            self.snap(x),
            self.snap(mid + CAP * size / 2.0 - baseline(galley)),
        );
        if self.outline {
            for d in self.offsets() {
                self.painter
                    .galley_with_override_text_color(pos + d, galley.clone(), OUTLINE);
            }
        }
        self.painter.galley(pos, galley.clone(), color);
    }

    /// `icon` in a `size` square from `x`, centred on `mid`.
    fn icon(&self, x: f32, mid: f32, size: f32, icon: Icon, color: Color32) {
        let rect = Rect::from_min_size(
            Pos2::new(self.snap(x), self.snap(mid - size / 2.0)),
            Vec2::splat(size),
        );
        if self.outline {
            for d in self.offsets() {
                icons::paint(self.painter, rect.translate(d), icon, OUTLINE);
            }
        }
        icons::paint(self.painter, rect, icon, color);
    }

    /// A filled rectangle (the side bar), outlined like an icon.
    fn bar(&self, rect: Rect, color: Color32) {
        let rect = Rect::from_min_max(
            Pos2::new(self.snap(rect.min.x), self.snap(rect.min.y)),
            Pos2::new(self.snap(rect.max.x), self.snap(rect.max.y)),
        );
        if self.outline {
            self.painter
                .rect_filled(rect.expand(1.0 / self.ppp), CornerRadius::ZERO, OUTLINE);
        }
        self.painter.rect_filled(rect, CornerRadius::ZERO, color);
    }

    /// How wide [`Self::figure`] lays `text` out.
    fn figure_width(&self, text: &str, font: &FontId) -> f32 {
        self.painter.fonts_mut(|f| {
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

    fn figure(&self, text: &str, font: &FontId) -> Figure {
        let (cell, widths): (f32, Vec<f32>) = self.painter.fonts_mut(|f| {
            let cell = ('0'..='9')
                .map(|d| f.glyph_width(font, d))
                .fold(0.0, f32::max);
            (cell, text.chars().map(|c| f.glyph_width(font, c)).collect())
        });
        let mut glyphs = Vec::with_capacity(widths.len());
        let mut x = 0.0;
        for (c, w) in text.chars().zip(widths) {
            let advance = if c.is_ascii_digit() { cell } else { w };
            if !c.is_whitespace() {
                let galley = self.line(c.encode_utf8(&mut [0; 4]), font, f32::INFINITY);
                glyphs.push((x + (advance - w) / 2.0, galley));
            }
            x += advance;
        }
        Figure { glyphs, width: x }
    }

    /// Draw `figure` from `x`, centred on `mid`.
    fn draw_figure(&self, x: f32, mid: f32, figure: &Figure, color: Color32) {
        for (dx, galley) in &figure.glyphs {
            self.text(x + dx, mid, galley, color);
        }
    }
}

/// How far below a galley's top its first line's baseline lies.
fn baseline(galley: &Galley) -> f32 {
    galley
        .rows
        .first()
        .and_then(|r| r.row.glyphs.first().map(|g| r.pos.y + g.pos.y))
        .unwrap_or(galley.size().y * 0.8)
}

/// The room `n` marks take after a name.
fn marks_width(n: usize) -> f32 {
    if n == 0 {
        0.0
    } else {
        MARK_LEAD + n as f32 * MARK + (n - 1) as f32 * MARK_GAP
    }
}

fn mark_look(mark: Mark, colors: &Colors) -> (Icon, Color32) {
    match mark {
        Mark::Alert => (Icon::Alert, colors.bad),
        Mark::Blocked => (Icon::Block, colors.bad),
        Mark::Unstable => (Icon::Wave, colors.warm),
    }
}

// ---------------------------------------------------------------------------
// What a row shows
// ---------------------------------------------------------------------------

/// The lead and the other name of a row that is not connecting: a row with
/// only one of the two has it as the lead.
fn names(row: &Row, steam_first: bool) -> (Option<&str>, Option<&str>) {
    let character = row.character.as_deref().filter(|s| !s.is_empty());
    let steam = Some(row.steam.as_str()).filter(|s| !s.is_empty());
    let (first, second) = if steam_first {
        (steam, character)
    } else {
        (character, steam)
    };
    match (first, second) {
        (None, second) => (second, None),
        pair => pair,
    }
}

/// The figures of a row that is not connecting.
fn level(row: &Row) -> Option<String> {
    row.level
        .filter(|_| !row.connecting)
        .map(|l| format!("SL {l}"))
}

fn ping(row: &Row) -> Option<String> {
    row.ping.filter(|_| !row.connecting).map(|p| p.to_string())
}

/// The side icon or bar from `x`, centred on `mid`.
fn side_mark(pen: &Pen, x: f32, mid: f32, row: &Row, look: &OverlayLook, colors: &Colors) {
    let color = if row.connecting {
        colors.muted
    } else {
        row.side.map_or(colors.muted, Side::color)
    };
    if look.side_bar {
        let min = Pos2::new(x, mid - ICON / 2.0);
        pen.bar(Rect::from_min_size(min, Vec2::new(SIDE_BAR, ICON)), color);
    } else {
        let icon = if row.connecting {
            Icon::Dots
        } else {
            row.side.map_or(Icon::User, Side::icon)
        };
        pen.icon(x, mid, ICON, icon, color);
    }
}

/// A name cut to leave room for its marks in `width`, then the marks.
#[allow(clippy::too_many_arguments)]
fn name_with_marks(
    pen: &Pen,
    x: f32,
    mid: f32,
    width: f32,
    text: &str,
    color: Color32,
    marks: &[Mark],
    style: &Style,
) {
    let galley = pen.line(text, &style.text, width - marks_width(marks.len()));
    pen.text(x, mid, &galley, color);
    let mut mx = if galley.is_empty() {
        x
    } else {
        x + galley.size().x + MARK_LEAD
    };
    for &mark in marks {
        let (icon, color) = mark_look(mark, &style.colors);
        pen.icon(mx, mid, MARK, icon, color);
        mx += MARK + MARK_GAP;
    }
}

// ---------------------------------------------------------------------------
// The block
// ---------------------------------------------------------------------------

/// The columns present, each with its width; left to right.
#[derive(Clone, Copy, Debug, Default)]
struct Columns {
    icon: Option<f32>,
    lead: Option<f32>,
    other: Option<f32>,
    level: Option<f32>,
    ping: Option<f32>,
}

impl Columns {
    fn width(&self) -> f32 {
        let widths = [self.icon, self.lead, self.other, self.level, self.ping];
        let present: Vec<f32> = widths.into_iter().flatten().collect();
        present.iter().sum::<f32>() + GAP * present.len().saturating_sub(1) as f32
    }
}

/// What the panel holds above the alert lines.
enum Body {
    One(Columns),
    Two {
        columns: Columns,
        /// Some row has a second line: every player takes both lines.
        second: bool,
    },
    Status(Arc<Galley>),
    None,
}

/// Lay out and draw `block`; returns its size in points (whole pixels).
fn draw(pen: &Pen, block: &Block, look: &OverlayLook, style: &Style) -> Vec2 {
    let colors = &style.colors;
    let rows = &block.rows;
    let body = if !rows.is_empty() {
        match look.layout {
            OverlayLayout::One => Body::One(one_line_columns(pen, rows, look, style)),
            OverlayLayout::Two => two_line_columns(pen, rows, look, style),
        }
    } else if let Some(status) = &block.status {
        Body::Status(pen.line(status, &style.status, STATUS_MAX_W))
    } else {
        Body::None
    };
    let (body_w, body_h) = match &body {
        Body::One(c) => (c.width(), rows.len() as f32 * ROW_H),
        Body::Two { columns, second } => {
            let player = LINE1_H + if *second { LINE2_H } else { 0.0 };
            let n = rows.len() as f32;
            (columns.width(), n * player + (n - 1.0) * PLAYER_GAP)
        }
        Body::Status(g) => (g.size().x, STATUS_H),
        Body::None => (0.0, 0.0),
    };
    let alerts = block.alerts.len() as f32 * ALERT_H;
    let has_body = !matches!(body, Body::None);
    let mut width = if has_body { body_w + 2.0 * PAD_X } else { 0.0 };
    if !block.alerts.is_empty() {
        width = width.max(ALERT_MIN_W);
    }
    let height = match (has_body, block.alerts.is_empty()) {
        (true, true) => PAD_Y + body_h + PAD_Y,
        (true, false) => PAD_Y + body_h + ALERT_TOP + alerts,
        (false, _) => alerts,
    };
    let size = Vec2::new(pen.ceil(width), pen.ceil(height));
    let panel = Rect::from_min_size(Pos2::ZERO, size);

    if style.opacity > 0.0 {
        pen.painter.rect_filled(
            panel,
            CornerRadius::same(RADIUS as u8),
            colors.panel.gamma_multiply(style.opacity),
        );
    }

    match &body {
        Body::One(c) => {
            for (i, row) in rows.iter().enumerate() {
                let top = PAD_Y + i as f32 * ROW_H;
                one_line_row(pen, top, size.x, c, row, look, style);
            }
        }
        Body::Two { columns, second } => {
            let player = LINE1_H + if *second { LINE2_H } else { 0.0 } + PLAYER_GAP;
            for (i, row) in rows.iter().enumerate() {
                let top = PAD_Y + i as f32 * player;
                two_line_row(pen, top, size.x, columns, row, look, style);
            }
        }
        Body::Status(g) => pen.text(PAD_X, PAD_Y + STATUS_H / 2.0, g, colors.muted),
        Body::None => {}
    }

    // The alert lines, from the panel's foot up.
    let outline = panel_outline(panel);
    let tint = ALERT_TINT * (style.opacity / OUTLINE_BELOW).min(1.0);
    let n = block.alerts.len();
    for (i, alert) in block.alerts.iter().enumerate() {
        let top = pen.snap(size.y - (n - i) as f32 * ALERT_H);
        let bottom = pen.snap(size.y - (n - i - 1) as f32 * ALERT_H);
        let line = Rect::from_min_max(Pos2::new(0.0, top), Pos2::new(size.x, bottom));
        let color = if alert.bad { colors.bad } else { colors.warm };
        if tint > 0.0 {
            fill(pen, clip(&outline, line), color.gamma_multiply(tint));
        }
        let bar = Rect::from_min_max(line.min, Pos2::new(pen.snap(ALERT_BAR), line.max.y));
        fill(pen, clip(&outline, bar), color);
        let mid = line.center().y;
        pen.icon(PAD_X, mid, ALERT_ICON, Icon::Alert, color);
        let x = PAD_X + ALERT_ICON + ALERT_ICON_GAP;
        let galley = pen.line(&alert.text, &style.text, size.x - x - PAD_X);
        pen.text(x, mid, &galley, colors.text);
    }
    size
}

/// The one-line layout's columns: a column no row has data for is left
/// out.
fn one_line_columns(pen: &Pen, rows: &[Row], look: &OverlayLook, style: &Style) -> Columns {
    let mut lead = false;
    let mut other = false;
    let mut level_w: Option<f32> = None;
    let mut ping_w: Option<f32> = None;
    for row in rows {
        if row.connecting {
            lead = true;
            other |= !row.steam.is_empty();
            continue;
        }
        let (l, o) = names(row, look.steam_first);
        lead |= l.is_some() || !row.marks.is_empty();
        other |= o.is_some();
        if let Some(text) = level(row) {
            let w = pen.figure_width(&text, &style.level);
            level_w = Some(level_w.unwrap_or(0.0).max(w));
        }
        if let Some(text) = ping(row) {
            let w = pen.figure_width(&text, &style.ping);
            ping_w = Some(ping_w.unwrap_or(0.0).max(w));
        }
    }
    Columns {
        icon: look
            .show_icon
            .then_some(if look.side_bar { SIDE_BAR } else { ICON }),
        lead: lead.then_some(style.lead_w),
        other: other.then_some(style.other_w),
        level: level_w.map(|w| w.max(pen.figure_width(LEVEL_WIDEST, &style.level))),
        ping: ping_w.map(|w| w.max(pen.figure_width(PING_WIDEST, &style.ping))),
    }
}

/// The two-line layout's columns: icon, the names (both widths together),
/// ping.
fn two_line_columns(pen: &Pen, rows: &[Row], look: &OverlayLook, style: &Style) -> Body {
    let mut name = false;
    let mut second = false;
    let mut ping_w: Option<f32> = None;
    for row in rows {
        if row.connecting {
            name = true;
            continue;
        }
        let (l, o) = names(row, look.steam_first);
        let line2 = o.is_some() || level(row).is_some();
        name |= l.is_some() || !row.marks.is_empty() || line2;
        second |= line2;
        if let Some(text) = ping(row) {
            let w = pen.figure_width(&text, &style.ping);
            ping_w = Some(ping_w.unwrap_or(0.0).max(w));
        }
    }
    Body::Two {
        columns: Columns {
            icon: look
                .show_icon
                .then_some(if look.side_bar { SIDE_BAR } else { ICON }),
            lead: name.then_some(style.lead_w + style.other_w),
            ping: ping_w.map(|w| w.max(pen.figure_width(PING_WIDEST, &style.ping))),
            ..Columns::default()
        },
        second,
    }
}

/// The ping figure, right-aligned to `right`.
fn ping_figure(pen: &Pen, right: f32, mid: f32, row: &Row, style: &Style) {
    if let Some(text) = ping(row) {
        let figure = pen.figure(&text, &style.ping);
        let color = style.colors.ping(row.ping_tone);
        pen.draw_figure(right - figure.width, mid, &figure, color);
    }
}

fn one_line_row(
    pen: &Pen,
    top: f32,
    panel_w: f32,
    columns: &Columns,
    row: &Row,
    look: &OverlayLook,
    style: &Style,
) {
    let colors = &style.colors;
    let mid = top + ROW_H / 2.0;
    let (lead, other, lead_color) = if row.connecting {
        let steam = Some(row.steam.as_str()).filter(|s| !s.is_empty());
        (Some("Connecting"), steam, colors.muted)
    } else {
        let (l, o) = names(row, look.steam_first);
        (l, o, colors.text)
    };
    let mut x = PAD_X;
    if let Some(w) = columns.icon {
        side_mark(pen, x, mid, row, look, colors);
        x += w + GAP;
    }
    if let Some(w) = columns.lead {
        let marks: &[Mark] = if row.connecting { &[] } else { &row.marks };
        name_with_marks(pen, x, mid, w, lead.unwrap_or(""), lead_color, marks, style);
        x += w + GAP;
    }
    if let Some(w) = columns.other {
        if let Some(text) = other {
            let galley = pen.line(text, &style.text, w);
            pen.text(x, mid, &galley, colors.muted);
        }
        x += w + GAP;
    }
    if columns.level.is_some()
        && let Some(text) = level(row)
    {
        let figure = pen.figure(&text, &style.level);
        pen.draw_figure(x, mid, &figure, colors.muted);
    }
    if columns.ping.is_some() {
        ping_figure(pen, panel_w - PAD_X, mid, row, style);
    }
}

fn two_line_row(
    pen: &Pen,
    top: f32,
    panel_w: f32,
    columns: &Columns,
    row: &Row,
    look: &OverlayLook,
    style: &Style,
) {
    let colors = &style.colors;
    let mid = top + LINE1_H / 2.0;
    let mut x = PAD_X;
    if let Some(w) = columns.icon {
        side_mark(pen, x, mid, row, look, colors);
        x += w + GAP;
    }
    if let Some(w) = columns.lead {
        if row.connecting {
            let text = if row.steam.is_empty() {
                "Connecting".to_owned()
            } else {
                format!("{}{SEPARATOR}connecting", row.steam)
            };
            let galley = pen.line(&text, &style.text, w);
            pen.text(x, mid, &galley, colors.muted);
        } else {
            let (lead, other) = names(row, look.steam_first);
            name_with_marks(
                pen,
                x,
                mid,
                w,
                lead.unwrap_or(""),
                colors.text,
                &row.marks,
                style,
            );
            second_line(pen, x, top + LINE1_H + LINE2_H / 2.0, w, other, row, style);
        }
    }
    if columns.ping.is_some() {
        ping_figure(pen, panel_w - PAD_X, mid, row, style);
    }
}

/// "OTHERNAME · SL 120", muted, the name cut so the level always shows.
fn second_line(
    pen: &Pen,
    x: f32,
    mid: f32,
    width: f32,
    other: Option<&str>,
    row: &Row,
    style: &Style,
) {
    let muted = style.colors.muted;
    let figure = level(row).map(|t| pen.figure(&t, &style.small_level));
    match (other, figure) {
        (Some(name), Some(figure)) => {
            let sep = pen.line(SEPARATOR, &style.small, f32::INFINITY);
            let room = width - sep.size().x - figure.width;
            let galley = pen.line(name, &style.small, room);
            pen.text(x, mid, &galley, muted);
            let sx = x + galley.size().x;
            pen.text(sx, mid, &sep, muted);
            pen.draw_figure(sx + sep.size().x, mid, &figure, muted);
        }
        (Some(name), None) => {
            let galley = pen.line(name, &style.small, width);
            pen.text(x, mid, &galley, muted);
        }
        (None, Some(figure)) => pen.draw_figure(x, mid, &figure, muted),
        (None, None) => {}
    }
}

/// The panel's rounded outline as a convex polygon, clockwise.
fn panel_outline(panel: Rect) -> Vec<Pos2> {
    let r = RADIUS.min(panel.width() / 2.0).min(panel.height() / 2.0);
    let corners = [
        (Pos2::new(panel.max.x - r, panel.min.y + r), -90.0_f32),
        (Pos2::new(panel.max.x - r, panel.max.y - r), 0.0),
        (Pos2::new(panel.min.x + r, panel.max.y - r), 90.0),
        (Pos2::new(panel.min.x + r, panel.min.y + r), 180.0),
    ];
    let mut points = Vec::with_capacity(4 * (ARC_STEPS + 1));
    for (centre, start) in corners {
        for i in 0..=ARC_STEPS {
            let a = (start + 90.0 * i as f32 / ARC_STEPS as f32).to_radians();
            points.push(centre + r * Vec2::new(a.cos(), a.sin()));
        }
    }
    points
}

/// The part of the convex polygon `poly` inside `rect` (Sutherland and
/// Hodgman's clipping, one edge of `rect` at a time).
fn clip(poly: &[Pos2], rect: Rect) -> Vec<Pos2> {
    let mut out = poly.to_vec();
    let edges = [
        (0, rect.min.x, true),
        (0, rect.max.x, false),
        (1, rect.min.y, true),
        (1, rect.max.y, false),
    ];
    for (axis, bound, above) in edges {
        let inside = |p: Pos2| {
            if above {
                p[axis] >= bound
            } else {
                p[axis] <= bound
            }
        };
        let cut = |a: Pos2, b: Pos2| {
            let t = (bound - a[axis]) / (b[axis] - a[axis]);
            a + (b - a) * t
        };
        let input = std::mem::take(&mut out);
        for (i, &cur) in input.iter().enumerate() {
            let prev = input[(i + input.len() - 1) % input.len()];
            match (inside(prev), inside(cur)) {
                (true, true) => out.push(cur),
                (true, false) => out.push(cut(prev, cur)),
                (false, true) => {
                    out.push(cut(prev, cur));
                    out.push(cur);
                }
                (false, false) => {}
            }
        }
    }
    // A point on a cut edge can come twice; the tessellator wants none
    // twice in a row.
    out.dedup_by(|a, b| a.distance(*b) < 1e-3);
    if out.len() > 1 && out[0].distance(out[out.len() - 1]) < 1e-3 {
        out.pop();
    }
    out
}

fn fill(pen: &Pen, points: Vec<Pos2>, color: Color32) {
    if points.len() >= 3 {
        pen.painter.add(egui::Shape::convex_polygon(
            points,
            color,
            egui::Stroke::NONE,
        ));
    }
}

// ---------------------------------------------------------------------------
// A sample, for review pictures
// ---------------------------------------------------------------------------

/// A representative block with invented players: a host, a white phantom,
/// an invader with an alert mark and a warm ping, a blue phantom with an
/// unstable mark and a bad ping, a player still connecting, one alert line.
#[cfg(test)]
pub fn sample() -> Block {
    use super::block::AlertLine;
    let player = |key: u64, side: Side, character: &str, steam: &str, level: u32, ping: u32| Row {
        key,
        side: Some(side),
        character: Some(character.to_owned()),
        steam: steam.to_owned(),
        level: Some(level),
        ping: Some(ping),
        ping_tone: PingTone::Neutral,
        marks: Vec::new(),
        connecting: false,
    };
    let host = player(1, Side::Host, "Ashen Wren", "hollowfern", 120, 38);
    let white = player(2, Side::White, "Sir Galvan", "galvan_77", 118, 64);
    let invader = Row {
        ping_tone: PingTone::Warm,
        marks: vec![Mark::Alert],
        ..player(3, Side::Invader, "Morrow the Grey", "duskmaw", 121, 182)
    };
    let blue = Row {
        ping_tone: PingTone::Bad,
        marks: vec![Mark::Unstable],
        ..player(4, Side::Blue, "Ysolde", "brightveil", 119, 310)
    };
    let connecting = Row {
        key: 5,
        side: None,
        character: None,
        steam: "nightwick".to_owned(),
        level: None,
        ping: None,
        ping_tone: PingTone::Neutral,
        marks: Vec::new(),
        connecting: true,
    };
    Block {
        rows: vec![host, white, invader, blue, connecting],
        alerts: vec![AlertLine {
            bad: true,
            text: "Invalid stats: Morrow the Grey".to_owned(),
        }],
        status: None,
    }
}

#[cfg(test)]
mod tests {
    use super::super::block::AlertLine;
    use super::*;

    /// Paint and drop the texture delta (it is fed to nothing here).
    fn paint(p: &mut Painter, block: &Block, look: &OverlayLook, ppp: f32) -> Painted {
        let mut out = p.paint(block, look, ppp);
        out.textures.clear();
        out
    }

    fn size(p: &mut Painter, block: &Block, look: &OverlayLook) -> [u32; 2] {
        paint(p, block, look, 1.0).size
    }

    fn vertex_colors(painted: &Painted) -> Vec<Color32> {
        painted
            .primitives
            .iter()
            .filter_map(|p| match &p.primitive {
                egui::epaint::Primitive::Mesh(m) => Some(m.vertices.iter().map(|v| v.color)),
                _ => None,
            })
            .flatten()
            .collect()
    }

    fn without_alerts() -> Block {
        Block {
            alerts: Vec::new(),
            ..sample()
        }
    }

    #[test]
    fn an_empty_block_paints_nothing() {
        let mut p = Painter::new();
        let out = paint(&mut p, &Block::default(), &OverlayLook::default(), 1.0);
        assert_eq!(out.size, [0, 0]);
        assert!(out.primitives.is_empty());
    }

    #[test]
    fn the_size_is_deterministic() {
        let look = OverlayLook::default();
        let mut p = Painter::new();
        let a = paint(&mut p, &sample(), &look, 1.0);
        let b = paint(&mut p, &sample(), &look, 1.0);
        let c = paint(&mut Painter::new(), &sample(), &look, 1.0);
        assert_eq!(a.size, b.size);
        assert_eq!(a.size, c.size);
        assert_eq!(vertex_colors(&a), vertex_colors(&b));
        assert!(a.size[0] > 0 && a.size[1] > 0);
    }

    #[test]
    fn a_column_without_data_is_left_out() {
        let look = OverlayLook::default();
        let mut p = Painter::new();
        let full = size(&mut p, &sample(), &look);
        let mut block = sample();
        for row in &mut block.rows {
            row.level = None;
        }
        let no_level = size(&mut p, &block, &look);
        assert!(no_level[0] < full[0], "{no_level:?} {full:?}");
        assert_eq!(no_level[1], full[1]);
        for row in &mut block.rows {
            row.steam.clear();
        }
        let one_name = size(&mut p, &block, &look);
        assert!(one_name[0] + 100 < no_level[0], "{one_name:?} {no_level:?}");
        let no_icon = OverlayLook {
            show_icon: false,
            ..OverlayLook::default()
        };
        assert!(size(&mut p, &sample(), &no_icon)[0] < full[0]);
    }

    #[test]
    fn the_name_width_setting_orders_the_widths() {
        let mut p = Painter::new();
        let width = |p: &mut Painter, name_width| {
            let look = OverlayLook {
                name_width,
                ..OverlayLook::default()
            };
            size(p, &sample(), &look)[0]
        };
        let narrow = width(&mut p, OverlayNameWidth::Narrow);
        let normal = width(&mut p, OverlayNameWidth::Normal);
        let wide = width(&mut p, OverlayNameWidth::Wide);
        assert!(narrow < normal && normal < wide, "{narrow} {normal} {wide}");
    }

    #[test]
    fn two_lines_are_narrower_and_taller() {
        let mut p = Painter::new();
        let one = size(&mut p, &sample(), &OverlayLook::default());
        let two_look = OverlayLook {
            layout: OverlayLayout::Two,
            ..OverlayLook::default()
        };
        let two = size(&mut p, &sample(), &two_look);
        assert!(two[0] < one[0] && two[1] > one[1], "{one:?} {two:?}");
    }

    #[test]
    fn long_names_and_marks_do_not_widen_the_panel() {
        let mut p = Painter::new();
        for layout in [OverlayLayout::One, OverlayLayout::Two] {
            let look = OverlayLook {
                layout,
                ..OverlayLook::default()
            };
            let plain = size(&mut p, &sample(), &look);
            let mut block = sample();
            block.rows[0].character = Some("W".repeat(200));
            block.rows[1].steam = "m".repeat(200);
            for row in &mut block.rows {
                row.marks = vec![Mark::Alert, Mark::Blocked, Mark::Unstable];
            }
            assert_eq!(size(&mut p, &block, &look), plain, "{layout:?}");
        }
    }

    #[test]
    fn alerts_add_height_and_nothing_else() {
        let look = OverlayLook::default();
        let mut p = Painter::new();
        let bare = size(&mut p, &without_alerts(), &look);
        let one = size(&mut p, &sample(), &look);
        let mut block = sample();
        block.alerts.push(AlertLine {
            bad: false,
            text: "Several players stalled together".to_owned(),
        });
        let two = size(&mut p, &block, &look);
        assert_eq!(bare[0], one[0]);
        assert_eq!(one[0], two[0]);
        assert_eq!(one[1] - bare[1], (ALERT_TOP + ALERT_H - PAD_Y) as u32);
        assert_eq!(two[1] - one[1], ALERT_H as u32);
    }

    #[test]
    fn alerts_alone_and_the_status_line_alone_have_a_sensible_size() {
        let look = OverlayLook::default();
        let mut p = Painter::new();
        let alerts = Block {
            alerts: sample().alerts,
            ..Block::default()
        };
        assert_eq!(
            size(&mut p, &alerts, &look),
            [ALERT_MIN_W as u32, ALERT_H as u32]
        );
        let status = Block {
            status: Some("No session · connection steady".to_owned()),
            ..Block::default()
        };
        let s = size(&mut p, &status, &look);
        assert_eq!(s[1], (PAD_Y * 2.0 + STATUS_H) as u32);
        let widest = (STATUS_MAX_W + 2.0 * PAD_X) as u32;
        assert!(s[0] > 100 && s[0] <= widest, "{s:?}");
        let long = Block {
            status: Some("x".repeat(500)),
            ..Block::default()
        };
        assert!(size(&mut p, &long, &look)[0] <= widest);
    }

    #[test]
    fn a_connecting_player_alone_is_drawn() {
        let block = Block {
            rows: vec![sample().rows[4].clone()],
            ..Block::default()
        };
        let mut p = Painter::new();
        for layout in [OverlayLayout::One, OverlayLayout::Two] {
            let look = OverlayLook {
                layout,
                ..OverlayLook::default()
            };
            let out = paint(&mut p, &block, &look, 1.0);
            assert!(out.size[0] > 0 && !out.primitives.is_empty());
        }
    }

    #[test]
    fn the_size_follows_the_scale() {
        let look = OverlayLook::default();
        let mut p = Painter::new();
        let one = paint(&mut p, &sample(), &look, 1.0).size;
        let two = paint(&mut p, &sample(), &look, 2.0).size;
        let odd = paint(&mut p, &sample(), &look, 1.25).size;
        for i in 0..2 {
            assert!(two[i].abs_diff(2 * one[i]) <= 2, "{one:?} {two:?}");
            let expect = (one[i] as f32 * 1.25).round() as u32;
            assert!(odd[i].abs_diff(expect) <= 2, "{one:?} {odd:?}");
        }
    }

    /// No vertex in the panel's colour (any strength) at opacity 0; some at
    /// 70 %.
    #[test]
    fn opacity_zero_draws_no_panel() {
        let panel = theme::PANEL;
        let is_panel = |c: &Color32| {
            let [r, g, b, a] = c.to_srgba_unmultiplied();
            a > 16
                && r.abs_diff(panel.r()) <= 3
                && g.abs_diff(panel.g()) <= 3
                && b.abs_diff(panel.b()) <= 3
        };
        let mut p = Painter::new();
        let seen = |p: &mut Painter, opacity_percent| {
            let look = OverlayLook {
                opacity_percent,
                ..OverlayLook::default()
            };
            vertex_colors(&paint(p, &without_alerts(), &look, 1.0))
                .iter()
                .any(is_panel)
        };
        assert!(seen(&mut p, 70));
        assert!(!seen(&mut p, 0));
    }

    #[test]
    fn low_opacity_outlines_the_text() {
        let mut p = Painter::new();
        let count = |p: &mut Painter, opacity_percent| {
            let look = OverlayLook {
                opacity_percent,
                ..OverlayLook::default()
            };
            let out = paint(p, &sample(), &look, 1.0);
            (out.size, vertex_colors(&out).len())
        };
        let (solid_size, solid) = count(&mut p, 70);
        let (faint_size, faint) = count(&mut p, 20);
        assert_eq!(solid_size, faint_size);
        assert!(faint > solid * 4, "{solid} {faint}");
    }

    #[test]
    fn every_face_lays_out() {
        let mut p = Painter::new();
        for font in [
            OverlayFont::Inter,
            OverlayFont::Condensed,
            OverlayFont::System,
        ] {
            let look = OverlayLook {
                font,
                ..OverlayLook::default()
            };
            assert!(size(&mut p, &sample(), &look)[0] > 0, "{font:?}");
        }
    }

    #[test]
    fn colours_parse() {
        let red = Some(Color32::from_rgb(0xFF, 0, 0));
        assert_eq!(parse_color("#FF0000"), red);
        assert_eq!(parse_color("ff0000"), red);
        assert_eq!(parse_color("#fF0000"), red);
        assert_eq!(
            parse_color("#211e1a"),
            Some(Color32::from_rgb(0x21, 0x1E, 0x1A))
        );
        for bad in [
            "", "#", "#FF00", "#FF00000", "#GG0000", "red", "##FF0000", "+FF000",
        ] {
            assert_eq!(parse_color(bad), None, "{bad}");
        }
    }

    #[test]
    fn every_theme_resolves_and_overrides_win() {
        let of = |theme| {
            Colors::of(&OverlayLook {
                theme,
                ..OverlayLook::default()
            })
        };
        let ember = of(OverlayTheme::Ember);
        let neutral = of(OverlayTheme::Neutral);
        let contrast = of(OverlayTheme::Contrast);
        assert_eq!(ember.panel, theme::PANEL);
        assert_eq!(ember.text, theme::TEXT);
        assert_eq!(neutral.panel, Color32::from_rgb(0x1E, 0x1E, 0x1E));
        assert_eq!(contrast.panel, Color32::BLACK);
        assert_eq!(contrast.bad, Color32::from_rgb(0xFF, 0x5A, 0x4D));
        assert_ne!(ember, neutral);
        assert_ne!(neutral, contrast);

        let look = OverlayLook {
            theme: OverlayTheme::Contrast,
            color_text: Some("#00ff00".to_owned()),
            color_ping_bad: Some("123456".to_owned()),
            color_muted: Some("not a colour".to_owned()),
            ..OverlayLook::default()
        };
        let c = Colors::of(&look);
        assert_eq!(c.text, Color32::from_rgb(0, 0xFF, 0));
        assert_eq!(c.bad, Color32::from_rgb(0x12, 0x34, 0x56));
        assert_eq!(c.muted, contrast.muted);
        assert_eq!(c.panel, contrast.panel);
        assert_eq!(c.ping(PingTone::Bad), c.bad);
        assert_eq!(c.ping(PingTone::Warm), contrast.warm);
    }

    #[test]
    fn the_lead_name_follows_the_setting() {
        let row = &sample().rows[0];
        assert_eq!(names(row, false), (Some("Ashen Wren"), Some("hollowfern")));
        assert_eq!(names(row, true), (Some("hollowfern"), Some("Ashen Wren")));
        let only_steam = Row {
            character: None,
            ..row.clone()
        };
        assert_eq!(names(&only_steam, false), (Some("hollowfern"), None));
        let only_character = Row {
            steam: String::new(),
            ..row.clone()
        };
        assert_eq!(names(&only_character, true), (Some("Ashen Wren"), None));
    }

    #[test]
    fn clipping_keeps_the_part_inside() {
        let panel = Rect::from_min_size(Pos2::ZERO, Vec2::new(100.0, 50.0));
        let outline = panel_outline(panel);
        // A strip away from the corners stays a rectangle.
        let mid = Rect::from_min_max(Pos2::new(0.0, 20.0), Pos2::new(100.0, 30.0));
        let strip = clip(&outline, mid);
        assert_eq!(strip.len(), 4, "{strip:?}");
        // The foot follows the corners: no point outside the rounding.
        let foot = Rect::from_min_max(Pos2::new(0.0, 26.0), Pos2::new(3.0, 50.0));
        let bar = clip(&outline, foot);
        assert!(bar.len() > 4);
        let centre = Pos2::new(RADIUS, 50.0 - RADIUS);
        for p in bar.iter().filter(|p| p.y > centre.y) {
            assert!(p.distance(centre) <= RADIUS + 1e-3, "{p:?}");
        }
    }

    /// Writes the sample as pictures to look at:
    /// `target/overlay-sample-{one,two}.bmp` at 100 % and
    /// `-{one,two}-faint.bmp` (opacity 20 %), and `-one-2x.bmp`.
    /// `cargo test --locked overlay::paint::tests::sample_pictures --
    /// --ignored`
    #[test]
    #[ignore]
    fn sample_pictures() {
        use super::super::raster::{self, Canvas, Textures};
        let mut p = Painter::new();
        let mut textures = Textures::default();
        let cases = [
            ("one", OverlayLayout::One, 70, 1.0),
            ("two", OverlayLayout::Two, 70, 1.0),
            ("one-faint", OverlayLayout::One, 20, 1.0),
            ("two-faint", OverlayLayout::Two, 20, 1.0),
            ("one-2x", OverlayLayout::One, 70, 2.0),
        ];
        for (name, layout, opacity_percent, ppp) in cases {
            let look = OverlayLook {
                layout,
                opacity_percent,
                ..OverlayLook::default()
            };
            let mut out = p.paint(&sample(), &look, ppp);
            textures.take(&mut out.textures);
            let mut canvas = Canvas::new(out.size[0], out.size[1]);
            raster::draw(
                &mut canvas,
                &out.primitives,
                &textures,
                out.pixels_per_point,
            );
            let path = format!(
                "{}/target/overlay-sample-{name}.bmp",
                env!("CARGO_MANIFEST_DIR")
            );
            std::fs::write(&path, canvas.to_bmp([140, 135, 118])).unwrap();
        }
    }

    /// Prints how long one paint of the sample takes (after the first,
    /// which loads the fonts). `cargo test --release --locked
    /// overlay::paint::tests::paint_time -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn paint_time() {
        let mut p = Painter::new();
        for layout in [OverlayLayout::One, OverlayLayout::Two] {
            let look = OverlayLook {
                layout,
                ..OverlayLook::default()
            };
            let _ = paint(&mut p, &sample(), &look, 1.0);
            let runs = 200;
            let start = std::time::Instant::now();
            for _ in 0..runs {
                let _ = paint(&mut p, &sample(), &look, 1.0);
            }
            let each = start.elapsed() / runs;
            let out = paint(&mut p, &sample(), &look, 1.0);
            println!(
                "{layout:?}: {each:?} per paint, size {:?}, {} vertices",
                out.size,
                vertex_colors(&out).len()
            );
        }
    }
}
