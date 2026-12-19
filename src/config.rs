//! Settings file, kept next to the executable (ds3sm is portable: one folder,
//! no installer). TOML: `key = value` lines, `#` starts a comment.
//!
//! ```text
//! # ds3sm.toml
//! home_lat = 48.86
//! home_lon = 2.35
//! ```
//!
//! `home_lat`/`home_lon` give your exact location for the distance, fiber
//! bound and inflation columns. Without them ds3sm estimates your location
//! from your public IP once at start (`baseline.rs`), which is coarser. The
//! file stays on this PC and is never logged. A front end's settings page
//! writes it with [`save`].
//! The window's problem report (`gui/report.rs`) holds a copy of it with
//! the home location left out.
//!
//! Reading never stops the program: a missing file gives the defaults; a
//! file that isn't valid TOML gives the defaults, a copy of it, a one-line
//! warning and a [`Fallback`] for a window to show; a value this build can't
//! use (a word it does not know, a number out of range, the wrong type)
//! keeps that one setting's default, the rest of the file is kept, and the
//! warning and the [`Fallback`] name the keys; unknown keys are ignored. So a
//! newer file still loads in an older build.

use crate::geo::LatLon;
use anyhow::{Context, Result};
use serde::{Deserialize, Deserializer, Serialize};
use std::path::{Path, PathBuf};

pub const FILE_NAME: &str = "ds3sm.toml";

/// Everything the file can set. A missing key keeps its default.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Exact home location, degrees. Used only when both are set and in
    /// range (see [`Settings::home`]).
    #[serde(deserialize_with = "number", skip_serializing_if = "Option::is_none")]
    pub home_lat: Option<f64>,
    #[serde(deserialize_with = "number", skip_serializing_if = "Option::is_none")]
    pub home_lon: Option<f64>,
    /// Enforce blocks with firewall rules; `false` acts like the monitor's
    /// `--no-enforce` (either turns enforcement off).
    pub enforce: bool,
    /// Block a player who probably blocked this account back with firewall
    /// rules, for the rest of the run (`blockedme.rs`); `false`, the
    /// default: the mark is shown only. Off by default: in a live test it
    /// did not stop the game matching the two accounts again (only a Steam
    /// block did), so `ds3sm-cli block temp` replaces it.
    pub block_back: bool,
    /// Keep those marks in the player history across runs; off by default
    /// (then nothing is stored).
    pub blocked_me_keep: bool,
    /// Make the game window borderless on its monitor and keep it so;
    /// `true` acts like the monitor's `--borderless` (either turns it on).
    pub borderless: bool,
    /// While the game is in front and covers its monitor (its own
    /// fullscreen mode asks for 60 Hz), switch the monitor to its highest
    /// refresh rate (`refresh.rs`). Off by default.
    pub max_refresh: bool,
    /// Follow Steam's TCP fallback; `false` acts like the monitor's
    /// `--no-tcp` (either turns it off).
    pub tcp_fallback: bool,
    /// Read the game (characters, levels, equipment; read-only); `false`
    /// acts like the monitor's `--no-game` (either turns the reader off)
    /// and gives the network-only view.
    #[cfg(feature = "game")]
    pub read_game: bool,
    /// "Find shared copies": find out whether each player owns the game or
    /// plays a copy lent by someone else (Steam Family Sharing), from
    /// Steam's own answer when a player joins (`lender.rs`; in every
    /// build). Takes effect at once (the monitor reloads this file);
    /// `false` takes no answers. Lenders remembered from earlier runs are
    /// still shown.
    pub owner_reader: bool,
    /// What the window remembers and how it is shown (`gui` feature). A
    /// table of its own, `[window]`, so it stays the file's last part.
    #[cfg(feature = "gui")]
    pub window: WindowSettings,
}

/// The `[window]` table: the window's size setting, its title bar kind and
/// where it was when it closed. Written by the window on exit; the
/// command-line program only carries it along.
#[cfg(feature = "gui")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowSettings {
    /// Size of everything in the window, in percent (90 to 150; Ctrl + and
    /// Ctrl - change it), on top of Windows' display scaling.
    pub size_percent: u32,
    /// Use Windows' own title bar instead of the one merged with the tabs:
    /// the fallback if dragging, snapping or resizing misbehaves.
    pub native_title_bar: bool,
    /// How much each row of the Session page shows.
    pub rows: RowMode,
    /// Which of a player's two names leads their row.
    pub lead: LeadName,
    /// Show every Session row expanded, instead of only the ones clicked.
    pub keep_expanded: bool,
    /// Width of the Details panel, in points at 100 % size.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub panel_width: Option<f32>,
    /// The window was maximised when it closed.
    pub maximized: bool,
    /// Top-left corner of the window when not maximised, in screen pixels.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub y: Option<i32>,
    /// Size of the window's content when not maximised, in points at 100 %
    /// size (pixels on a display without scaling).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<f32>,
    /// Let parts of the window move (a switch sliding, a row unfolding).
    /// Windows' own animation setting switches them off as well.
    pub animations: bool,
    /// Show the game's own pictures of items and covenants, read from the
    /// installed game's files (builds with the game reader). Off: the
    /// window's own outline icons.
    pub game_icons: bool,
    /// The first-run card has been answered: monitoring starts by itself.
    pub first_run_done: bool,
    /// Delete run files older than this many days when the window starts
    /// (0: never). Not set: the build's own default
    /// ([`WindowSettings::PURGE_DEFAULT`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub purge_days: Option<u32>,
    /// Which kinds of toast are shown (`[window.toasts]`). A table, so it
    /// stays among the last fields.
    pub toasts: ToastSettings,
    /// The hotkeys (`[window.hotkeys]`). A table, so it stays among the
    /// last fields.
    pub hotkeys: HotkeySettings,
    /// Which alerts make a sound (`[window.sounds]`). A table, so it stays
    /// among the last fields.
    pub sounds: SoundSettings,
    /// The in-game overlay (`[window.overlay]`). A table, so it stays
    /// among the last fields.
    pub overlay: OverlaySettings,
}

/// The `[window.sounds]` table: a short sound when an alert appears, per
/// class of alert. All off until switched on.
#[cfg(feature = "gui")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SoundSettings {
    /// A blocked player connected, probably blocked you, invalid stats and
    /// the game reader's warnings.
    pub safety: bool,
    /// Players stalled together, the own connection unsteady, a ping
    /// turning bad.
    pub lag: bool,
}

/// The `[window.hotkeys]` table: keys that work while the game or the
/// window is in front (or everywhere). All off until switched on.
#[cfg(feature = "gui")]
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeySettings {
    /// The master switch.
    pub enabled: bool,
    /// The keys count whatever is in front; `false`: only while the game or
    /// the window is.
    pub everywhere: bool,
    /// The question asked when the switch is first turned on (the
    /// suggested keys, or none) has been answered.
    pub chosen: bool,
    /// Function name to key, as text (`details_1 = "Ctrl+Alt+1"`). The
    /// window reads them (`gui/hotkeys.rs`); a value that is not text is
    /// left out here, an unknown name or a key it can't read there. A
    /// table, so it stays the last field.
    #[serde(
        deserialize_with = "key_texts",
        skip_serializing_if = "std::collections::BTreeMap::is_empty"
    )]
    pub keys: std::collections::BTreeMap<String, String>,
}

/// The `keys` table of `[window.hotkeys]`: its text values; anything else
/// is left out instead of failing the whole file.
#[cfg(feature = "gui")]
fn key_texts<'de, D: Deserializer<'de>>(
    d: D,
) -> std::result::Result<std::collections::BTreeMap<String, String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Entry {
        Text(String),
        Other(serde::de::IgnoredAny),
    }
    let all = std::collections::BTreeMap::<String, Entry>::deserialize(d)?;
    Ok(all
        .into_iter()
        .filter_map(|(name, entry)| match entry {
            Entry::Text(text) => Some((name, text)),
            Entry::Other(_) => None,
        })
        .collect())
}

/// The `[window.toasts]` table: one switch per kind of toast. The answer
/// to something the user just did (a block, with its Undo) is always shown.
#[cfg(feature = "gui")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToastSettings {
    /// A player on a block list connected.
    pub blocked: bool,
    /// A player has probably blocked this account.
    pub blocked_you: bool,
    /// What the game reader warns about: an ID that does not match, a
    /// blocked ID in the game, an invisible player.
    pub game_warnings: bool,
    /// A thorough check of the user's own connection finished.
    pub check: bool,
}

#[cfg(feature = "gui")]
impl Default for ToastSettings {
    fn default() -> Self {
        ToastSettings {
            blocked: true,
            blocked_you: true,
            game_warnings: true,
            check: true,
        }
    }
}

/// The three forms of a Session row (`rows` in `[window]`: `"simple"`,
/// `"graph"` or `"detailed"`).
#[cfg(feature = "gui")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RowMode {
    /// Ping, and a mark only when the connection is unstable.
    #[default]
    Simple,
    /// Simple, plus the last 60 s of ping as a small graph.
    Graph,
    /// Ping, jitter and lost replies as columns.
    Detailed,
}

/// Which name leads a row when the game gives the character's (`lead` in
/// `[window]`: `"character"` or `"steam"`). The other stands beneath.
#[cfg(feature = "gui")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LeadName {
    #[default]
    Character,
    Steam,
}

#[cfg(feature = "gui")]
impl WindowSettings {
    pub const SIZE_MIN: u32 = 90;
    pub const SIZE_MAX: u32 = 150;
    /// How old a run file gets before the window deletes it when
    /// `purge_days` is not set.
    pub const PURGE_DEFAULT: u32 = 30;

    /// After how many days a run file is deleted (`None`: never).
    pub fn purge_after(&self) -> Option<u32> {
        Some(self.purge_days.unwrap_or(Self::PURGE_DEFAULT)).filter(|days| *days > 0)
    }

    /// The size setting as a factor, kept inside its limits whatever the
    /// file says.
    pub fn zoom(&self) -> f32 {
        self.size_percent.clamp(Self::SIZE_MIN, Self::SIZE_MAX) as f32 / 100.0
    }
}

#[cfg(feature = "gui")]
impl Default for WindowSettings {
    fn default() -> Self {
        WindowSettings {
            size_percent: 100,
            native_title_bar: false,
            rows: RowMode::Simple,
            lead: LeadName::Character,
            keep_expanded: false,
            panel_width: None,
            maximized: false,
            x: None,
            y: None,
            width: None,
            height: None,
            animations: true,
            game_icons: true,
            first_run_done: false,
            purge_days: None,
            toasts: ToastSettings::default(),
            hotkeys: HotkeySettings::default(),
            sounds: SoundSettings::default(),
            overlay: OverlaySettings::default(),
        }
    }
}

/// The `[window.overlay]` table: the small always-on-top list of players
/// over the game (`gui/overlay/`). Off until switched on.
#[cfg(feature = "gui")]
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OverlaySettings {
    /// Show the overlay over the game.
    pub enabled: bool,
    /// How it looks and what it shows: the keys sit in `[window.overlay]`
    /// itself.
    #[serde(flatten)]
    pub look: OverlayLook,
    /// Saved looks by name (`[window.overlay.profiles.<name>]`).
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub profiles: std::collections::BTreeMap<String, OverlayLook>,
}

/// Everything about the overlay a user can change, and what a profile
/// holds. Figures are kept inside their limits by the reading functions
/// ([`OverlayLook::scale`] and the like), whatever the file says.
#[cfg(feature = "gui")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OverlayLook {
    /// One line per player, or two.
    pub layout: OverlayLayout,
    /// The corner of the game window it sits in, and its distance from
    /// that corner's two edges in percent of the game window's width and
    /// height (0 to 45).
    pub corner: OverlayCorner,
    pub offset_x: f32,
    pub offset_y: f32,
    /// Size of everything on it, in percent (50 to 250), on top of
    /// Windows' display scaling of the game's monitor.
    pub scale_percent: u32,
    /// How solid the panel behind the text is, in percent (0 to 100).
    pub opacity_percent: u32,
    /// The width of the two name columns.
    pub name_width: OverlayNameWidth,
    /// The order of the players.
    pub order: OverlayOrder,
    /// The Steam name leads and the character's name follows.
    pub steam_first: bool,
    /// Which fields a player's line has.
    pub show_icon: bool,
    pub show_character: bool,
    pub show_steam: bool,
    pub show_level: bool,
    pub show_ping: bool,
    pub show_marks: bool,
    /// A bar in the side's colour in place of the side's icon.
    pub side_bar: bool,
    /// While alone: one line with the session's state and the own
    /// connection (off: nothing on screen while alone).
    pub status_line: bool,
    /// Which alerts appear on it, and for how many seconds (2 to 30).
    pub alerts_safety: bool,
    pub alerts_lag: bool,
    pub alert_seconds: u32,
    /// From which ping (ms) the figure is drawn warm, and from which bad.
    pub ping_warm_ms: u32,
    pub ping_bad_ms: u32,
    /// The typeface of names and texts.
    pub font: OverlayFont,
    /// The ready-made colours, and single colours set over them
    /// (`"#RRGGBB"`; an unreadable one counts as not set).
    pub theme: OverlayTheme,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color_panel: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color_muted: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color_ping: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color_ping_warm: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color_ping_bad: Option<String>,
}

#[cfg(feature = "gui")]
impl Default for OverlayLook {
    fn default() -> Self {
        OverlayLook {
            layout: OverlayLayout::One,
            corner: OverlayCorner::TopRight,
            offset_x: 1.5,
            offset_y: 2.5,
            scale_percent: 100,
            opacity_percent: 70,
            name_width: OverlayNameWidth::Normal,
            order: OverlayOrder::Session,
            steam_first: false,
            show_icon: true,
            show_character: true,
            show_steam: true,
            show_level: true,
            show_ping: true,
            show_marks: true,
            side_bar: false,
            status_line: false,
            alerts_safety: true,
            alerts_lag: true,
            alert_seconds: 6,
            ping_warm_ms: 150,
            ping_bad_ms: 283,
            font: OverlayFont::Inter,
            theme: OverlayTheme::Ember,
            color_panel: None,
            color_text: None,
            color_muted: None,
            color_ping: None,
            color_ping_warm: None,
            color_ping_bad: None,
        }
    }
}

#[cfg(feature = "gui")]
impl OverlayLook {
    pub const SCALE_MIN: u32 = 50;
    pub const SCALE_MAX: u32 = 250;
    pub const OFFSET_MAX: f32 = 45.0;
    pub const ALERT_S_MIN: u32 = 2;
    pub const ALERT_S_MAX: u32 = 30;

    /// The size setting as a factor.
    pub fn scale(&self) -> f32 {
        self.scale_percent.clamp(Self::SCALE_MIN, Self::SCALE_MAX) as f32 / 100.0
    }

    /// The panel's opacity, 0 to 1.
    pub fn opacity(&self) -> f32 {
        self.opacity_percent.min(100) as f32 / 100.0
    }

    /// The two offsets as fractions of the game window (0 to 0.45).
    pub fn offsets(&self) -> (f32, f32) {
        let part = |v: f32| {
            if v.is_finite() {
                v.clamp(0.0, Self::OFFSET_MAX) / 100.0
            } else {
                0.0
            }
        };
        (part(self.offset_x), part(self.offset_y))
    }

    /// How long an alert stays, in seconds.
    pub fn alert_secs(&self) -> u32 {
        self.alert_seconds
            .clamp(Self::ALERT_S_MIN, Self::ALERT_S_MAX)
    }

    /// The two ping limits in ms, the bad one never below the warm one.
    pub fn ping_limits(&self) -> (f64, f64) {
        let warm = self.ping_warm_ms.clamp(1, 2000);
        let bad = self.ping_bad_ms.clamp(warm, 5000);
        (warm as f64, bad as f64)
    }

    /// Every figure in fractions made usable, as read from a file or a
    /// pasted profile (TOML takes `nan` and `inf`): one that is not finite
    /// takes its default, then each is kept inside its slider's range. A
    /// NaN would never equal itself, so the look would count as changed on
    /// every frame.
    pub fn clean(&mut self) {
        let default = OverlayLook::default();
        for (v, d) in [
            (&mut self.offset_x, default.offset_x),
            (&mut self.offset_y, default.offset_y),
        ] {
            if !v.is_finite() {
                *v = d;
            }
            *v = v.clamp(0.0, Self::OFFSET_MAX);
        }
    }
}

#[cfg(feature = "gui")]
impl OverlaySettings {
    /// [`OverlayLook::clean`] on the look and on every saved profile.
    pub fn clean(&mut self) {
        self.look.clean();
        self.profiles.values_mut().for_each(OverlayLook::clean);
    }
}

/// `layout` in `[window.overlay]`: `"one"` or `"two"` lines per player.
#[cfg(feature = "gui")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OverlayLayout {
    #[default]
    One,
    Two,
}

/// `corner` in `[window.overlay]`.
#[cfg(feature = "gui")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OverlayCorner {
    TopLeft,
    #[default]
    TopRight,
    BottomLeft,
    BottomRight,
}

/// `name_width` in `[window.overlay]`.
#[cfg(feature = "gui")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OverlayNameWidth {
    Narrow,
    #[default]
    Normal,
    Wide,
}

/// `order` in `[window.overlay]`: as the Session page (`"session"`), or
/// host, phantoms, invaders (`"side"`); connecting players last in both.
#[cfg(feature = "gui")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OverlayOrder {
    #[default]
    Session,
    Side,
}

/// `font` in `[window.overlay]`: the window's text face, its condensed
/// face, or Windows' own.
#[cfg(feature = "gui")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OverlayFont {
    #[default]
    Inter,
    Condensed,
    System,
}

/// `theme` in `[window.overlay]`.
#[cfg(feature = "gui")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OverlayTheme {
    /// The window's own colours.
    #[default]
    Ember,
    /// A grey panel, white text, no accent.
    Neutral,
    /// A black panel, white text, strong ping colours.
    Contrast,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            home_lat: None,
            home_lon: None,
            enforce: true,
            block_back: false,
            blocked_me_keep: false,
            borderless: false,
            max_refresh: false,
            tcp_fallback: true,
            #[cfg(feature = "game")]
            read_game: true,
            owner_reader: true,
            #[cfg(feature = "gui")]
            window: WindowSettings::default(),
        }
    }
}

impl Settings {
    /// The home location, only if both values are set and in range.
    pub fn home(&self) -> Option<LatLon> {
        let lat = self.home_lat.filter(|x| (-90.0..=90.0).contains(x));
        let lon = self.home_lon.filter(|x| (-180.0..=180.0).contains(x));
        lat.zip(lon).map(|(lat, lon)| LatLon { lat, lon })
    }
}

/// What the rest of the program reads: the settings, plus the home location
/// already checked.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Config {
    pub home: Option<LatLon>,
    pub settings: Settings,
}

impl From<Settings> for Config {
    fn from(settings: Settings) -> Self {
        Config {
            home: settings.home(),
            settings,
        }
    }
}

/// A number, also written in quotes (`home_lon = "-1.25"`), as the first
/// version of the file allowed.
fn number<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Option<f64>, D::Error> {
    struct V;
    impl serde::de::Visitor<'_> for V {
        type Value = Option<f64>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a number")
        }
        fn visit_f64<E>(self, v: f64) -> std::result::Result<Self::Value, E> {
            Ok(Some(v))
        }
        fn visit_i64<E>(self, v: i64) -> std::result::Result<Self::Value, E> {
            Ok(Some(v as f64))
        }
        fn visit_u64<E>(self, v: u64) -> std::result::Result<Self::Value, E> {
            Ok(Some(v as f64))
        }
        fn visit_str<E: serde::de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
            v.trim()
                .parse()
                .map(Some)
                .map_err(|_| E::invalid_value(serde::de::Unexpected::Str(v), &self))
        }
    }
    d.deserialize_any(V)
}

/// `ds3sm.toml` next to the running executable.
pub fn path() -> PathBuf {
    crate::paths::exe_dir().join(FILE_NAME)
}

/// Read the settings file next to the executable.
pub fn load() -> Config {
    load_from(&path()).into()
}

/// Read a settings file; never fails (see the module doc).
pub fn load_from(p: &Path) -> Settings {
    load_checked(p).0
}

/// A settings file was there but could not be used, whole or in part. A
/// window shows [`Fallback::text`] once at its start, as a command line's
/// warning never reaches it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fallback {
    /// The file is not valid TOML, so the default settings are in use.
    /// `kept`: a copy was kept beside it as `ds3sm.toml.bad`.
    Defaults { kept: bool },
    /// These keys (dotted, as `window.rows`) had values this build can't
    /// use and keep their defaults; every other setting of the file is in
    /// use.
    Ignored(Vec<String>),
}

impl Fallback {
    /// What a person is told.
    pub fn text(&self) -> String {
        match self {
            Fallback::Defaults { kept } => {
                let mut text =
                    "The settings file could not be read, so the default settings are in use."
                        .to_string();
                if *kept {
                    text.push_str(&format!(" The old file is kept as {FILE_NAME}.bad."));
                }
                text
            }
            Fallback::Ignored(keys) => format!(
                "Some values in the settings file could not be used, so these settings are at \
                 their defaults: {}. The other settings are in use.",
                keys.join(", ")
            ),
        }
    }
}

/// [`load_from`], also saying when an existing file fell back to the
/// defaults, whole or in part. A missing file is no fallback: it is the
/// first start.
pub fn load_checked(p: &Path) -> (Settings, Option<Fallback>) {
    let warn = |why: &str, fallback: &Fallback| {
        eprintln!("warning: {} ({why}): {}", p.display(), fallback.text());
    };
    let text = match std::fs::read_to_string(p) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Settings::default(), None),
        Err(e) => {
            let fallback = Fallback::Defaults { kept: false };
            warn(&e.to_string(), &fallback);
            return (Settings::default(), Some(fallback));
        }
    };
    match parse_lenient(&text) {
        Ok((settings, ignored)) if ignored.is_empty() => (settings, None),
        Ok((settings, ignored)) => {
            let fallback = Fallback::Ignored(ignored);
            warn("values this build can't use", &fallback);
            (settings, Some(fallback))
        }
        Err(e) => {
            // A copy is kept: whatever saves the settings next would
            // otherwise overwrite a file that one typing mistake made
            // unreadable.
            let mut kept = p.as_os_str().to_owned();
            kept.push(".bad");
            let fallback = Fallback::Defaults {
                kept: std::fs::copy(p, &kept).is_ok(),
            };
            warn(e.message().trim(), &fallback);
            (Settings::default(), Some(fallback))
        }
    }
}

/// The settings in `text`, a value this build can't use left at its
/// default ([`parse_lenient`]). An error only for text that isn't TOML.
#[cfg(test)]
pub fn parse(text: &str) -> std::result::Result<Settings, toml::de::Error> {
    parse_lenient(text).map(|(settings, _)| settings)
}

/// [`parse`], also giving the keys whose values were left out (dotted,
/// sorted within each table).
pub fn parse_lenient(text: &str) -> std::result::Result<(Settings, Vec<String>), toml::de::Error> {
    let file: toml::Table = text.parse()?;
    let usable = |t: &toml::Table| t.clone().try_into::<Settings>().is_ok();
    let mut kept = toml::Table::new();
    let mut ignored = Vec::new();
    merge_usable(&mut kept, &[], file, &usable, &mut ignored);
    // Every value in `kept` was tried with the others before it, so this
    // can't fail; the defaults stand in if it ever did.
    #[allow(unused_mut)]
    let mut settings: Settings = kept.try_into().unwrap_or_default();
    #[cfg(feature = "gui")]
    settings.window.overlay.clean();
    Ok((settings, ignored))
}

/// Copy the keys of `from` into `root` at `at`, one at a time, keeping each
/// only while `usable(root)` still holds. A table that fails as a whole is
/// taken key by key (from an empty table, when an empty one is usable), so
/// one bad value costs only its own key. Each key left out is pushed to
/// `ignored` as a dotted path.
fn merge_usable(
    root: &mut toml::Table,
    at: &[String],
    from: toml::Table,
    usable: &dyn Fn(&toml::Table) -> bool,
    ignored: &mut Vec<String>,
) {
    for (key, value) in from {
        let mut path = at.to_vec();
        path.push(key.clone());
        table_at(root, at).insert(key.clone(), value.clone());
        if usable(root) {
            continue;
        }
        if let toml::Value::Table(inner) = value {
            table_at(root, at).insert(key.clone(), toml::Value::Table(toml::Table::new()));
            if usable(root) {
                merge_usable(root, &path, inner, usable, ignored);
                continue;
            }
        }
        table_at(root, at).remove(&key);
        ignored.push(path.join("."));
    }
}

/// The table at the dotted path `at` in `root`; every step is a table
/// that [`merge_usable`] put there.
fn table_at<'a>(root: &'a mut toml::Table, at: &[String]) -> &'a mut toml::Table {
    at.iter().fold(root, |t, key| match t.get_mut(key) {
        Some(toml::Value::Table(inner)) => inner,
        _ => unreachable!("merge_usable puts a table at every step"),
    })
}

/// Write the settings file next to the executable.
// Used by a front end's settings page; the command line only reads.
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
pub fn save(s: &Settings) -> Result<()> {
    save_to(&path(), s)
}

/// Write `s` to `p` atomically: a temporary file in the same folder, then a
/// rename over the old file, so a crash never leaves half a file.
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
pub fn save_to(p: &Path, s: &Settings) -> Result<()> {
    let text = format!(
        "# ds3sm settings (written by the window's Settings page)\n{}",
        toml::to_string(s).context("writing the settings")?
    );
    let tmp = p.with_extension("toml.tmp");
    let written = std::fs::write(&tmp, text)
        .with_context(|| format!("writing {}", tmp.display()))
        .and_then(|()| {
            std::fs::rename(&tmp, p).with_context(|| format!("replacing {}", p.display()))
        });
    // A failed write or rename leaves no temporary file behind.
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// `ds3sm-cli config`: where the file is and every setting.
pub fn show() {
    let p = path();
    let c = load();
    let s = &c.settings;
    println!("settings file: {}", p.display());
    println!(
        "  {}",
        if p.exists() {
            "found"
        } else {
            "not created yet"
        }
    );
    match c.home {
        Some(_) => println!("  home location: set (exact distances)"),
        None => println!(
            "  home location: not set; estimated from your IP at each start. For exact distances add\n    home_lat = <latitude>\n    home_lon = <longitude>"
        ),
    }
    println!(
        "  enforce = {} (block enforcement with firewall rules; false = --no-enforce)",
        s.enforce
    );
    println!(
        "  block_back = {} (firewall-block a player who probably blocked you, for the rest of the run; ds3sm-cli block temp is the Steam-side way)",
        s.block_back
    );
    println!(
        "  blocked_me_keep = {} (keep those marks across runs in the player history)",
        s.blocked_me_keep
    );
    println!(
        "  borderless = {} (keep the game window borderless; true = --borderless)",
        s.borderless
    );
    println!(
        "  max_refresh = {} (the monitor's highest refresh rate while the game is in front in fullscreen)",
        s.max_refresh
    );
    println!(
        "  tcp_fallback = {} (follow Steam's TCP fallback; false = --no-tcp)",
        s.tcp_fallback
    );
    #[cfg(feature = "game")]
    println!(
        "  read_game = {} (read characters, levels and equipment from the game; false = --no-game)",
        s.read_game
    );
    println!(
        "  owner_reader = {} (find shared copies: who lent each player's copy of the game, from Steam's own answer when a player joins)",
        s.owner_reader
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_home_and_ignores_the_rest() {
        let s =
            parse("# my settings\nhome_lat = 48.5\nhome_lon = \"-1.25\" # comment\nother = 1\n")
                .unwrap();
        assert_eq!(
            s.home(),
            Some(LatLon {
                lat: 48.5,
                lon: -1.25
            })
        );
        // The rest keeps its defaults.
        assert!(s.enforce && !s.block_back && !s.blocked_me_keep);
        assert!(!s.borderless && !s.max_refresh && s.tcp_fallback && s.owner_reader);
        #[cfg(feature = "game")]
        assert!(s.read_game);
    }

    #[test]
    fn the_owner_reader_is_on_unless_switched_off() {
        assert!(Settings::default().owner_reader);
        assert!(parse("owner_reader = true").unwrap().owner_reader);
        let off = parse("owner_reader = false").unwrap();
        assert!(!off.owner_reader);
        // Only that switch changes.
        assert_eq!(
            off,
            Settings {
                owner_reader: false,
                ..Settings::default()
            }
        );
    }

    #[test]
    fn quoted_and_whole_numbers_load() {
        let s = parse("home_lat = \"48\"\nhome_lon = 2").unwrap();
        assert_eq!(
            s.home(),
            Some(LatLon {
                lat: 48.0,
                lon: 2.0
            })
        );
    }

    #[test]
    fn needs_both_values_in_range() {
        assert_eq!(parse("home_lat = 48.5").unwrap().home(), None);
        assert_eq!(parse("home_lat = 95\nhome_lon = 10").unwrap().home(), None);
        assert_eq!(parse("").unwrap(), Settings::default());
    }

    #[test]
    fn missing_or_malformed_file_gives_defaults() {
        let dir = std::env::temp_dir().join(format!("ds3sm-config-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(FILE_NAME);
        assert_eq!(load_from(&p), Settings::default());
        std::fs::write(&p, "home_lat = = 1\n").unwrap();
        assert_eq!(load_from(&p), Settings::default());
        std::fs::write(&p, "home_lat = \"north\"\n").unwrap();
        assert_eq!(load_from(&p), Settings::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_fallback_is_reported_and_the_bad_file_kept() {
        let dir = std::env::temp_dir().join(format!("ds3sm-config-fb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(FILE_NAME);
        // No file: the first start, no fallback.
        assert_eq!(load_checked(&p), (Settings::default(), None));
        // A valid file: none either.
        std::fs::write(&p, "enforce = false\n").unwrap();
        let (s, fallback) = load_checked(&p);
        assert!(!s.enforce && fallback.is_none());
        // An invalid one: the defaults, said so, and a copy kept.
        std::fs::write(&p, "enforce = = 1\n").unwrap();
        let (s, fallback) = load_checked(&p);
        assert_eq!(s, Settings::default());
        assert_eq!(fallback, Some(Fallback::Defaults { kept: true }));
        assert_eq!(
            std::fs::read_to_string(dir.join("ds3sm.toml.bad")).unwrap(),
            "enforce = = 1\n"
        );
        assert_eq!(
            Fallback::Defaults { kept: true }.text(),
            "The settings file could not be read, so the default settings are in use. The old \
             file is kept as ds3sm.toml.bad."
        );
        assert!(!Fallback::Defaults { kept: false }.text().contains(".bad"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// One value this build can't use costs only its own key: the rest of
    /// the file is kept, the key named, and no copy made.
    #[test]
    fn a_bad_value_keeps_the_other_settings() {
        let dir = std::env::temp_dir().join(format!("ds3sm-config-key-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(FILE_NAME);
        // A wrong type.
        std::fs::write(
            &p,
            "enforce = \"no\"\nborderless = true\ntcp_fallback = false\n",
        )
        .unwrap();
        let (s, fallback) = load_checked(&p);
        assert!(s.enforce && s.borderless && !s.tcp_fallback);
        assert_eq!(fallback, Some(Fallback::Ignored(vec!["enforce".into()])));
        assert!(!dir.join("ds3sm.toml.bad").exists());
        assert_eq!(
            Fallback::Ignored(vec!["enforce".into(), "window.rows".into()]).text(),
            "Some values in the settings file could not be used, so these settings are at their \
             defaults: enforce, window.rows. The other settings are in use."
        );
        // An unreadable home location: only that key.
        let (s, ignored) =
            parse_lenient("home_lat = \"north\"\nhome_lon = 2\nmax_refresh = true").unwrap();
        assert_eq!((s.home_lat, s.home_lon), (None, Some(2.0)));
        assert!(s.max_refresh);
        assert_eq!(ignored, ["home_lat"]);
        // Unknown keys are no fallback.
        assert_eq!(
            parse_lenient("made_up = 1\n[made_up_table]\nx = 2")
                .unwrap()
                .1,
            Vec::<String>::new()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_round_trips() {
        let dir = std::env::temp_dir().join(format!("ds3sm-config-rt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(FILE_NAME);
        let s = Settings {
            home_lat: Some(48.86),
            home_lon: Some(2.35),
            enforce: false,
            block_back: true,
            blocked_me_keep: true,
            borderless: true,
            max_refresh: true,
            tcp_fallback: false,
            #[cfg(feature = "game")]
            read_game: false,
            owner_reader: false,
            #[cfg(feature = "gui")]
            window: WindowSettings {
                size_percent: 120,
                native_title_bar: true,
                rows: RowMode::Detailed,
                lead: LeadName::Steam,
                keep_expanded: true,
                panel_width: Some(340.0),
                maximized: true,
                x: Some(-1200),
                y: Some(40),
                width: Some(960.0),
                height: Some(600.0),
                animations: false,
                game_icons: false,
                first_run_done: true,
                purge_days: Some(90),
                toasts: ToastSettings {
                    blocked: true,
                    blocked_you: false,
                    game_warnings: true,
                    check: false,
                },
                hotkeys: HotkeySettings {
                    enabled: true,
                    everywhere: true,
                    chosen: true,
                    keys: [("details_1", "Ctrl+Alt+1"), ("show_hide", "F9")]
                        .map(|(k, v)| (k.to_owned(), v.to_owned()))
                        .into(),
                },
                sounds: SoundSettings {
                    safety: true,
                    lag: false,
                },
                overlay: OverlaySettings {
                    enabled: true,
                    look: OverlayLook {
                        layout: OverlayLayout::Two,
                        corner: OverlayCorner::BottomLeft,
                        offset_x: 3.5,
                        scale_percent: 125,
                        opacity_percent: 40,
                        name_width: OverlayNameWidth::Wide,
                        order: OverlayOrder::Side,
                        show_level: false,
                        font: OverlayFont::Condensed,
                        theme: OverlayTheme::Contrast,
                        color_ping: Some("#80FF80".into()),
                        ..OverlayLook::default()
                    },
                    profiles: [(
                        "Small".to_owned(),
                        OverlayLook {
                            scale_percent: 80,
                            status_line: true,
                            ..OverlayLook::default()
                        },
                    )]
                    .into(),
                },
            },
        };
        save_to(&p, &s).unwrap();
        assert_eq!(load_from(&p), s);
        // Saving again replaces the file; no temporary file is left behind.
        save_to(&p, &Settings::default()).unwrap();
        assert_eq!(load_from(&p), Settings::default());
        assert!(!p.with_extension("toml.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A rename that fails (here: a folder where the file should be) leaves
    /// no temporary file behind.
    #[test]
    fn a_failed_save_leaves_no_temporary_file() {
        let dir = std::env::temp_dir().join(format!("ds3sm-config-tmp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = dir.join(FILE_NAME);
        std::fs::create_dir_all(p.join("inside")).unwrap();
        assert!(save_to(&p, &Settings::default()).is_err());
        assert!(!p.with_extension("toml.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "gui")]
    #[test]
    fn window_table_is_optional_and_its_size_stays_in_limits() {
        // A file from before the window existed.
        assert_eq!(
            parse("enforce = false").unwrap().window,
            WindowSettings::default()
        );
        let s = parse("[window]\nsize_percent = 400\nx = 10").unwrap();
        assert_eq!(s.window.size_percent, 400);
        assert_eq!(s.window.zoom(), 1.5);
        assert_eq!((s.window.x, s.window.y), (Some(10), None));
        assert_eq!(
            parse("[window]\nsize_percent = 10").unwrap().window.zoom(),
            0.9
        );
        assert_eq!(WindowSettings::default().zoom(), 1.0);
        let s = parse("[window]\nrows = \"graph\"\nlead = \"steam\"").unwrap();
        assert_eq!(
            (s.window.rows, s.window.lead),
            (RowMode::Graph, LeadName::Steam)
        );
        assert_eq!(WindowSettings::default().rows, RowMode::Simple);
    }

    /// A word this build does not know, a negative number and a wrong type
    /// in `[window]` and its tables: only those keys keep their defaults;
    /// the first-run answer and the game reader's switch stay as written.
    #[cfg(feature = "gui")]
    #[test]
    fn bad_window_values_keep_the_rest_of_the_file() {
        let (s, ignored) = parse_lenient(
            "enforce = false\nread_game = false\n[window]\nrows = \"fancy\"\nsize_percent = -5\n\
             animations = \"yes\"\nlead = \"steam\"\nfirst_run_done = true\n\
             [window.overlay]\nenabled = true\nlayout = \"three\"\nscale_percent = 120\n\
             [window.overlay.profiles.odd]\ncorner = \"middle\"\nopacity_percent = 30\n\
             [window.toasts]\ncheck = 1\nblocked = false",
        )
        .unwrap();
        assert!(!s.enforce);
        #[cfg(feature = "game")]
        assert!(!s.read_game);
        let w = &s.window;
        assert!(w.first_run_done);
        assert_eq!(w.lead, LeadName::Steam);
        assert_eq!(w.rows, RowMode::Simple);
        assert_eq!(w.size_percent, 100);
        assert!(w.animations);
        assert!(w.overlay.enabled);
        assert_eq!(w.overlay.look.layout, OverlayLayout::One);
        assert_eq!(w.overlay.look.scale_percent, 120);
        let odd = &w.overlay.profiles["odd"];
        assert_eq!(odd.corner, OverlayCorner::TopRight);
        assert_eq!(odd.opacity_percent, 30);
        assert!(w.toasts.check && !w.toasts.blocked);
        assert_eq!(
            ignored,
            [
                "window.animations",
                "window.overlay.layout",
                "window.overlay.profiles.odd.corner",
                "window.rows",
                "window.size_percent",
                "window.toasts.check",
            ]
        );
        // A table given as a plain value is left out whole.
        let (s, ignored) = parse_lenient("window = 3\nenforce = false").unwrap();
        assert_eq!(s.window, WindowSettings::default());
        assert!(!s.enforce);
        assert_eq!(ignored, ["window"]);
    }

    #[cfg(feature = "gui")]
    #[test]
    fn toast_switches_and_the_purge_age_have_defaults() {
        let w = parse("[window]\nrows = \"graph\"").unwrap().window;
        assert!(w.animations && w.game_icons && !w.first_run_done);
        assert_eq!(w.toasts, ToastSettings::default());
        assert!(w.toasts.blocked && w.toasts.check);
        // Not set: the build's default; 0 switches the purge off.
        let default = Some(WindowSettings::PURGE_DEFAULT).filter(|d| *d > 0);
        assert_eq!(w.purge_after(), default);
        let w = parse("[window]\npurge_days = 0").unwrap().window;
        assert_eq!(w.purge_after(), None);
        let w = parse("[window]\npurge_days = 7\n[window.toasts]\ncheck = false")
            .unwrap()
            .window;
        assert_eq!(w.purge_after(), Some(7));
        assert!(!w.toasts.check && w.toasts.blocked_you);
    }

    #[cfg(feature = "gui")]
    #[test]
    fn hotkeys_are_off_until_switched_on_and_keep_only_text_keys() {
        let w = parse("[window]\nrows = \"graph\"").unwrap().window;
        assert_eq!(w.hotkeys, HotkeySettings::default());
        assert!(!w.hotkeys.enabled && !w.hotkeys.everywhere && !w.hotkeys.chosen);
        assert!(w.hotkeys.keys.is_empty());
        let s = parse(
            "[window.hotkeys]\nenabled = true\nchosen = true\n[window.hotkeys.keys]\n\
             details_1 = \"Ctrl+Alt+1\"\nshow_hide = 5\nclose_panel = [\"X\"]\nmade_up = \"F2\"",
        )
        .unwrap();
        let h = &s.window.hotkeys;
        assert!(h.enabled && h.chosen && !h.everywhere);
        // The values that are not text are left out, without failing the
        // file; the names are the window's to check.
        let keys: Vec<(&str, &str)> = h.keys.iter().map(|(k, v)| (&**k, &**v)).collect();
        assert_eq!(keys, [("details_1", "Ctrl+Alt+1"), ("made_up", "F2")]);
        // Nothing else of the file changed.
        assert_eq!(s.window.toasts, ToastSettings::default());
        assert!(s.enforce);
        // An empty key table is not written.
        let text = toml::to_string(&Settings::default()).unwrap();
        assert!(text.contains("[window.hotkeys]") && !text.contains("[window.hotkeys.keys]"));
    }

    #[cfg(feature = "gui")]
    #[test]
    fn overlay_figures_that_are_not_finite_are_cleaned_on_load() {
        let s = parse(
            "[window.overlay]\noffset_x = nan\noffset_y = inf\n\
             [window.overlay.profiles.odd]\noffset_x = -inf\noffset_y = 99.0",
        )
        .unwrap();
        let default = OverlayLook::default();
        let look = &s.window.overlay.look;
        assert_eq!(
            (look.offset_x, look.offset_y),
            (default.offset_x, default.offset_y)
        );
        let odd = &s.window.overlay.profiles["odd"];
        assert_eq!(
            (odd.offset_x, odd.offset_y),
            (default.offset_x, OverlayLook::OFFSET_MAX)
        );
        // Settled: equal to itself, so it counts as unchanged.
        assert_eq!(s, s.clone());
    }

    /// The overlay starts off in every build (the user switches it on);
    /// a file that has it on keeps it on.
    #[cfg(feature = "gui")]
    #[test]
    fn the_overlay_is_off_unless_the_file_turns_it_on() {
        assert!(!Settings::default().window.overlay.enabled);
        assert!(
            !parse("[window]\nrows = \"graph\"\n")
                .unwrap()
                .window
                .overlay
                .enabled
        );
        assert!(
            !parse("[window.overlay]\nscale_percent = 120\n")
                .unwrap()
                .window
                .overlay
                .enabled
        );
        assert!(
            parse("[window.overlay]\nenabled = true\n")
                .unwrap()
                .window
                .overlay
                .enabled
        );
        let mut on = Settings::default();
        on.window.overlay.enabled = true;
        let text = toml::to_string(&on).unwrap();
        assert!(parse(&text).unwrap().window.overlay.enabled);
    }

    #[test]
    fn the_monitor_switches_load() {
        let s = parse("borderless = true\ntcp_fallback = false").unwrap();
        assert!(s.borderless && !s.tcp_fallback);
        #[cfg(feature = "game")]
        assert!(!parse("read_game = false").unwrap().read_game);
    }
}
