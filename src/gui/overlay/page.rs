//! The Settings page's Overlay category: the switch, a preview of the
//! overlay drawn by its own renderer, and every setting of its look.
//!
//! The page changes `settings.window.overlay` and nothing else (but for
//! "Turn on borderless"); the window saves the file and reconfigures the
//! real overlay at each change. So a value that moves while it is held (a
//! slider, a number dragged, a colour picked) is kept here until it is let
//! go and written then: the preview follows it at once, the real overlay
//! and the file follow on release. A change by the keyboard or a click is
//! written at once.
//!
//! The preview is redrawn only when the look or the screen's scale
//! changed, never per frame. Its players are invented here, so it exists
//! in every build, and they carry what this build can know: without the
//! game reader only Steam names, pings and marks.

use super::super::parts::{self, ButtonKind};
use super::super::rows::{PingTone, Side};
use super::super::settings::{self, SIZE_LINE};
use super::super::theme;
use super::super::winframe;
use super::Renderer;
use super::block::{AlertLine, Block, Mark, Row};
use super::model;
use super::paint::Colors;
use super::raster::Canvas;
use crate::config::{
    OverlayCorner, OverlayFont, OverlayLayout, OverlayLook, OverlayNameWidth, OverlayOrder,
    OverlayTheme, Settings,
};
use eframe::egui::{self, Align, Color32, Layout, Pos2, Rect, Sense, Stroke, Ui, Vec2};

/// This build reads the game: characters, levels and sides exist.
const GAME: bool = cfg!(feature = "game");

/// Width kept at a row's right for its control (as the other categories,
/// `settings.rs`).
const CONTROL: f32 = 200.0;
/// Space above and below a row's text (as `settings.rs`).
const ROW_PAD: f32 = 11.0;
/// The preview's margin around the overlay's picture, points.
const SCENE_PAD: f32 = 20.0;
/// The most of the page's height the pinned preview's scene takes.
const PINNED_PART: f32 = 0.42;
/// The least height of the preview's scene.
const SCENE_MIN_H: f32 = 120.0;
/// Width of a ping limit's number field.
const LIMIT_W: f32 = 76.0;
/// Width of the figure field beside a slider.
const FIGURE_W: f32 = 68.0;
/// Width of a profile name field.
const NAME_W: f32 = 132.0;
/// One cell of the colour grid.
const COLOR_CELL: f32 = 200.0;
/// The longest profile name, in characters.
pub const NAME_MAX: usize = 32;
/// Saved profile names longer than this end in "…" in the dropdown.
const NAME_SHOWN: usize = 18;
/// The first line of a profile as text.
pub const PROFILE_HEAD: &str = "# ds3sm overlay profile";

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

/// What the category remembers between frames.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct State {
    /// The advanced rows are shown.
    advanced: bool,
    /// A value being held (dragged), not yet written to the settings.
    held: Option<Held>,
    /// The profile name typed, and the saved profile chosen in the list.
    name: String,
    picked: Option<String>,
    /// The answer to the last profile action: where it shows, its text,
    /// and whether it is a warning.
    note: Option<(NoteAt, String, bool)>,
    /// The preview's renderer and pictures.
    preview: Preview,
}

/// A held value: a slider or number with its figure, or a colour.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Held {
    Knob(Knob, f32),
    Color(Slot, [u8; 3]),
}

/// The row a profile action's answer shows under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NoteAt {
    Save,
    Saved,
    Share,
    Reset,
}

/// The numeric settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Knob {
    OffsetX,
    OffsetY,
    Scale,
    Opacity,
    AlertSeconds,
    Warm,
    Bad,
}

impl Knob {
    /// Its value in `look`, as written there.
    fn get(self, look: &OverlayLook) -> f32 {
        match self {
            Knob::OffsetX => look.offset_x,
            Knob::OffsetY => look.offset_y,
            Knob::Scale => look.scale_percent as f32,
            Knob::Opacity => look.opacity_percent as f32,
            Knob::AlertSeconds => look.alert_seconds as f32,
            Knob::Warm => look.ping_warm_ms as f32,
            Knob::Bad => look.ping_bad_ms as f32,
        }
    }

    fn set(self, look: &mut OverlayLook, v: f32) {
        let whole = v.round().max(0.0) as u32;
        match self {
            Knob::OffsetX => look.offset_x = v,
            Knob::OffsetY => look.offset_y = v,
            Knob::Scale => look.scale_percent = whole,
            Knob::Opacity => look.opacity_percent = whole,
            Knob::AlertSeconds => look.alert_seconds = whole,
            Knob::Warm => {
                look.ping_warm_ms = whole;
                // The bad limit is never below the warm one.
                look.ping_bad_ms = look.ping_bad_ms.max(whole);
            }
            Knob::Bad => look.ping_bad_ms = whole,
        }
    }

    /// A slider's range and step.
    fn range(self) -> (std::ops::RangeInclusive<f32>, f32) {
        match self {
            Knob::OffsetX | Knob::OffsetY => (0.0..=OverlayLook::OFFSET_MAX, 0.5),
            Knob::Scale => (
                OverlayLook::SCALE_MIN as f32..=OverlayLook::SCALE_MAX as f32,
                5.0,
            ),
            Knob::Opacity => (0.0..=100.0, 5.0),
            Knob::AlertSeconds => (
                OverlayLook::ALERT_S_MIN as f32..=OverlayLook::ALERT_S_MAX as f32,
                1.0,
            ),
            Knob::Warm => (1.0..=2000.0, 1.0),
            Knob::Bad => (1.0..=5000.0, 1.0),
        }
    }

    /// A slider's figure field: its decimals, how far a dragged pixel
    /// moves it, and its unit.
    fn figure(self) -> (usize, f64, &'static str) {
        match self {
            Knob::OffsetX | Knob::OffsetY => (1, 0.1, " %"),
            Knob::Scale | Knob::Opacity => (0, 1.0, " %"),
            Knob::AlertSeconds => (0, 0.1, " s"),
            Knob::Warm | Knob::Bad => (0, 1.0, " ms"),
        }
    }
}

/// The colours that can be set over the theme's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot {
    Panel,
    Text,
    Muted,
    Ping,
    Warm,
    Bad,
}

/// The colours in the grid's order, with their names.
const SLOTS: [(Slot, &str); 6] = [
    (Slot::Panel, "Panel"),
    (Slot::Text, "Text"),
    (Slot::Muted, "Muted text"),
    (Slot::Ping, "Ping"),
    (Slot::Warm, "Ping warm"),
    (Slot::Bad, "Ping bad"),
];

impl Slot {
    fn field(self, look: &mut OverlayLook) -> &mut Option<String> {
        match self {
            Slot::Panel => &mut look.color_panel,
            Slot::Text => &mut look.color_text,
            Slot::Muted => &mut look.color_muted,
            Slot::Ping => &mut look.color_ping,
            Slot::Warm => &mut look.color_ping_warm,
            Slot::Bad => &mut look.color_ping_bad,
        }
    }

    /// Its colour in `colors`.
    fn of(self, colors: &Colors) -> Color32 {
        match self {
            Slot::Panel => colors.panel,
            Slot::Text => colors.text,
            Slot::Muted => colors.muted,
            Slot::Ping => colors.ping,
            Slot::Warm => colors.warm,
            Slot::Bad => colors.bad,
        }
    }
}

/// `look` with the held value in it: what the preview shows.
fn live(look: &OverlayLook, held: Option<Held>) -> OverlayLook {
    let mut look = look.clone();
    match held {
        Some(Held::Knob(knob, v)) => knob.set(&mut look, v),
        Some(Held::Color(slot, rgb)) => *slot.field(&mut look) = Some(hex(rgb)),
        None => {}
    }
    look
}

/// What one frame of a control means for its setting, given whether it is
/// held now, whether its value changed this frame, the value, and the value
/// that was held before (if this control was held): the value to keep
/// holding, and the value to write.
///
/// While held, a moved value is kept, not written. Let go, a value that was
/// held is written; a change without holding (keyboard, a click that ends
/// in the same frame) is written at once.
fn settle<T: Copy>(held: bool, changed: bool, value: T, was: Option<T>) -> (Option<T>, Option<T>) {
    let touched = changed || was.is_some();
    match (held, touched) {
        (_, false) => (None, None),
        (true, true) => (Some(value), None),
        (false, true) => (None, Some(value)),
    }
}

impl State {
    /// The held figure of `knob`.
    fn knob(&self, knob: Knob) -> Option<f32> {
        match self.held {
            Some(Held::Knob(k, v)) if k == knob => Some(v),
            _ => None,
        }
    }

    /// The held colour of `slot`.
    fn color(&self, slot: Slot) -> Option<[u8; 3]> {
        match self.held {
            Some(Held::Color(s, rgb)) if s == slot => Some(rgb),
            _ => None,
        }
    }

    /// Let the preview's renderer and pictures go (a second egui context,
    /// a font atlas, textures): the category is no longer on screen. The
    /// next look at it draws them again.
    pub fn forget_preview(&mut self) {
        self.preview = Preview::default();
    }

    /// Take what [`settle`] said for one control: hold `keep`, or stop
    /// holding when this control was the one held (`mine`).
    fn hold(&mut self, keep: Option<Held>, mine: bool) {
        match keep {
            Some(h) => self.held = Some(h),
            None if mine => self.held = None,
            None => {}
        }
    }
}

// ---------------------------------------------------------------------------
// The preview's cache
// ---------------------------------------------------------------------------

/// The renderer and the preview's pictures. Not part of the page's state
/// as compared or copied: every two are equal, and a copy starts empty
/// (it is drawn again when needed).
#[derive(Default)]
struct Preview {
    renderer: Option<Renderer>,
    /// The overlay with players, and the status line alone (when on).
    main: Option<Picture>,
    alone: Option<Picture>,
    /// What the pictures were drawn from: the look and the window's pixels
    /// per point.
    drawn: Option<(OverlayLook, u32)>,
}

/// A picture in the window: its texture and its size in pixels.
struct Picture {
    texture: egui::TextureHandle,
    size: [u32; 2],
}

impl Clone for Preview {
    fn clone(&self) -> Self {
        Preview::default()
    }
}

impl PartialEq for Preview {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl std::fmt::Debug for Preview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Preview")
            .field("drawn", &self.drawn.is_some())
            .finish_non_exhaustive()
    }
}

impl Preview {
    /// Draw the pictures again if `look` or `ppp` changed since the last
    /// time.
    fn refresh(&mut self, ctx: &egui::Context, look: &OverlayLook, ppp: f32) {
        let key = (look.clone(), ppp.to_bits());
        if self.drawn.as_ref() == Some(&key) {
            return;
        }
        let renderer = self.renderer.get_or_insert_with(Renderer::new);
        let at = ppp * look.scale();
        let canvas = renderer.render(&preview_block(look, GAME), look, at);
        self.main = picture(ctx, "overlay-preview", &canvas, self.main.take());
        self.alone = if look.status_line {
            let canvas = renderer.render(&alone_block(), look, at);
            picture(ctx, "overlay-preview-alone", &canvas, self.alone.take())
        } else {
            None
        };
        self.drawn = Some(key);
    }
}

/// `canvas` as a texture, reusing `old`'s. `None` for an empty canvas.
fn picture(
    ctx: &egui::Context,
    name: &str,
    canvas: &Canvas,
    old: Option<Picture>,
) -> Option<Picture> {
    let size = [canvas.width(), canvas.height()];
    if size[0] == 0 || size[1] == 0 {
        return None;
    }
    let image = egui::ColorImage::new([size[0] as usize, size[1] as usize], colors(canvas));
    let options = egui::TextureOptions::LINEAR;
    let texture = match old {
        Some(mut p) => {
            p.texture.set(image, options);
            p.texture
        }
        None => ctx.load_texture(name, image, options),
    };
    Some(Picture { texture, size })
}

/// The canvas's pixels (premultiplied `0xAARRGGBB`) as egui colours.
fn colors(canvas: &Canvas) -> Vec<Color32> {
    canvas
        .pixels()
        .iter()
        .map(|p| {
            let [a, r, g, b] = p.to_be_bytes();
            Color32::from_rgba_premultiplied(r, g, b, a)
        })
        .collect()
}

// ---------------------------------------------------------------------------
// The preview's players
// ---------------------------------------------------------------------------

/// An invented player before the settings blank anything.
struct Player {
    key: u64,
    side: Option<Side>,
    character: Option<&'static str>,
    steam: &'static str,
    level: Option<u32>,
    ping: Option<u32>,
    marks: Vec<Mark>,
    connecting: bool,
}

/// The invented players in the Session page's order: a host, a white
/// phantom, an invader, a blue phantom, one still connecting. `game`: the
/// build reads the game; without it there are no characters, levels or
/// sides, and only the marks the network gives.
fn players(game: bool) -> Vec<Player> {
    let p = |key, side, character, steam, level, ping: u32, marks: Vec<Mark>| Player {
        key,
        side: game.then_some(side),
        character: game.then_some(character),
        steam,
        level: game.then_some(level),
        ping: Some(ping),
        marks,
        connecting: false,
    };
    // Something wrong with the invader: invalid stats with the game
    // reader, a block list without it.
    let wrong = if game { Mark::Alert } else { Mark::Blocked };
    vec![
        p(
            1,
            Side::Host,
            "Old Wolf",
            "MurkyHandScythe",
            157,
            42,
            Vec::new(),
        ),
        p(
            2,
            Side::White,
            "TryHardMetaSlave",
            "XBowCrutch",
            125,
            71,
            Vec::new(),
        ),
        p(
            3,
            Side::Invader,
            "PeasantWithSpear",
            "ChaosTheDagger",
            139,
            168,
            vec![wrong],
        ),
        p(
            4,
            Side::Blue,
            "PkcsPro",
            "59fpsNerf",
            125,
            312,
            vec![Mark::Unstable],
        ),
        Player {
            key: 5,
            side: None,
            character: None,
            steam: "JohnDarkSouls",
            level: None,
            ping: None,
            marks: Vec::new(),
            connecting: true,
        },
    ]
}

/// The order group of a player by side, as `model.rs` has it.
fn side_group(p: &Player) -> u8 {
    model::side_rank(p.side, p.connecting)
}

/// A player's line with what `look` hides left blank, as `model.rs` does:
/// never both names away (a name that is alone stays; with both switched
/// off, the one that leads stays).
fn line(p: &Player, look: &OverlayLook) -> Row {
    let character = p.character.map(str::to_owned);
    let steam = p.steam.to_owned();
    let (keep_character, keep_steam) =
        model::kept_names(look, character.is_some(), !steam.is_empty());
    let ping = p.ping.filter(|_| look.show_ping);
    Row {
        key: p.key,
        side: p.side.filter(|_| look.show_icon),
        character: character.filter(|_| keep_character),
        steam: if keep_steam { steam } else { String::new() },
        level: p.level.filter(|_| look.show_level),
        ping,
        ping_tone: ping.map_or(PingTone::Neutral, |ms| model::tone(ms, look.ping_limits())),
        marks: if look.show_marks {
            p.marks.clone()
        } else {
            Vec::new()
        },
        connecting: p.connecting,
    }
}

/// The preview's block: the invented players in `look`'s order with its
/// fields, and an alert line of each class `look` shows (safety first).
fn preview_block(look: &OverlayLook, game: bool) -> Block {
    let mut players = players(game);
    match look.order {
        OverlayOrder::Session => players.sort_by_key(|p| p.connecting),
        OverlayOrder::Side => players.sort_by_key(side_group),
    }
    let mut alerts = Vec::new();
    if look.alerts_safety {
        alerts.push(AlertLine {
            bad: true,
            text: if game {
                "Invalid stats: PeasantWithSpear (ChaosTheDagger)".to_owned()
            } else {
                "Blocked player connected: ChaosTheDagger".to_owned()
            },
        });
    }
    if look.alerts_lag {
        let who = if game {
            "PkcsPro (59fpsNerf)"
        } else {
            "59fpsNerf"
        };
        alerts.push(AlertLine {
            bad: false,
            text: format!("High ping: {who}, 312 ms"),
        });
    }
    Block {
        rows: players.iter().map(|p| line(p, look)).collect(),
        alerts,
        status: None,
    }
}

/// The preview's block for this build: what the real overlay shows while
/// the category is open and there is nobody to list.
pub fn sample(look: &OverlayLook) -> Block {
    preview_block(look, GAME)
}

/// The status line alone, as it shows with no other player.
fn alone_block() -> Block {
    Block {
        rows: Vec::new(),
        alerts: Vec::new(),
        status: Some("No session \u{b7} connection steady".to_owned()),
    }
}

// ---------------------------------------------------------------------------
// Profiles and colours as text
// ---------------------------------------------------------------------------

/// A colour as the settings file writes it: `"#RRGGBB"`, upper case.
fn hex([r, g, b]: [u8; 3]) -> String {
    format!("#{r:02X}{g:02X}{b:02X}")
}

/// A look as a profile's text: the head line, then the look as TOML.
pub fn profile_text(look: &OverlayLook) -> String {
    let body = toml::to_string(look).unwrap_or_default();
    format!("{PROFILE_HEAD}\n{body}")
}

/// The keys an overlay look may have.
fn known_keys() -> Vec<String> {
    let color = Some("#000000".to_owned());
    let every = OverlayLook {
        color_panel: color.clone(),
        color_text: color.clone(),
        color_muted: color.clone(),
        color_ping: color.clone(),
        color_ping_warm: color.clone(),
        color_ping_bad: color,
        ..OverlayLook::default()
    };
    toml::to_string(&every)
        .ok()
        .and_then(|t| toml::from_str::<toml::Table>(&t).ok())
        .map(|t| t.keys().cloned().collect())
        .unwrap_or_default()
}

/// A profile's text back to a look. `None` unless it is TOML with at least
/// one of a look's keys and every value of the right kind. Keys a look
/// does not have are passed over (a profile from a later ds3sm); keys it
/// lacks take their defaults. Figures that are not finite take their
/// defaults too ([`OverlayLook::clean`]).
pub fn parse_profile(text: &str) -> Option<OverlayLook> {
    let text = text.trim_start_matches('\u{feff}');
    let table = toml::from_str::<toml::Table>(text).ok()?;
    let known = known_keys();
    if !table.keys().any(|k| known.contains(k)) {
        return None;
    }
    let mut look = toml::from_str::<OverlayLook>(text).ok()?;
    look.clean();
    Some(look)
}

/// What is wrong with a profile name as typed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameError {
    Empty,
    TooLong,
    /// A tab, a line break or another control character.
    Control,
}

impl NameError {
    fn text(self) -> &'static str {
        match self {
            NameError::Empty => "Type a name first.",
            NameError::TooLong => "A name has at most 32 characters.",
            NameError::Control => "A name can't hold tabs or line breaks.",
        }
    }
}

/// A profile name as typed, trimmed: 1 to [`NAME_MAX`] characters without
/// control characters. Anything else round-trips through the settings
/// file (as a quoted TOML key).
pub fn profile_name(typed: &str) -> Result<String, NameError> {
    let name = typed.trim();
    if name.is_empty() {
        Err(NameError::Empty)
    } else if name.chars().count() > NAME_MAX {
        Err(NameError::TooLong)
    } else if name.chars().any(char::is_control) {
        Err(NameError::Control)
    } else {
        Ok(name.to_owned())
    }
}

/// A saved name as the dropdown shows it: cut with "…" when long.
fn shown_name(name: &str) -> String {
    if name.chars().count() <= NAME_SHOWN {
        name.to_owned()
    } else {
        let cut: String = name.chars().take(NAME_SHOWN - 1).collect();
        format!("{cut}…")
    }
}

// ---------------------------------------------------------------------------
// The game's own fullscreen mode
// ---------------------------------------------------------------------------

/// The note under the switch while ds3sm's borderless window is off. The
/// game's own fullscreen mode can't be told from a window that covers the
/// monitor by looking from outside, so the note goes by the setting alone.
fn fullscreen_note(borderless_on: bool) -> Option<&'static str> {
    (!borderless_on).then_some(
        "In the game's own fullscreen mode the overlay can't be shown. ds3sm's borderless \
         window is off.",
    )
}

// ---------------------------------------------------------------------------
// Rows
// ---------------------------------------------------------------------------

/// A small heading over a group of rows.
fn heading(ui: &mut Ui, text: &str) {
    ui.add_space(theme::GAP_XL);
    ui.label(
        egui::RichText::new(text)
            .font(theme::strong(SIZE_LINE))
            .color(theme::EMBER),
    );
    ui.add_space(theme::GAP_XS);
    rule(ui);
}

/// A line across the page, as under a row.
fn rule(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
    ui.painter().line_segment(
        [rect.left_center(), rect.right_center()],
        Stroke::new(1.0, theme::LINE),
    );
}

/// A muted paragraph between rows.
fn remark(ui: &mut Ui, text: &str) {
    ui.add_space(ROW_PAD);
    ui.add(
        egui::Label::new(
            egui::RichText::new(text)
                .size(SIZE_LINE)
                .color(theme::MUTED),
        )
        .wrap(),
    );
    ui.add_space(ROW_PAD - 4.0);
}

/// A row with a dropdown of `options` for `value`.
fn choice<T: Copy + PartialEq>(
    ui: &mut Ui,
    title: &str,
    text: &str,
    value: &mut T,
    options: &[(T, &str)],
) {
    settings::row(ui, title, text, None, CONTROL, |ui| {
        let names: Vec<&str> = options.iter().map(|(_, n)| *n).collect();
        let mut chosen = options.iter().position(|(v, _)| v == value).unwrap_or(0);
        if parts::dropdown(ui, &mut chosen, &names, title) {
            *value = options[chosen].0;
        }
    });
}

/// A row with a slider for `knob`, written to `look` when let go.
fn slider_row(
    ui: &mut Ui,
    state: &mut State,
    look: &mut OverlayLook,
    knob: Knob,
    title: &str,
    text: &str,
) {
    let was = state.knob(knob);
    let mut value = was.unwrap_or_else(|| knob.get(look));
    let (range, step) = knob.range();
    let (lo, hi) = (*range.start(), *range.end());
    let (decimals, drag, suffix) = knob.figure();
    let mut frame = None;
    settings::row(ui, title, text, None, CONTROL, |ui| {
        let size = Vec2::new(CONTROL, theme::CONTROL_HEIGHT);
        // Left to right, so Tab goes from the slider to its figure.
        ui.allocate_ui_with_layout(size, Layout::left_to_right(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = theme::GAP_S;
            // The slider draws no figure: the field beside it shows it,
            // and takes an exact one typed in (written on Enter or on
            // leaving the field).
            let slider = parts::slider(
                ui,
                &mut value,
                range,
                step,
                CONTROL - FIGURE_W - theme::GAP_S,
                title,
                |_| String::new(),
            );
            let field = ui.add_sized(
                [FIGURE_W, theme::CONTROL_HEIGHT],
                egui::DragValue::new(&mut value)
                    .range(lo..=hi)
                    .speed(drag)
                    .fixed_decimals(decimals)
                    .suffix(suffix)
                    .update_while_editing(false),
            );
            let held = slider.is_pointer_button_down_on()
                || field.dragged()
                || field.is_pointer_button_down_on();
            frame = Some((held, slider.changed() || field.changed()));
            parts::tooltip(field, &format!("{title}: click to type a value"));
        });
    });
    let Some((held, changed)) = frame else {
        return;
    };
    let (keep, write) = settle(held, changed, value, was);
    state.hold(keep.map(|v| Held::Knob(knob, v)), was.is_some());
    if let Some(v) = write {
        knob.set(look, v);
    }
}

/// One of the two ping limits: a number field, written when let go.
fn limit(ui: &mut Ui, state: &mut State, look: &mut OverlayLook, knob: Knob, label: &str) {
    let was = state.knob(knob);
    let mut ms = was.unwrap_or_else(|| knob.get(look)) as u32;
    let (lowest, top) = if knob == Knob::Bad {
        (look.ping_warm_ms.clamp(1, 2000), 5000)
    } else {
        (1, 2000)
    };
    let r = ui.add_sized(
        [LIMIT_W, theme::CONTROL_HEIGHT],
        egui::DragValue::new(&mut ms)
            .range(lowest..=top)
            .speed(1.0)
            .suffix(" ms"),
    );
    let held = r.dragged() || r.is_pointer_button_down_on();
    let changed = r.changed();
    parts::tooltip(r, label);
    let (keep, write) = settle(held, changed, ms as f32, was);
    state.hold(keep.map(|v| Held::Knob(knob, v)), was.is_some());
    if let Some(v) = write {
        knob.set(look, v);
    }
}

/// The colour grid: per colour a button, its name, and "Reset" while it
/// is set over the theme's.
fn color_grid(ui: &mut Ui, state: &mut State, look: &mut OverlayLook) {
    let set = Colors::of(&live(look, state.held));
    let primary_down = ui.input(|i| i.pointer.primary_down());
    ui.add_space(theme::GAP_S);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(theme::GAP_S, theme::GAP_S);
        for (slot, name) in SLOTS {
            let size = Vec2::new(COLOR_CELL, theme::CONTROL_HEIGHT);
            ui.allocate_ui_with_layout(size, Layout::left_to_right(Align::Center), |ui| {
                let before = slot.of(&set);
                let before = [before.r(), before.g(), before.b()];
                let mut rgb = before;
                let was = state.color(slot);
                let r = egui::widgets::color_picker::color_edit_button_srgb(ui, &mut rgb);
                parts::tooltip(r, &format!("{name}: {}", hex(rgb)));
                let (keep, write) = settle(primary_down, rgb != before, rgb, was);
                state.hold(keep.map(|c| Held::Color(slot, c)), was.is_some());
                if let Some(c) = write {
                    *slot.field(look) = Some(hex(c));
                }
                ui.label(egui::RichText::new(name).size(SIZE_LINE).color(theme::TEXT));
                if slot.field(look).is_some() && parts::link(ui, "Reset").clicked() {
                    *slot.field(look) = None;
                    if state.color(slot).is_some() {
                        state.held = None;
                    }
                }
            });
        }
    });
    ui.add_space(ROW_PAD);
    rule(ui);
}

/// The note under one of the profile rows, if the last answer was there.
fn note_at(state: &State, at: NoteAt) -> Option<(String, bool)> {
    state
        .note
        .as_ref()
        .filter(|(a, _, _)| *a == at)
        .map(|(_, text, warn)| (text.clone(), *warn))
}

/// The profile rows: save, the saved ones, copy and paste, reset.
fn profiles(ui: &mut Ui, state: &mut State, settings: &mut Settings) {
    let overlay = &mut settings.window.overlay;
    let mut save = false;
    let note = note_at(state, NoteAt::Save);
    settings::row(
        ui,
        "Save as a profile",
        "Keeps the current look under a name. A name already saved is replaced.",
        note.as_ref().map(|(t, w)| (t.as_str(), *w)),
        CONTROL + 40.0,
        |ui| {
            save = parts::button(ui, ButtonKind::Plain, None, "Save").clicked();
            let field = parts::field(ui, &mut state.name, "Profile name", None, NAME_W);
            save |= field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        },
    );
    if save {
        state.note = Some(match profile_name(&state.name) {
            Ok(name) => {
                let replaced = overlay
                    .profiles
                    .insert(name.clone(), overlay.look.clone())
                    .is_some();
                let text = if replaced {
                    format!("Replaced “{name}”.")
                } else {
                    format!("Saved “{name}”.")
                };
                state.picked = Some(name);
                state.name.clear();
                (NoteAt::Save, text, false)
            }
            Err(e) => (NoteAt::Save, e.text().to_owned(), true),
        });
    }

    let names: Vec<String> = overlay.profiles.keys().cloned().collect();
    let picked = state
        .picked
        .clone()
        .filter(|p| overlay.profiles.contains_key(p))
        .or_else(|| names.first().cloned());
    let note = note_at(state, NoteAt::Saved);
    let note = note.as_ref().map(|(t, w)| (t.as_str(), *w));
    match picked {
        None => settings::row(ui, "Saved profiles", "None yet.", note, 0.0, |_| {}),
        Some(picked) => {
            let (mut load, mut delete) = (false, false);
            let mut chosen = names.iter().position(|n| *n == picked).unwrap_or(0);
            let shown: Vec<String> = names.iter().map(|n| shown_name(n)).collect();
            let shown: Vec<&str> = shown.iter().map(String::as_str).collect();
            let widest = shown
                .iter()
                .map(|s| {
                    ui.painter()
                        .layout_no_wrap((*s).to_owned(), theme::text(theme::SIZE_BODY), theme::TEXT)
                        .size()
                        .x
                })
                .fold(0.0, f32::max);
            // As `parts::dropdown` sizes itself, then the two buttons.
            let control_w = widest
                + 3.0 * theme::GAP_S
                + 16.0
                + parts::button_width(ui, false, "Load")
                + parts::button_width(ui, false, "Delete")
                + 2.0 * theme::GAP_S;
            settings::row(
                ui,
                "Saved profiles",
                "Load one to make it the current look.",
                note,
                control_w,
                |ui| {
                    delete = parts::button(ui, ButtonKind::Danger, None, "Delete").clicked();
                    load = parts::button(ui, ButtonKind::Plain, None, "Load").clicked();
                    if parts::dropdown(ui, &mut chosen, &shown, "Saved profiles") {
                        state.picked = names.get(chosen).cloned();
                    }
                },
            );
            let name = names[chosen].clone();
            if load && let Some(look) = overlay.profiles.get(&name) {
                overlay.look = look.clone();
                state.held = None;
                state.note = Some((NoteAt::Saved, format!("Loaded “{name}”."), false));
            }
            if delete {
                overlay.profiles.remove(&name);
                state.picked = None;
                state.note = Some((NoteAt::Saved, format!("Deleted “{name}”."), false));
            }
        }
    }

    let (mut copy, mut paste) = (false, false);
    let note = note_at(state, NoteAt::Share);
    settings::row(
        ui,
        "Share a profile",
        "Copy puts the current look on the clipboard as a short text. Paste makes such a \
         text the current look.",
        note.as_ref().map(|(t, w)| (t.as_str(), *w)),
        CONTROL + 40.0,
        |ui| {
            paste = parts::button(ui, ButtonKind::Plain, None, "Paste profile").clicked();
            copy = parts::button(ui, ButtonKind::Plain, None, "Copy profile").clicked();
        },
    );
    if copy {
        let text = profile_text(&overlay.look);
        state.note = Some(if winframe::copy_text(&text) {
            (NoteAt::Share, "Copied the current look.".to_owned(), false)
        } else {
            (
                NoteAt::Share,
                "Windows did not let ds3sm use the clipboard.".to_owned(),
                true,
            )
        });
    }
    if paste {
        let look = winframe::clipboard_text().and_then(|t| parse_profile(&t));
        state.note = Some(match look {
            Some(look) => {
                overlay.look = look;
                state.held = None;
                (
                    NoteAt::Share,
                    "Pasted: it is the current look now.".to_owned(),
                    false,
                )
            }
            None => (
                NoteAt::Share,
                "The clipboard holds no overlay profile.".to_owned(),
                true,
            ),
        });
    }

    let mut reset = false;
    let note = note_at(state, NoteAt::Reset);
    settings::row(
        ui,
        "Reset to defaults",
        "Every setting on this page back to its default. The switch and the saved profiles \
         stay.",
        note.as_ref().map(|(t, w)| (t.as_str(), *w)),
        CONTROL,
        |ui| {
            reset = parts::button(ui, ButtonKind::Plain, None, "Reset").clicked();
        },
    );
    if reset {
        overlay.look = OverlayLook::default();
        state.held = None;
        state.note = Some((NoteAt::Reset, "Back to the defaults.".to_owned(), false));
    }
}

// ---------------------------------------------------------------------------
// The preview
// ---------------------------------------------------------------------------

/// The scene's colours: a dusk sky over sand, so the panel's opacity shows.
const SKY: Color32 = Color32::from_rgb(0x55, 0x5E, 0x69);
const GROUND: Color32 = Color32::from_rgb(0x8E, 0x7D, 0x60);
const HAZE: Color32 = Color32::from_rgb(0xB4, 0xA8, 0x92);

/// The colour `t` of the way from `a` to `b`.
fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let m = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8;
    Color32::from_rgb(m(a.r(), b.r()), m(a.g(), b.g()), m(a.b(), b.b()))
}

/// The outline of `rect` with rounded corners.
fn rounded(rect: Rect, radius: f32) -> Vec<Pos2> {
    const STEPS: usize = 6;
    let r = radius.min(rect.width() / 2.0).min(rect.height() / 2.0);
    let corners = [
        (Pos2::new(rect.left() + r, rect.top() + r), 180.0_f32),
        (Pos2::new(rect.right() - r, rect.top() + r), 270.0),
        (Pos2::new(rect.right() - r, rect.bottom() - r), 0.0),
        (Pos2::new(rect.left() + r, rect.bottom() - r), 90.0),
    ];
    let mut out = Vec::with_capacity(4 * (STEPS + 1));
    for (centre, from) in corners {
        for i in 0..=STEPS {
            let a = (from + 90.0 * i as f32 / STEPS as f32).to_radians();
            out.push(centre + r * Vec2::new(a.cos(), a.sin()));
        }
    }
    out
}

/// A stand-in for the game behind the overlay: sky to ground from top to
/// bottom, a little lighter towards the top left.
fn scene(painter: &egui::Painter, rect: Rect) {
    let at = |p: Pos2| {
        let down = (p.y - rect.top()) / rect.height().max(1.0);
        let left = 1.0 - (p.x - rect.left()) / rect.width().max(1.0);
        mix(mix(SKY, GROUND, down), HAZE, 0.25 * left * (1.0 - down))
    };
    let outline = rounded(rect, f32::from(theme::RADIUS_PANEL));
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(rect.center(), at(rect.center()));
    for p in &outline {
        mesh.colored_vertex(*p, at(*p));
    }
    let n = outline.len() as u32;
    for i in 0..n {
        mesh.add_triangle(0, 1 + i, 1 + (i + 1) % n);
    }
    painter.add(mesh);
    painter.rect_stroke(
        rect,
        egui::CornerRadius::same(theme::RADIUS_PANEL),
        Stroke::new(1.0, theme::LINE),
        egui::StrokeKind::Inside,
    );
}

/// The preview: the overlay's picture in its corner of a stand-in scene,
/// the status line under it when that is on, and a line saying what it is.
/// No taller than `max_h`: a picture that would be is scaled down.
fn preview(ui: &mut Ui, state: &mut State, look: &OverlayLook, max_h: f32) {
    let ctx = ui.ctx().clone();
    let ppp = ctx.pixels_per_point();
    state.preview.refresh(&ctx, look, ppp);
    let points = |p: &Picture| Vec2::new(p.size[0] as f32, p.size[1] as f32) / ppp;
    let main = state.preview.main.as_ref().map(|p| (p, points(p)));
    let alone = state.preview.alone.as_ref().map(|p| (p, points(p)));
    let width = ui.available_width();
    let room = (width - 2.0 * SCENE_PAD).max(1.0);
    let widest = main
        .iter()
        .chain(alone.iter())
        .map(|(_, s)| s.x)
        .fold(0.0, f32::max);
    // Drawn at its own size (sharp); scaled down only to fit.
    let fit = if widest > room { room / widest } else { 1.0 };
    let gap = theme::GAP_M;
    let content = |fit: f32| {
        main.map_or(0.0, |(_, s)| s.y * fit) + alone.map_or(0.0, |(_, s)| s.y * fit + gap)
    };
    let tallest = (max_h - 2.0 * SCENE_PAD).max(1.0);
    let fit = if content(fit) > tallest {
        fit * tallest / content(fit)
    } else {
        fit
    };
    let content_h = content(fit);
    let height = (content_h + 2.0 * SCENE_PAD).max(SCENE_MIN_H);

    ui.add_space(ROW_PAD);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    if ui.is_rect_visible(rect) {
        scene(ui.painter(), rect);
        let inner = rect.shrink(SCENE_PAD);
        let right = matches!(
            look.corner,
            OverlayCorner::TopRight | OverlayCorner::BottomRight
        );
        let bottom = matches!(
            look.corner,
            OverlayCorner::BottomLeft | OverlayCorner::BottomRight
        );
        let mut y = if bottom {
            inner.bottom() - content_h
        } else {
            inner.top()
        };
        // On whole pixels, so the picture is not blurred.
        let snap = |v: f32| (v * ppp).round() / ppp;
        let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
        for (p, size) in main.into_iter().chain(alone) {
            let size = size * fit;
            let x = if right {
                inner.right() - size.x
            } else {
                inner.left()
            };
            let r = Rect::from_min_size(Pos2::new(snap(x), snap(y)), size);
            ui.painter().image(p.texture.id(), r, uv, Color32::WHITE);
            y += size.y + gap;
        }
    }
    ui.add_space(theme::GAP_S);
    let words = if look.status_line {
        "A preview with invented players, and the status line as it shows while alone."
    } else {
        "A preview with invented players."
    };
    ui.label(
        egui::RichText::new(words)
            .size(SIZE_LINE)
            .color(theme::MUTED),
    );
}

// ---------------------------------------------------------------------------
// The category
// ---------------------------------------------------------------------------

/// The preview, drawn above the category's scrolling rows so it stays in
/// sight while any of them is changed. Its scene takes at most
/// [`PINNED_PART`] of `page_h`, the height of the page.
pub fn pinned(ui: &mut Ui, state: &mut State, settings: &Settings, page_h: f32) {
    let shown = live(&settings.window.overlay.look, state.held);
    let max_h = (page_h * PINNED_PART).max(SCENE_MIN_H);
    preview(ui, state, &shown, max_h);
    ui.add_space(theme::GAP_S);
    rule(ui);
}

/// Draw the category's rows. `settings` is changed in place.
pub fn show(ui: &mut Ui, state: &mut State, settings: &mut Settings) {
    let note = fullscreen_note(settings.borderless);
    settings::switch_row(
        ui,
        "Show the overlay",
        "A small list of the players over the game, in a window of its own: nothing is added \
         to the game, and it is redrawn only when something on it changes. It needs the game \
         in a borderless or ordinary window, not in the game's own fullscreen mode.",
        note.map(|n| (n, false)),
        &mut settings.window.overlay.enabled,
    );
    if note.is_some() {
        let mut turn_on = false;
        settings::row(
            ui,
            "Borderless game window",
            "Keeps the game borderless on its monitor while ds3sm runs, as under Settings › \
             Game.",
            None,
            CONTROL,
            |ui| {
                turn_on =
                    parts::button(ui, ButtonKind::Plain, None, "Turn on borderless").clicked();
            },
        );
        if turn_on {
            settings.borderless = true;
        }
    }

    let look = &mut settings.window.overlay.look;
    heading(ui, "Layout");
    choice(
        ui,
        "Lines per player",
        "Two lines put the second name and the level under the first, in smaller text.",
        &mut look.layout,
        &[
            (OverlayLayout::One, "One line"),
            (OverlayLayout::Two, "Two lines"),
        ],
    );
    choice(
        ui,
        "Corner",
        "The corner of the game window the list sits in.",
        &mut look.corner,
        &[
            (OverlayCorner::TopLeft, "Top left"),
            (OverlayCorner::TopRight, "Top right"),
            (OverlayCorner::BottomLeft, "Bottom left"),
            (OverlayCorner::BottomRight, "Bottom right"),
        ],
    );
    let (side, end) = match look.corner {
        OverlayCorner::TopLeft => ("left", "top"),
        OverlayCorner::TopRight => ("right", "top"),
        OverlayCorner::BottomLeft => ("left", "bottom"),
        OverlayCorner::BottomRight => ("right", "bottom"),
    };
    slider_row(
        ui,
        state,
        look,
        Knob::OffsetX,
        &format!("Distance from the {side} edge"),
        "In percent of the game window's width.",
    );
    slider_row(
        ui,
        state,
        look,
        Knob::OffsetY,
        &format!("Distance from the {end} edge"),
        "In percent of the game window's height.",
    );
    slider_row(
        ui,
        state,
        look,
        Knob::Scale,
        "Size",
        "Text and icons, on top of Windows' display scaling.",
    );
    slider_row(
        ui,
        state,
        look,
        Knob::Opacity,
        "Panel opacity",
        "How solid the panel behind the list is. Below 35 % the text gets a dark outline \
         instead.",
    );
    choice(
        ui,
        "Name width",
        "The width of the name columns. Longer names end in “…”.",
        &mut look.name_width,
        &[
            (OverlayNameWidth::Narrow, "Narrow"),
            (OverlayNameWidth::Normal, "Normal"),
            (OverlayNameWidth::Wide, "Wide"),
        ],
    );

    heading(ui, "What a line shows");
    if GAME {
        settings::switch_row(
            ui,
            "Side icon",
            "The player's side: host, phantom or invader.",
            None,
            &mut look.show_icon,
        );
        settings::switch_row(
            ui,
            "Character name",
            "The name of the player's character.",
            None,
            &mut look.show_character,
        );
        // Without the game reader the Steam name is a line's only name,
        // and always stays.
        settings::switch_row(
            ui,
            "Steam name",
            "The player's Steam name, muted beside the character's name.",
            None,
            &mut look.show_steam,
        );
        settings::switch_row(
            ui,
            "Level",
            "The soul level, as “SL 120”.",
            None,
            &mut look.show_level,
        );
    }
    settings::switch_row(
        ui,
        "Ping",
        "The typical ping in ms, coloured by the limits under Advanced.",
        None,
        &mut look.show_ping,
    );
    settings::switch_row(
        ui,
        "Marks",
        if GAME {
            "Small signs after a name: something wrong, blocked, an unstable connection."
        } else {
            "Small signs after a name: blocked, an unstable connection."
        },
        None,
        &mut look.show_marks,
    );
    if GAME {
        choice(
            ui,
            "Lead with",
            "Which name comes first on a line.",
            &mut look.steam_first,
            &[(false, "Character name"), (true, "Steam name")],
        );
        settings::switch_row(
            ui,
            "Side as a colour bar",
            "A thin bar in the side's colour instead of the icon.",
            None,
            &mut look.side_bar,
        );
        choice(
            ui,
            "Order",
            "As the Session page keeps each player's number for the hotkeys. By side lists \
             the host, then phantoms, then invaders. Players still connecting come last.",
            &mut look.order,
            &[
                (OverlayOrder::Session, "As the Session page"),
                (OverlayOrder::Side, "By side"),
            ],
        );
    }

    heading(ui, "While alone");
    settings::switch_row(
        ui,
        "Status line",
        "With no other player, one line with the session's state and your connection. Off, \
         nothing is on screen while alone.",
        None,
        &mut look.status_line,
    );

    heading(ui, "Alerts on the overlay");
    settings::switch_row(
        ui,
        "Safety alerts",
        if GAME {
            "A blocked player connected, a player who probably blocked you, invalid stats, an \
             ID that does not match, an invisible player."
        } else {
            "A blocked player connected, a player who probably blocked you."
        },
        None,
        &mut look.alerts_safety,
    );
    settings::switch_row(
        ui,
        "Lag alerts",
        "Several players stalled together, your connection unsteady, a player's ping turning \
         bad.",
        None,
        &mut look.alerts_lag,
    );
    slider_row(
        ui,
        state,
        look,
        Knob::AlertSeconds,
        "Alerts stay for",
        "Then the alert leaves. A mark stays on the player's line while the cause lasts.",
    );
    remark(
        ui,
        "Sounds for alerts are under Settings › Alerts. The key that shows or hides the overlay \
         is under Settings › Hotkeys (“Show or hide the overlay”).",
    );

    // The "Advanced" line, as `settings::advanced` draws it.
    ui.add_space(ROW_PAD);
    let label = if state.advanced {
        "Hide advanced"
    } else {
        "Advanced"
    };
    if parts::link(ui, label).clicked() {
        state.advanced = !state.advanced;
    }
    ui.add_space(ROW_PAD - 4.0);
    if !state.advanced {
        return;
    }
    let limits_w = 2.0 * LIMIT_W + theme::GAP_S;
    settings::row(
        ui,
        "Ping colours",
        "Ping figures turn warm from the first value and bad from the second, in ms.",
        None,
        limits_w,
        |ui| {
            let size = Vec2::new(limits_w, theme::CONTROL_HEIGHT);
            // Left to right, so Tab goes from warm to bad.
            ui.allocate_ui_with_layout(size, Layout::left_to_right(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = theme::GAP_S;
                limit(ui, state, look, Knob::Warm, "Warm from");
                limit(ui, state, look, Knob::Bad, "Bad from");
            });
        },
    );
    choice(
        ui,
        "Typeface",
        "The face of names and texts. Figures keep the number face.",
        &mut look.font,
        &[
            (OverlayFont::Inter, "Inter"),
            (OverlayFont::Condensed, "Condensed"),
            (OverlayFont::System, "Windows' own"),
        ],
    );
    choice(
        ui,
        "Theme",
        "Ember has the colours of ds3sm's window. Neutral is grey and white. High contrast is \
         black and white with strong ping colours.",
        &mut look.theme,
        &[
            (OverlayTheme::Ember, "Ember"),
            (OverlayTheme::Neutral, "Neutral"),
            (OverlayTheme::Contrast, "High contrast"),
        ],
    );
    colors_title(ui);
    color_grid(ui, state, look);
    profiles(ui, state, settings);
}

/// The colour grid's title and line, as a row's.
fn colors_title(ui: &mut Ui) {
    ui.add_space(ROW_PAD);
    ui.label(
        egui::RichText::new("Colours")
            .size(theme::SIZE_BODY)
            .color(theme::TEXT),
    );
    ui.add_space(2.0);
    remark_tight(
        ui,
        "Each colour is set over the theme's. Reset gives the theme's colour back.",
    );
}

/// A muted line without the space of [`remark`].
fn remark_tight(ui: &mut Ui, text: &str) {
    ui.add(
        egui::Label::new(
            egui::RichText::new(text)
                .size(SIZE_LINE)
                .color(theme::MUTED),
        )
        .wrap(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::OverlaySettings;

    #[test]
    fn a_profile_round_trips_as_text() {
        let look = OverlayLook {
            layout: OverlayLayout::Two,
            corner: OverlayCorner::BottomLeft,
            offset_x: 12.5,
            scale_percent: 135,
            opacity_percent: 20,
            steam_first: true,
            show_level: false,
            theme: OverlayTheme::Contrast,
            font: OverlayFont::System,
            color_ping_bad: Some("#FF0000".into()),
            ..OverlayLook::default()
        };
        let text = profile_text(&look);
        assert!(text.starts_with(PROFILE_HEAD));
        assert_eq!(parse_profile(&text), Some(look.clone()));
        // As Windows' clipboard may give it: line breaks of two characters,
        // a byte order mark.
        let windows = format!("\u{feff}{}", text.replace('\n', "\r\n"));
        assert_eq!(parse_profile(&windows), Some(look));
        let plain = OverlayLook::default();
        assert_eq!(parse_profile(&profile_text(&plain)), Some(plain));
    }

    #[test]
    fn garbage_is_no_profile() {
        for text in [
            "",
            "   ",
            "hello",
            "# ds3sm overlay profile",
            "[window]\nrows = \"simple\"",
            "name = \"x\"\nsomething = 3",
            // A key of a look, with a value of the wrong kind.
            "scale_percent = \"big\"",
            "corner = \"middle\"",
            "{ not toml",
        ] {
            assert_eq!(parse_profile(text), None, "{text:?}");
        }
        // One known key is enough; the rest are the defaults.
        let one = parse_profile("opacity_percent = 40").unwrap();
        assert_eq!(one.opacity_percent, 40);
        assert_eq!(one.corner, OverlayCorner::TopRight);
        // A key of a later version is passed over.
        let later = parse_profile("opacity_percent = 40\nglow = true").unwrap();
        assert_eq!(later, one);
    }

    #[test]
    fn a_pasted_figure_that_is_not_finite_takes_its_default() {
        let default = OverlayLook::default();
        let look = parse_profile("offset_x = nan").unwrap();
        assert!(look.offset_x.is_finite() && look.offset_y.is_finite());
        assert_eq!(look, default);
        let look = parse_profile("offset_x = -inf\noffset_y = 80.0").unwrap();
        assert_eq!(look.offset_x, default.offset_x);
        assert_eq!(look.offset_y, OverlayLook::OFFSET_MAX);
    }

    #[test]
    fn profile_names_are_trimmed_and_limited() {
        assert_eq!(profile_name("  Night  "), Ok("Night".into()));
        assert_eq!(profile_name("   "), Err(NameError::Empty));
        assert_eq!(profile_name(&"x".repeat(32)), Ok("x".repeat(32)));
        assert_eq!(profile_name(&"x".repeat(33)), Err(NameError::TooLong));
        // Characters, not bytes.
        assert_eq!(profile_name(&"é".repeat(32)), Ok("é".repeat(32)));
        assert_eq!(profile_name("a\tb"), Err(NameError::Control));
        assert_eq!(profile_name("a\nb"), Err(NameError::Control));
        assert_eq!(shown_name("short"), "short");
        assert_eq!(shown_name(&"y".repeat(30)), format!("{}…", "y".repeat(17)));
    }

    #[test]
    fn odd_profile_names_survive_the_settings_file() {
        let odd: Vec<String> = [
            "a.b",
            "with space",
            "\"quoted\"",
            "back\\slash",
            "[x]",
            "# hash",
            "= equals",
            "ünï cødé",
            "名前",
            "'single'",
            "trailing.",
            "profiles",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .chain(std::iter::once("x".repeat(32)))
        .collect();
        let mut overlay = OverlaySettings::default();
        for (i, name) in odd.iter().enumerate() {
            let name = profile_name(name).unwrap();
            let look = OverlayLook {
                scale_percent: 60 + i as u32,
                ..OverlayLook::default()
            };
            overlay.profiles.insert(name, look);
        }
        let mut settings = Settings::default();
        settings.window.overlay = overlay.clone();
        let text = toml::to_string(&settings).unwrap();
        let back: Settings = toml::from_str(&text).unwrap();
        assert_eq!(back.window.overlay, overlay);
    }

    #[test]
    fn colours_are_written_as_upper_case_hex() {
        assert_eq!(hex([0, 0, 0]), "#000000");
        assert_eq!(hex([0xE0, 0x7b, 0x39]), "#E07B39");
        assert_eq!(hex([255, 255, 255]), "#FFFFFF");
        // As the painter reads them.
        let c = super::super::paint::parse_color(&hex([1, 2, 254])).unwrap();
        assert_eq!(c, Color32::from_rgb(1, 2, 254));
    }

    #[test]
    fn the_preview_follows_the_switches() {
        let full = preview_block(&OverlayLook::default(), true);
        assert_eq!(full.rows.len(), 5);
        assert!(full.rows[4].connecting);
        assert_eq!(full.alerts.len(), 2);
        assert!(full.rows.iter().any(|r| r.side.is_some()));
        assert!(full.rows.iter().any(|r| r.level.is_some()));
        assert!(full.rows.iter().any(|r| !r.marks.is_empty()));
        // Every field off: no icon, level, ping or mark. Of the names, the
        // leading one stays, as on the overlay.
        let none = OverlayLook {
            show_icon: false,
            show_character: false,
            show_steam: false,
            show_level: false,
            show_ping: false,
            show_marks: false,
            ..OverlayLook::default()
        };
        let bare = preview_block(&none, true);
        for r in &bare.rows {
            assert_eq!(r.side, None);
            assert_eq!(r.level, None);
            assert_eq!(r.ping, None);
            assert_eq!(r.ping_tone, PingTone::Neutral);
            assert!(r.marks.is_empty());
        }
        assert_eq!(bare.rows[0].character.as_deref(), Some("Old Wolf"));
        assert_eq!(bare.rows[0].steam, "");
        // The connecting player has only a Steam name, and keeps it.
        assert_eq!(bare.rows[4].steam, "JohnDarkSouls");
        // Steam first, both off: the Steam name stays.
        let steam = OverlayLook {
            steam_first: true,
            ..none.clone()
        };
        let b = preview_block(&steam, true);
        assert_eq!(b.rows[0].character, None);
        assert_eq!(b.rows[0].steam, "MurkyHandScythe");
        // Steam names off: the character's name alone.
        let no_steam = OverlayLook {
            show_steam: false,
            ..OverlayLook::default()
        };
        let row = &preview_block(&no_steam, true).rows[1];
        assert_eq!(
            (row.character.as_deref(), row.steam.as_str()),
            (Some("TryHardMetaSlave"), "")
        );
    }

    #[test]
    fn the_preview_follows_order_limits_and_alerts() {
        let look = OverlayLook::default();
        let keys = |l: &OverlayLook| {
            preview_block(l, true)
                .rows
                .iter()
                .map(|r| r.key)
                .collect::<Vec<_>>()
        };
        assert_eq!(keys(&look), [1, 2, 3, 4, 5]);
        let by_side = OverlayLook {
            order: OverlayOrder::Side,
            ..look.clone()
        };
        // Host, the two phantoms, the invader, the one connecting.
        assert_eq!(keys(&by_side), [1, 2, 4, 3, 5]);
        // The ping colours follow the limits.
        let tones = |l: &OverlayLook| {
            preview_block(l, true)
                .rows
                .iter()
                .map(|r| r.ping_tone)
                .collect::<Vec<_>>()
        };
        use PingTone::{Bad, Neutral, Warm};
        assert_eq!(tones(&look), [Neutral, Neutral, Warm, Bad, Neutral]);
        let strict = OverlayLook {
            ping_warm_ms: 40,
            ping_bad_ms: 100,
            ..look.clone()
        };
        assert_eq!(tones(&strict), [Warm, Warm, Bad, Bad, Neutral]);
        // Alerts: a line per class shown, safety first.
        let alerts = |safety, lag| {
            let l = OverlayLook {
                alerts_safety: safety,
                alerts_lag: lag,
                ..look.clone()
            };
            preview_block(&l, true).alerts
        };
        assert!(alerts(true, true)[0].bad);
        assert!(alerts(false, true)[0].text.starts_with("High ping"));
        assert!(alerts(false, false).is_empty());
    }

    #[test]
    fn without_the_game_reader_the_preview_has_steam_names_and_pings_only() {
        let b = preview_block(&OverlayLook::default(), false);
        assert_eq!(b.rows.len(), 5);
        for r in &b.rows {
            assert_eq!(r.side, None);
            assert_eq!(r.character, None);
            assert_eq!(r.level, None);
            assert!(!r.steam.is_empty());
            assert!(!r.marks.contains(&Mark::Alert));
        }
        assert!(b.alerts[0].text.contains("ChaosTheDagger"));
        // Ordering by side changes nothing without sides.
        let side = OverlayLook {
            order: OverlayOrder::Side,
            ..OverlayLook::default()
        };
        assert_eq!(preview_block(&side, false).rows, b.rows);
        // This build's preview is the one for its features.
        let here = preview_block(&OverlayLook::default(), GAME);
        assert_eq!(here.rows.iter().any(|r| r.level.is_some()), GAME);
        // The status line alone.
        assert!(alone_block().rows.is_empty());
        assert!(alone_block().status.is_some());
    }

    #[test]
    fn a_held_value_is_written_when_let_go() {
        // Untouched: nothing.
        assert_eq!(settle(false, false, 5.0, None), (None, None));
        assert_eq!(settle(true, false, 5.0, None), (None, None));
        // Dragged: held, not written; still held without a move.
        assert_eq!(settle(true, true, 6.0, None), (Some(6.0), None));
        assert_eq!(settle(true, false, 6.0, Some(6.0)), (Some(6.0), None));
        // Let go: written.
        assert_eq!(settle(false, false, 6.0, Some(6.0)), (None, Some(6.0)));
        // By the keyboard: written at once.
        assert_eq!(settle(false, true, 7.0, None), (None, Some(7.0)));
        // The state forgets a hold only for the control that held it.
        let mut s = State {
            held: Some(Held::Knob(Knob::Scale, 120.0)),
            ..State::default()
        };
        s.hold(None, false);
        assert_eq!(s.knob(Knob::Scale), Some(120.0));
        assert_eq!(s.knob(Knob::Opacity), None);
        s.hold(None, true);
        assert_eq!(s.held, None);
    }

    #[test]
    fn knobs_write_their_settings() {
        let mut look = OverlayLook::default();
        Knob::Scale.set(&mut look, 135.0);
        Knob::Opacity.set(&mut look, 35.0);
        Knob::OffsetX.set(&mut look, 12.5);
        Knob::AlertSeconds.set(&mut look, 9.0);
        assert_eq!(
            (
                look.scale_percent,
                look.opacity_percent,
                look.offset_x,
                look.alert_seconds
            ),
            (135, 35, 12.5, 9)
        );
        // A warm limit above the bad one moves the bad one up.
        Knob::Warm.set(&mut look, 400.0);
        assert_eq!((look.ping_warm_ms, look.ping_bad_ms), (400, 400));
        assert_eq!(Knob::OffsetY.figure(), (1, 0.1, " %"));
        assert_eq!(Knob::AlertSeconds.figure(), (0, 0.1, " s"));
        // The preview shows the held value.
        let held = live(&look, Some(Held::Knob(Knob::Opacity, 80.0)));
        assert_eq!(held.opacity_percent, 80);
        let red = live(&look, Some(Held::Color(Slot::Panel, [255, 0, 0])));
        assert_eq!(red.color_panel.as_deref(), Some("#FF0000"));
    }

    #[test]
    fn the_state_compares_and_copies_without_its_pictures() {
        let mut a = State::default();
        a.preview.drawn = Some((OverlayLook::default(), 1.0_f32.to_bits()));
        let b = a.clone();
        // The copy starts with nothing drawn, and still equals.
        assert!(b.preview.drawn.is_none());
        assert_eq!(a, b);
        let mut c = b.clone();
        c.advanced = true;
        assert_ne!(a, c);
        assert!(format!("{a:?}").contains("Preview"));
    }

    #[test]
    fn a_forgotten_preview_is_drawn_again() {
        let ctx = egui::Context::default();
        let mut state = State {
            advanced: true,
            ..State::default()
        };
        let look = OverlayLook::default();
        state.preview.refresh(&ctx, &look, 1.0);
        assert!(state.preview.renderer.is_some() && state.preview.main.is_some());
        state.forget_preview();
        assert!(state.preview.renderer.is_none() && state.preview.main.is_none());
        assert!(state.preview.drawn.is_none());
        // The rest of the page's state stays.
        assert!(state.advanced);
        state.preview.refresh(&ctx, &look, 1.0);
        assert!(state.preview.main.is_some());
    }

    #[test]
    fn the_fullscreen_note_shows_while_borderless_is_off() {
        assert!(fullscreen_note(false).unwrap().contains("can't be shown"));
        assert_eq!(fullscreen_note(true), None);
    }
}
