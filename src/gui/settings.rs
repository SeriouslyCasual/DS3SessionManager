//! The Settings page: categories at the left, the chosen category's rows
//! at the right. A row is a label with one plain line under it and one
//! control at its right; the less common rows of a category sit under an
//! "Advanced" fold.
//!
//! The page edits a copy of the settings and reports nothing else: the
//! window compares the copy with what it had, applies what changed at once
//! and writes `ds3sm.toml` (`mod.rs`). What is not a setting comes back as
//! an [`Act`]: choosing a database file, opening a folder or a web page,
//! copying a path.
//!
//! Some settings are read by the monitor only when monitoring starts (the
//! game reader, the TCP fallback, the location database). Their rows say
//! so, and say it as a warning once the value differs from what the
//! running monitor started with ([`Env::started`]).

use super::data::{self, Database};
use super::hotkeys::{self, Function};
use super::parts::{self, ButtonKind};
use super::theme;
use crate::config::{HotkeySettings, LeadName, RowMode, Settings, WindowSettings};
use eframe::egui::{self, Align, Layout, Pos2, Rect, Sense, Stroke, Ui, Vec2};

/// Width of the category list.
const CATEGORIES: f32 = 150.0;
/// Width kept at a row's right for its control.
const CONTROL: f32 = 200.0;
/// Width kept for the problem report's two buttons.
const REPORT_CONTROL: f32 = 260.0;
/// Width kept for a switch, which leaves its row's text more room.
const SWITCH: f32 = 64.0;
/// Space above and below a row's text.
const ROW_PAD: f32 = 11.0;
/// Size of a row's second line.
pub const SIZE_LINE: f32 = 12.5;
/// The least width a row's text keeps beside its control; below it the
/// control goes under the text.
const TEXT_MIN: f32 = 220.0;
/// Width of one of the home location's two fields.
const HOME_FIELD: f32 = 94.0;

/// The page's categories, in the list's order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Category {
    #[default]
    Display,
    /// The in-game overlay; its rows are drawn by `overlay/page.rs`.
    Overlay,
    Alerts,
    Blocking,
    Game,
    /// What the build may do in the game (`actions` feature); the window
    /// draws its rows (`actions.rs`).
    #[cfg(feature = "actions")]
    Actions,
    Hotkeys,
    Data,
    About,
}

impl Category {
    #[cfg(not(feature = "actions"))]
    pub const ALL: [Category; 8] = [
        Category::Display,
        Category::Overlay,
        Category::Alerts,
        Category::Blocking,
        Category::Game,
        Category::Hotkeys,
        Category::Data,
        Category::About,
    ];
    #[cfg(feature = "actions")]
    pub const ALL: [Category; 9] = [
        Category::Display,
        Category::Overlay,
        Category::Alerts,
        Category::Blocking,
        Category::Game,
        Category::Actions,
        Category::Hotkeys,
        Category::Data,
        Category::About,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Category::Display => "Display",
            Category::Overlay => "Overlay",
            Category::Alerts => "Alerts",
            Category::Blocking => "Blocking",
            Category::Game => "Game",
            #[cfg(feature = "actions")]
            Category::Actions => super::actions::TAB,
            Category::Hotkeys => "Hotkeys",
            Category::Data => "Data",
            Category::About => "About",
        }
    }
}

/// What the page remembers between frames.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct State {
    pub category: Category,
    /// The categories whose advanced rows are shown.
    advanced: [bool; Category::ALL.len()],
    /// The home location as typed, and the saved one the fields were
    /// filled from.
    lat: String,
    lon: String,
    home_shown: Option<(Option<f64>, Option<f64>)>,
    /// What was typed is not a location, and why.
    home_wrong: Option<HomeError>,
    /// A problem report is being made (`report.rs`); the window sets it.
    pub report_busy: bool,
    /// The hotkey whose button waits for keys (the hotkeys' thread reads
    /// them, `hotkeys.rs`).
    pub capture: Option<Function>,
    /// The Overlay category's own state.
    pub overlay: super::overlay::page::State,
}

/// Facts about this PC and this run that the page shows beside the
/// settings. The window fills it.
#[derive(Clone, Debug, PartialEq)]
pub struct Env {
    /// The data folder and the settings file, as full paths.
    pub data_dir: String,
    pub settings_file: String,
    /// The City database the next start uses, and the one the running
    /// monitor opened (`None`: no monitor has started).
    pub database: Database,
    pub database_started: Option<Database>,
    /// A picked database waits for the next start of the window.
    pub database_waiting: bool,
    /// A picked file is being checked and copied.
    pub adding: bool,
    /// The data folder is ds3sm's own, so old run files may be deleted.
    pub purge_here: bool,
    /// How many runs are old enough now, and their size in bytes.
    pub purge: (usize, u64),
    /// Windows has animations switched on.
    pub windows_animations: bool,
    /// The settings the running monitor started with (`None`: monitoring
    /// has not started, so every setting still applies to its start).
    pub started: Option<Settings>,
    /// Windows did not let ds3sm read the keys the hotkeys need.
    pub hotkeys_failed: bool,
}

/// What the user asked for that is not a setting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Act {
    /// Pick a downloaded GeoLite2 City file.
    ChooseDatabase,
    /// Open MaxMind's page about GeoLite2.
    OpenGeolitePage,
    /// Open the display settings guide (the public repository's page).
    OpenDisplayGuide,
    OpenDataFolder,
    /// Copy this text (a path).
    Copy(String),
    /// Close the window and start ds3sm again, so the settings read at a
    /// start take effect.
    Restart,
    /// Make a problem report: with the latest run file, or with every run
    /// of the last 7 days (`week`).
    ExportReport {
        week: bool,
    },
}

/// The row modes, as their dropdown names them.
const ROW_MODES: [(RowMode, &str); 3] = [
    (RowMode::Simple, "Simple"),
    (RowMode::Graph, "Simple + graph"),
    (RowMode::Detailed, "Detailed"),
];

/// The sizes the dropdown offers, percent.
const SIZES: [u32; 7] = [90, 100, 110, 120, 130, 140, 150];

/// The ages the auto-purge dropdown offers, days (0: never).
const PURGE_DAYS: [u32; 5] = [0, 7, 30, 90, 365];

/// How the dropdown names an age.
fn purge_label(days: u32) -> String {
    match days {
        0 => "Never".into(),
        365 => "After 1 year".into(),
        n => format!("After {n} days"),
    }
}

/// The index of the entry of `options` nearest to `value`.
fn nearest(options: &[u32], value: u32) -> usize {
    options
        .iter()
        .enumerate()
        .min_by_key(|(_, o)| o.abs_diff(value))
        .map_or(0, |(i, _)| i)
}

/// What is wrong with a home location as typed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HomeError {
    /// One field filled, the other empty.
    OneField,
    /// The latitude is not a number from -90 to 90.
    Latitude,
    /// The longitude is not a number from -180 to 180.
    Longitude,
}

impl HomeError {
    /// The short line under the row.
    const fn text(self) -> &'static str {
        match self {
            HomeError::OneField => "Fill in both fields, or leave both empty.",
            HomeError::Latitude => "Latitude is a number from -90 to 90.",
            HomeError::Longitude => "Longitude is a number from -180 to 180.",
        }
    }
}

/// A home location as typed: both fields empty is "none", both in range is
/// a location, anything else says what is wrong (the latitude first). A
/// comma is taken as a decimal point.
fn parse_home(lat: &str, lon: &str) -> Result<Option<(f64, f64)>, HomeError> {
    let (lat, lon) = (lat.trim(), lon.trim());
    if lat.is_empty() && lon.is_empty() {
        return Ok(None);
    }
    if lat.is_empty() || lon.is_empty() {
        return Err(HomeError::OneField);
    }
    let number = |s: &str, limit: f64| {
        s.replace(',', ".")
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && v.abs() <= limit)
    };
    let lat = number(lat, 90.0).ok_or(HomeError::Latitude)?;
    let lon = number(lon, 180.0).ok_or(HomeError::Longitude)?;
    Ok(Some((lat, lon)))
}

/// The line under the home location: which location is in use (never the
/// estimate's coordinates), and when a change takes effect. A running
/// monitor takes coordinates written into the file at once, but keeps
/// using removed ones until it starts again (`Command::ReloadSettings`).
fn home_note(own: bool, env: &Env) -> &'static str {
    if own {
        return "In use: your own coordinates.";
    }
    let started_with_own = env.started.as_ref().is_some_and(|s| s.home().is_some());
    if started_with_own {
        "In use: estimated from your connection at each start. Takes effect the next time \
         ds3sm starts."
    } else {
        "In use: estimated from your connection at each start."
    }
}

/// What the auto-purge row says under its text: (the line, drawn as a
/// warning).
fn purge_note(days: Option<u32>, env: &Env) -> Option<(String, bool)> {
    days?;
    if !env.purge_here {
        return Some((
            "Not active here: run files are only deleted from ds3sm's own folder, and the data \
             folder is another one."
                .into(),
            false,
        ));
    }
    let (runs, bytes) = env.purge;
    Some(match runs {
        0 => ("No run file is old enough yet.".into(), false),
        1 => (
            format!(
                "1 run file ({}) is old enough and goes at the next start.",
                data::size_text(bytes)
            ),
            true,
        ),
        n => (
            format!(
                "{n} run files ({}) are old enough and go at the next start.",
                data::size_text(bytes)
            ),
            true,
        ),
    })
}

/// What the database row says under its text.
fn database_note(env: &Env) -> (String, bool) {
    if env.adding {
        return ("Checking and copying the file…".into(), false);
    }
    if env.database_waiting {
        return (
            "GeoLite2 City was added. It is used from the next start of ds3sm.".into(),
            true,
        );
    }
    match (env.database, env.database_started) {
        (Database::None, _) => (
            "No database found in the geo folder: places are not shown.".into(),
            true,
        ),
        (now, Some(started)) if now != started => (
            format!("{} is used from the next start of ds3sm.", now.name()),
            true,
        ),
        (now, _) => (format!("In use: {}.", now.name()), false),
    }
}

/// Whether the game is read in this run: "Read the game" as the running
/// monitor started with it (the switch may be changed, a restart pending),
/// or as set before monitoring starts. Always false in a build without the
/// game reader. The one switch governs reading the game and both game
/// actions.
pub fn reading(s: &Settings, env: &Env) -> bool {
    #[cfg(feature = "game")]
    {
        env.started.as_ref().unwrap_or(s).read_game
    }
    #[cfg(not(feature = "game"))]
    {
        let _ = (s, env);
        false
    }
}

/// The note on a setting that does nothing while the game is not read.
const NEEDS_READER: &str = "Needs \"Read the game\" (Settings, Game), which is off.";

/// `note`, or [`NEEDS_READER`] while the game is not read.
fn or_needs_reader(reading: bool, note: Option<(&str, bool)>) -> Option<(&str, bool)> {
    if reading {
        note
    } else {
        Some((NEEDS_READER, false))
    }
}

/// The line under a setting the monitor reads only at its start: plain
/// while unchanged, a warning once it differs from the running monitor's.
fn start_note(changed: bool, env: &Env) -> Option<(&'static str, bool)> {
    env.started.as_ref()?;
    Some(if changed {
        ("Changed: takes effect the next time ds3sm starts.", true)
    } else {
        ("Takes effect the next time ds3sm starts.", false)
    })
}

// ---------------------------------------------------------------------------
// A row
// ---------------------------------------------------------------------------

/// One settings row: `title`, one plain line `text` under it, an optional
/// `note` (the second flag draws it as a warning), and whatever `control`
/// adds at the right, laid out from the right edge inwards. `control_w` is
/// the width kept for the control. When that would leave the text less
/// than [`TEXT_MIN`], the control goes under the text instead.
pub fn row(
    ui: &mut Ui,
    title: &str,
    text: &str,
    note: Option<(&str, bool)>,
    control_w: f32,
    control: impl FnOnce(&mut Ui),
) {
    let note = note.map(|(s, warn)| (s, if warn { theme::WARN } else { theme::MUTED }));
    row_inked(ui, title, text, note, control_w, control);
}

/// [`row`] with the note in the colour given.
fn row_inked(
    ui: &mut Ui,
    title: &str,
    text: &str,
    note: Option<(&str, egui::Color32)>,
    control_w: f32,
    control: impl FnOnce(&mut Ui),
) {
    let width = ui.available_width();
    let stacked = control_w > 0.0 && width - control_w - theme::GAP_L < TEXT_MIN;
    let text_w = if stacked {
        width
    } else {
        (width - control_w - theme::GAP_L).max(120.0)
    };
    let lay = |ui: &Ui, s: &str, size: f32, ink| {
        ui.painter()
            .layout(s.to_owned(), theme::text(size), ink, text_w)
    };
    let title_g = lay(ui, title, theme::SIZE_BODY, theme::TEXT);
    let text_g = (!text.is_empty()).then(|| lay(ui, text, SIZE_LINE, theme::MUTED));
    let note_g = note.map(|(s, ink)| (lay(ui, s, SIZE_LINE, ink), ink));
    let lines_h = title_g.size().y
        + text_g.as_ref().map_or(0.0, |g| g.size().y + 2.0)
        + note_g.as_ref().map_or(0.0, |(g, _)| g.size().y + 2.0);
    let height = if stacked {
        lines_h + theme::GAP_S + theme::CONTROL_HEIGHT + 2.0 * ROW_PAD
    } else {
        lines_h.max(theme::CONTROL_HEIGHT) + 2.0 * ROW_PAD
    };
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    if ui.is_rect_visible(rect) {
        let mut y = if stacked {
            rect.top() + ROW_PAD
        } else {
            rect.center().y - lines_h / 2.0
        };
        let h = title_g.size().y;
        ui.painter()
            .galley(Pos2::new(rect.left(), y), title_g, theme::TEXT);
        y += h + 2.0;
        if let Some(g) = text_g {
            let h = g.size().y;
            ui.painter()
                .galley(Pos2::new(rect.left(), y), g, theme::MUTED);
            y += h + 2.0;
        }
        if let Some((g, ink)) = note_g {
            ui.painter().galley(Pos2::new(rect.left(), y), g, ink);
        }
        ui.painter().line_segment(
            [rect.left_bottom(), rect.right_bottom()],
            Stroke::new(1.0, theme::LINE),
        );
    }
    let place = if stacked {
        let top = rect.bottom() - ROW_PAD - theme::CONTROL_HEIGHT;
        Rect::from_min_max(
            Pos2::new(rect.left(), top),
            Pos2::new(rect.right(), top + theme::CONTROL_HEIGHT),
        )
    } else {
        Rect::from_min_max(Pos2::new(rect.right() - control_w, rect.top()), rect.max)
    };
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(place)
            .layout(Layout::right_to_left(Align::Center)),
    );
    control(&mut child);
}

/// A row whose control is a switch.
pub fn switch_row(ui: &mut Ui, title: &str, text: &str, note: Option<(&str, bool)>, on: &mut bool) {
    row(ui, title, text, note, SWITCH, |ui| {
        parts::switch(ui, on, title);
    });
}

/// The "Advanced" line of a category; returns whether its rows are shown.
pub fn advanced(ui: &mut Ui, state: &mut State) -> bool {
    let open = &mut state.advanced[state.category as usize];
    ui.add_space(ROW_PAD);
    let label = if *open { "Hide advanced" } else { "Advanced" };
    if parts::link(ui, label).clicked() {
        *open = !*open;
    }
    ui.add_space(ROW_PAD - 4.0);
    *open
}

// ---------------------------------------------------------------------------
// The categories
// ---------------------------------------------------------------------------

fn display(ui: &mut Ui, state: &mut State, w: &mut WindowSettings, env: &Env, reading: bool) {
    row(
        ui,
        "Player rows",
        "Simple shows ping only. Detailed adds jitter and lost replies.",
        None,
        CONTROL,
        |ui| {
            let names = ROW_MODES.map(|(_, name)| name);
            let mut chosen = ROW_MODES
                .iter()
                .position(|(mode, _)| *mode == w.rows)
                .unwrap_or(0);
            if parts::dropdown(ui, &mut chosen, &names, "Player rows") {
                w.rows = ROW_MODES[chosen].0;
            }
        },
    );
    switch_row(
        ui,
        "Keep every row expanded",
        "Always show equipment and stats under each player.",
        None,
        &mut w.keep_expanded,
    );
    if cfg!(feature = "game") {
        row(
            ui,
            "Lead with",
            "Which name is larger on a row.",
            or_needs_reader(reading, None),
            CONTROL,
            |ui| {
                let mut chosen = usize::from(w.lead == LeadName::Steam);
                let names = ["Character name", "Steam name"];
                if parts::dropdown(ui, &mut chosen, &names, "Lead with") {
                    w.lead = [LeadName::Character, LeadName::Steam][chosen];
                }
            },
        );
    }
    row(
        ui,
        "Size",
        "Scales text and controls. Ctrl + and Ctrl − also work.",
        None,
        CONTROL,
        |ui| {
            let names = SIZES.map(|s| format!("{s} %"));
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            let mut chosen = nearest(&SIZES, w.size_percent);
            if parts::dropdown(ui, &mut chosen, &names, "Size") {
                w.size_percent = SIZES[chosen];
            }
        },
    );
    let off_in_windows = (!env.windows_animations).then_some((
        "Windows has animations switched off, so nothing moves here either.",
        false,
    ));
    switch_row(
        ui,
        "Animations",
        "Follows the Windows setting unless turned off here.",
        off_in_windows,
        &mut w.animations,
    );
    if advanced(ui, state) {
        switch_row(
            ui,
            "Windows title bar",
            "Use Windows' own title bar instead of the one merged with the tabs. Try it if \
             dragging, snapping or resizing misbehaves.",
            None,
            &mut w.native_title_bar,
        );
    }
}

fn alerts(ui: &mut Ui, w: &mut WindowSettings, reading: bool) {
    ui.add_space(ROW_PAD);
    ui.add(
        egui::Label::new(
            egui::RichText::new(
                "Toasts appear at the bottom right of this window. The answer to something you \
                 did yourself, like a block with its Undo, always shows.",
            )
            .size(SIZE_LINE)
            .color(theme::MUTED),
        )
        .wrap(),
    );
    ui.add_space(ROW_PAD - 4.0);
    let t = &mut w.toasts;
    switch_row(
        ui,
        "Blocked player connected",
        "When someone on a block list joins your session.",
        None,
        &mut t.blocked,
    );
    switch_row(
        ui,
        "Probably blocked you",
        "When a player's attempts to connect keep ending within seconds.",
        None,
        &mut t.blocked_you,
    );
    if cfg!(feature = "game") {
        switch_row(
            ui,
            "Game warnings",
            "An ID that does not match, a blocked ID in the game, an invisible player.",
            or_needs_reader(reading, None),
            &mut t.game_warnings,
        );
    }
    switch_row(
        ui,
        "Thorough check finished",
        "When a check you started ends while another page is open.",
        None,
        &mut t.check,
    );
    ui.add_space(ROW_PAD);
    ui.add(
        egui::Label::new(
            egui::RichText::new(
                "A short, quiet sound when an alert appears, also while this window is \
                 minimised.",
            )
            .size(SIZE_LINE)
            .color(theme::MUTED),
        )
        .wrap(),
    );
    ui.add_space(ROW_PAD - 4.0);
    let s = &mut w.sounds;
    let (safety, lag) = (s.safety, s.lag);
    switch_row(
        ui,
        "Sound for safety alerts",
        if cfg!(feature = "game") {
            "A blocked player connected, a player has probably blocked you, invalid stats, \
             a game warning."
        } else {
            "A blocked player connected, a player has probably blocked you."
        },
        None,
        &mut s.safety,
    );
    switch_row(
        ui,
        "Sound for lag alerts",
        "Several players stalled together, your connection unsteady, a player's ping \
         turning bad.",
        None,
        &mut s.lag,
    );
    // Switched on: hear it once.
    if s.safety && !safety {
        super::sound::play(super::sound::Sound::Safety);
    } else if s.lag && !lag {
        super::sound::play(super::sound::Sound::Lag);
    }
}

fn blocking(ui: &mut Ui, state: &mut State, s: &mut Settings) {
    switch_row(
        ui,
        "Enforce blocks",
        "Cut the connection to a blocked player with Windows Firewall rules. The rules are \
         removed when ds3sm closes.",
        None,
        &mut s.enforce,
    );
    if advanced(ui, state) {
        switch_row(
            ui,
            "Block back",
            "Also cut a player who has probably blocked you, for the rest of the run. The game \
             can still match you again; a temporary Steam block stops that.",
            None,
            &mut s.block_back,
        );
        switch_row(
            ui,
            "Remember who blocked you",
            "Keep those marks in the player history between runs. Off, they last for the run \
             only.",
            None,
            &mut s.blocked_me_keep,
        );
    }
}

/// What the pictures' reader has found so far, under the switch.
#[cfg(feature = "game")]
fn icons_note(on: bool) -> Option<(&'static str, bool)> {
    use super::gameicons::Status;
    if !on {
        return None;
    }
    match super::gameicons::status() {
        Status::Off | Status::Waiting => None,
        Status::Loose => Some(("Reading them from the game's unpacked files.", false)),
        Status::Archive => Some(("Reading them from the game's archive.", false)),
        Status::NotFound(why) => Some((why, false)),
    }
}

/// The Borderless switch's description. `optimized`: this Windows has
/// "Optimizations for windowed games" (Windows 11 22H2 or newer), which is
/// what makes a borderless window as responsive as fullscreen.
fn borderless_text(optimized: bool) -> &'static str {
    if optimized {
        "Keep Dark Souls III borderless on its monitor while ds3sm runs. Also turns on Windows' \
         optimizations for windowed games for the game, if nothing is set for it: that counts \
         from the game's next start."
    } else {
        "Keep Dark Souls III borderless on its monitor while ds3sm runs. On this version of \
         Windows the game's own fullscreen mode is more responsive: a borderless window adds \
         a little delay here, in return for easy switching between windows. Windows 11 \
         (22H2 or newer) has no such delay."
    }
}

/// Room for the guide's link.
const GUIDE_W: f32 = 120.0;

/// Which of the two settings above suits this Windows, in a sentence; the
/// guide has the rest (driver and Windows settings). `optimized` as for
/// [`borderless_text`].
fn display_advice(optimized: bool) -> &'static str {
    if optimized {
        "For the lowest input delay on this PC, use the borderless window: it is as fast as \
         fullscreen here, and switching windows is instant. The guide lists the graphics \
         driver and Windows settings that go with it."
    } else {
        "For the lowest input delay on this version of Windows, use the game's own fullscreen \
         mode with the highest refresh rate setting above. The guide lists the graphics \
         driver and Windows settings that go with it."
    }
}

fn game(ui: &mut Ui, state: &mut State, s: &mut Settings, env: &Env, out: &mut Vec<Act>) {
    switch_row(
        ui,
        "Borderless game window",
        borderless_text(crate::borderless::optimization_here()),
        None,
        &mut s.borderless,
    );
    switch_row(
        ui,
        "Highest refresh rate in fullscreen",
        "In its own fullscreen mode the game sets your monitor to 60 Hz. With this on, ds3sm \
         switches the monitor to its highest refresh rate whenever the game is in front, and \
         again each time you come back to it. The screen goes black for a moment at each \
         switch. Not needed with the borderless window on Windows 11.",
        None,
        &mut s.max_refresh,
    );
    row(
        ui,
        "Display settings guide",
        display_advice(crate::borderless::optimization_here()),
        None,
        GUIDE_W,
        |ui| {
            if parts::link(ui, "Open the guide").clicked() {
                out.push(Act::OpenDisplayGuide);
            }
        },
    );
    #[cfg(feature = "game")]
    {
        let started = env.started.as_ref();
        let changed = started.is_some_and(|b| b.read_game != s.read_game);
        switch_row(
            ui,
            "Read the game",
            READ_GAME_LINE,
            start_note(changed, env),
            &mut s.read_game,
        );
    }
    // Takes effect at once (the monitor reloads the settings file), needs
    // no game memory, and is in every build.
    switch_row(
        ui,
        "Find shared copies",
        "Find out whether a player's copy of the game is lent by another account. From \
         Steam's own answer when a player joins.",
        None,
        &mut s.owner_reader,
    );
    #[cfg(feature = "game")]
    {
        let reading = reading(s, env);
        switch_row(
            ui,
            "Show the game's icons",
            "Items and covenants with the game's own pictures, read from your installed game's \
             files. None are part of ds3sm. Off shows plain outlines.",
            or_needs_reader(reading, icons_note(s.window.game_icons)),
            &mut s.window.game_icons,
        );
    }
    if advanced(ui, state) {
        let changed = env
            .started
            .as_ref()
            .is_some_and(|b| b.tcp_fallback != s.tcp_fallback);
        switch_row(
            ui,
            "Follow Steam's TCP fallback",
            "Keep measuring a player when Steam moves the session from UDP to a direct TCP \
             connection.",
            start_note(changed, env),
            &mut s.tcp_fallback,
        );
    }
    // Shown with the advanced rows folded too: one of them may be what
    // was changed.
    if restart_due(s, env) {
        row(
            ui,
            "Restart ds3sm",
            "A setting above was changed that is read when ds3sm starts. Restarting ends this \
             run and begins a new one.",
            None,
            RESTART_W,
            |ui| {
                if parts::button(ui, ButtonKind::Plain, None, "Restart ds3sm").clicked() {
                    out.push(Act::Restart);
                }
            },
        );
    }
}

/// The line under the "Read the game" switch.
#[cfg(feature = "actions")]
const READ_GAME_LINE: &str = "Characters, levels and equipment, read from the game's memory. \
                              Also governs both game actions (Settings, Actions). Off gives the \
                              network-only view.";
#[cfg(all(feature = "game", not(feature = "actions")))]
const READ_GAME_LINE: &str = "Characters, levels and equipment, read from the game's memory. Off \
                              gives the network-only view.";

/// Width kept for the "Restart ds3sm" button.
const RESTART_W: f32 = 150.0;

/// Whether a Game setting that the monitor reads only at its start
/// differs from what the running monitor started with.
fn restart_due(s: &Settings, env: &Env) -> bool {
    env.started.as_ref().is_some_and(|b| {
        #[cfg(feature = "game")]
        if b.read_game != s.read_game {
            return true;
        }
        b.tcp_fallback != s.tcp_fallback
    })
}

/// Width of a hotkey's key button.
const KEY_W: f32 = 136.0;
/// When the hotkeys count, as the "Active" dropdown names it.
const ACTIVE: [&str; 2] = ["While the game or ds3sm is in front", "Everywhere"];
/// What the master switch's row says when Windows did not deliver the keys.
const NOT_READ: &str = "Windows did not let ds3sm read the keys.";

/// A hotkey's key button: its key, "Not set", or "Press a key…" while it
/// waits for one. Returns whether it was pressed.
fn key_button(
    ui: &mut Ui,
    width: f32,
    h: &HotkeySettings,
    f: Function,
    capture: Option<Function>,
) -> bool {
    let waiting = capture == Some(f);
    let key = hotkeys::key_of(h, f);
    let text = match key {
        _ if waiting => "Press a key…".to_owned(),
        Some(key) => key.to_string(),
        None => "Not set".to_owned(),
    };
    let response = parts::key_button(ui, width, &text, key.is_some(), waiting, &f.label());
    // The key in full, since a long one ends in "…" on the button.
    let tip = match key {
        _ if waiting => "Hold the keys together, then let go. Escape cancels; Backspace \
                         leaves it without one."
            .to_owned(),
        Some(key) => format!("{key}. Set the key."),
        None => "Set the key.".to_owned(),
    };
    parts::tooltip(response, &tip).clicked()
}

/// A hotkey's row: its name and line, its key button at the right. Returns
/// whether the button was pressed.
fn key_row(
    ui: &mut Ui,
    h: &HotkeySettings,
    f: Function,
    capture: Option<Function>,
    reading: bool,
) -> bool {
    let mut hit = false;
    row(
        ui,
        &f.label(),
        f.line(),
        key_note(f, reading),
        KEY_W,
        |ui| {
            hit = key_button(ui, KEY_W, h, f, capture);
        },
    );
    hit
}

/// The note on a hotkey's row: what the game actions' keys do while the
/// game is not read.
fn key_note(f: Function, reading: bool) -> Option<(&'static str, bool)> {
    #[cfg(feature = "actions")]
    if !reading {
        match f {
            Function::RefreshBlocks => return Some((NEEDS_READER, false)),
            Function::Leave => {
                return Some((
                    "With \"Read the game\" off, it leaves by the firewall.",
                    false,
                ));
            }
            _ => {}
        }
    }
    let _ = (f, reading);
    None
}

/// The row of the five Expand or the five Details keys (`slot` gives the
/// function of player 1 to 5): name and line, then the five key buttons
/// side by side, each under its player's number. Returns the function
/// whose button was pressed.
fn key_group(
    ui: &mut Ui,
    title: &str,
    h: &HotkeySettings,
    slot: impl Fn(u8) -> Function,
    capture: Option<Function>,
) -> Option<Function> {
    let slots = hotkeys::SLOTS;
    let width = ui.available_width();
    let lay = |ui: &Ui, s: &str, size: f32, ink| {
        ui.painter()
            .layout(s.to_owned(), theme::text(size), ink, width)
    };
    let title_g = lay(ui, title, theme::SIZE_BODY, theme::TEXT);
    let text_g = lay(ui, slot(1).line(), SIZE_LINE, theme::MUTED);
    let number_g = |ui: &Ui, n: u8| {
        ui.painter().layout_no_wrap(
            format!("Player {n}"),
            theme::text(theme::SIZE_SMALL),
            theme::MUTED,
        )
    };
    let number_h = number_g(ui, 1).size().y;
    let lines_h = title_g.size().y + text_g.size().y + 2.0;
    let height = ROW_PAD
        + lines_h
        + theme::GAP_S
        + number_h
        + theme::GAP_XS
        + theme::CONTROL_HEIGHT
        + ROW_PAD;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let mut y = rect.top() + ROW_PAD;
    for g in [title_g, text_g] {
        let line_h = g.size().y;
        ui.painter()
            .galley(Pos2::new(rect.left(), y), g, theme::TEXT);
        y += line_h + 2.0;
    }
    y += theme::GAP_S - 2.0;
    ui.painter().line_segment(
        [rect.left_bottom(), rect.right_bottom()],
        Stroke::new(1.0, theme::LINE),
    );
    let gaps = f32::from(slots - 1) * theme::GAP_S;
    let column = ((width - gaps) / f32::from(slots)).min(KEY_W);
    let mut hit = None;
    for n in 1..=slots {
        let x = rect.left() + f32::from(n - 1) * (column + theme::GAP_S);
        ui.painter()
            .galley(Pos2::new(x, y), number_g(ui, n), theme::MUTED);
        let place = Rect::from_min_size(
            Pos2::new(x, y + number_h + theme::GAP_XS),
            Vec2::new(column, theme::CONTROL_HEIGHT),
        );
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(place)
                .layout(Layout::left_to_right(Align::Center)),
        );
        if key_button(&mut child, column, h, slot(n), capture) {
            hit = Some(slot(n));
        }
    }
    hit
}

/// The Hotkeys category: the switch, the question asked when it is first
/// turned on, when the keys count, and one row per function (the five
/// Expand and the five Details keys share one each).
fn hotkey_rows(ui: &mut Ui, state: &mut State, h: &mut HotkeySettings, env: &Env, reading: bool) {
    switch_row(
        ui,
        "Hotkeys",
        "Keys that work while you play. All off until you switch them on. The game receives \
         these keys too. To set one, press its button and hold the keys; Esc cancels, \
         Backspace clears it.",
        (h.enabled && env.hotkeys_failed).then_some((NOT_READ, true)),
        &mut h.enabled,
    );
    if h.enabled && !h.chosen {
        ui.add_space(theme::GAP_M);
        let mut answer = None;
        parts::card(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                egui::RichText::new("Start with the suggested keys, or set each one yourself?")
                    .font(theme::strong(theme::SIZE_BODY))
                    .color(theme::TEXT),
            );
            ui.add_space(theme::GAP_XS);
            ui.add(
                egui::Label::new(
                    egui::RichText::new(
                        "The suggested keys are E or D held with a digit for a player, and Ctrl \
                         with Alt or Shift and a letter for the rest. \
                         Either way, each key can be changed below.",
                    )
                    .size(SIZE_LINE)
                    .color(theme::MUTED),
                )
                .wrap(),
            );
            ui.add_space(theme::GAP_M);
            ui.horizontal(|ui| {
                if parts::button(ui, ButtonKind::Primary, None, "Use the suggested keys").clicked()
                {
                    answer = Some(true);
                }
                if parts::button(ui, ButtonKind::Plain, None, "Set my own").clicked() {
                    answer = Some(false);
                }
            });
        });
        ui.add_space(theme::GAP_S);
        match answer {
            Some(true) => hotkeys::use_suggested(h),
            Some(false) => hotkeys::clear_all(h),
            None => {}
        }
        if answer.is_some() {
            h.chosen = true;
        }
    }
    let widest = ACTIVE
        .iter()
        .map(|s| {
            ui.painter()
                .layout_no_wrap((*s).to_owned(), theme::text(theme::SIZE_BODY), theme::TEXT)
                .size()
                .x
        })
        .fold(0.0, f32::max);
    // As `parts::dropdown` sizes itself: gap, text, gap, its icon, gap.
    let active_w = widest + 3.0 * theme::GAP_S + 16.0;
    row(ui, "Active", "When the keys count.", None, active_w, |ui| {
        let mut chosen = usize::from(h.everywhere);
        if parts::dropdown(ui, &mut chosen, &ACTIVE, "Active") {
            h.everywhere = chosen == 1;
        }
    });

    let capture = state.capture;
    let mut hit = None;
    for f in Function::ALL.iter().copied() {
        match f {
            Function::Expand(1) => {
                let got = key_group(ui, "Expand player 1 to 5", h, Function::Expand, capture);
                hit = hit.or(got);
            }
            Function::Details(1) => {
                let got = key_group(
                    ui,
                    "Details of player 1 to 5",
                    h,
                    Function::Details,
                    capture,
                );
                hit = hit.or(got);
            }
            Function::Expand(_) | Function::Details(_) => {}
            f => {
                if key_row(ui, h, f, capture, reading) {
                    hit = Some(f);
                }
            }
        }
    }
    match hit {
        // A second press on the waiting button stops waiting.
        Some(f) => state.capture = (capture != Some(f)).then_some(f),
        // A click anywhere else stops it too.
        None if capture.is_some() && ui.input(|i| i.pointer.any_click()) => state.capture = None,
        None => {}
    }

    if advanced(ui, state) {
        let mut suggested = false;
        let mut clear = false;
        row(
            ui,
            "Suggested keys",
            "Give every function its suggested key. Keys you set yourself are replaced.",
            None,
            CONTROL,
            |ui| {
                suggested =
                    parts::button(ui, ButtonKind::Plain, None, "Use the suggested keys").clicked();
            },
        );
        row(
            ui,
            "Clear all keys",
            "Leave every function without a key.",
            None,
            CONTROL,
            |ui| {
                clear = parts::button(ui, ButtonKind::Plain, None, "Clear all").clicked();
            },
        );
        if suggested {
            hotkeys::use_suggested(h);
            h.chosen = true;
        }
        if clear {
            hotkeys::clear_all(h);
            h.chosen = true;
        }
        if suggested || clear {
            state.capture = None;
        }
    }
}

/// The home location's two fields. Typing is kept as typed; it becomes the
/// setting when the keyboard leaves both fields.
fn home(ui: &mut Ui, state: &mut State, s: &mut Settings, env: &Env) {
    let saved = (s.home_lat, s.home_lon);
    if state.home_shown != Some(saved) {
        let text = |v: Option<f64>| v.map_or(String::new(), |v| v.to_string());
        state.lat = text(saved.0);
        state.lon = text(saved.1);
        state.home_shown = Some(saved);
        state.home_wrong = None;
    }
    // What is wrong in red; otherwise what is in use, quietly.
    let note = match state.home_wrong {
        Some(wrong) => (wrong.text(), theme::BAD),
        None => (home_note(s.home().is_some(), env), theme::MUTED),
    };
    let mut left = false;
    let mut typing = false;
    row_inked(
        ui,
        "Home location",
        "Your own latitude and longitude, for distances and the fastest possible ping. Left \
         empty, they are estimated from your connection at each start.",
        Some(note),
        CONTROL,
        |ui| {
            let size = Vec2::new(2.0 * HOME_FIELD + theme::GAP_S, theme::CONTROL_HEIGHT);
            // Left to right, so Tab goes from latitude to longitude.
            ui.allocate_ui_with_layout(size, Layout::left_to_right(Align::Center), |ui| {
                for (text, hint) in [(&mut state.lat, "Latitude"), (&mut state.lon, "Longitude")] {
                    let field = parts::field(ui, text, hint, None, HOME_FIELD);
                    left |= field.lost_focus();
                    typing |= field.has_focus();
                }
            });
        },
    );
    if !left || typing {
        return;
    }
    match parse_home(&state.lat, &state.lon) {
        Ok(home) => {
            s.home_lat = home.map(|h| h.0);
            s.home_lon = home.map(|h| h.1);
            state.home_shown = Some((s.home_lat, s.home_lon));
            state.home_wrong = None;
        }
        // Not saved: the setting stays as it was.
        Err(wrong) => state.home_wrong = Some(wrong),
    }
}

fn data_rows(ui: &mut Ui, state: &mut State, s: &mut Settings, env: &Env, out: &mut Vec<Act>) {
    home(ui, state, s, env);
    let (note, warn) = database_note(env);
    row(
        ui,
        "Player places",
        "Country and province or state, from a database in the geo folder. GeoLite2 City is \
         usually more accurate: download it from MaxMind with your own free account, then \
         choose the file. ds3sm copies it and downloads nothing itself.",
        Some((&note, warn)),
        CONTROL,
        |ui| {
            ui.add_enabled_ui(!env.adding, |ui| {
                if parts::button(ui, ButtonKind::Plain, None, "Choose file…").clicked() {
                    out.push(Act::ChooseDatabase);
                }
            });
            if parts::link(ui, "MaxMind").clicked() {
                out.push(Act::OpenGeolitePage);
            }
        },
    );
    let days = s.window.purge_after();
    let note = purge_note(days, env);
    row(
        ui,
        "Delete old run files",
        "Run files older than this are deleted when ds3sm starts. The player history, notes \
         and blocks are never deleted.",
        note.as_ref().map(|(text, warn)| (text.as_str(), *warn)),
        CONTROL,
        |ui| {
            let now = days.unwrap_or(0);
            // An age written into the file by hand is offered as it is.
            let mut ages = PURGE_DAYS.to_vec();
            if !ages.contains(&now) {
                ages.push(now);
                ages.sort_unstable();
            }
            let names: Vec<String> = ages.iter().map(|d| purge_label(*d)).collect();
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            let mut chosen = ages.iter().position(|d| *d == now).unwrap_or(0);
            if parts::dropdown(ui, &mut chosen, &names, "Delete old run files") {
                s.window.purge_days = Some(ages[chosen]);
            }
        },
    );
    row(ui, "Data folder", &env.data_dir, None, CONTROL, |ui| {
        if parts::button(ui, ButtonKind::Plain, None, "Open folder").clicked() {
            out.push(Act::OpenDataFolder);
        }
        if parts::button(ui, ButtonKind::Quiet, None, "Copy path").clicked() {
            out.push(Act::Copy(env.data_dir.clone()));
        }
    });
    row(
        ui,
        "Settings file",
        &env.settings_file,
        None,
        CONTROL,
        |ui| {
            if parts::button(ui, ButtonKind::Quiet, None, "Copy path").clicked() {
                out.push(Act::Copy(env.settings_file.clone()));
            }
        },
    );
    report_row(ui, state, out);
}

/// The problem report: one zip file with what is needed to look into a
/// problem (`report.rs`).
fn report_row(ui: &mut Ui, state: &State, out: &mut Vec<Act>) {
    let note = state.report_busy.then_some(("Making the report…", false));
    row(
        ui,
        "Problem report",
        "Puts the build, Windows version, settings, logs and the latest run with players into \
         one zip file in the reports folder, to keep with your notes on a problem. Do not post \
         it publicly. Run files hold the \
         names and Steam IDs of the players you met and your own Steam ID; your home location \
         is left out.",
        note,
        REPORT_CONTROL,
        |ui| {
            ui.add_enabled_ui(!state.report_busy, |ui| {
                if parts::button(ui, ButtonKind::Plain, None, "Export report").clicked() {
                    out.push(Act::ExportReport { week: false });
                }
                if parts::button(ui, ButtonKind::Quiet, None, "With last 7 days").clicked() {
                    out.push(Act::ExportReport { week: true });
                }
            });
        },
    );
}

/// The About category: the program's name and its build label.
fn about(ui: &mut Ui) {
    row(ui, "ds3sm", &crate::version::label(), None, 0.0, |_| {});
}

// ---------------------------------------------------------------------------
// The page
// ---------------------------------------------------------------------------

/// Draw the page into `ui` (the whole area between the bar and the
/// footer). `settings` is changed in place; the rest of what the user
/// asked for is returned.
pub fn show(ui: &mut Ui, state: &mut State, settings: &mut Settings, env: &Env) -> Vec<Act> {
    let mut out = Vec::new();
    let rows = categories(ui, state);
    let mut body = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rows)
            .layout(Layout::top_down(Align::Min)),
    );
    if state.category == Category::Overlay {
        // The preview stays put above the rows, which scroll under it.
        body.spacing_mut().item_spacing.y = 0.0;
        let width = body.available_width() - 22.0;
        let page_h = body.available_height();
        body.allocate_ui_with_layout(Vec2::new(width, 0.0), Layout::top_down(Align::Min), |ui| {
            ui.set_max_width(width);
            super::overlay::page::pinned(ui, &mut state.overlay, settings, page_h);
        });
    }
    egui::ScrollArea::vertical()
        .id_salt(("settings", state.category as usize))
        .auto_shrink([false, false])
        .show(&mut body, |ui| {
            // Room for the scroll bar beside the controls.
            ui.set_max_width(ui.available_width() - 22.0);
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.add_space(6.0);
            let reading = reading(settings, env);
            match state.category {
                Category::Display => display(ui, state, &mut settings.window, env, reading),
                Category::Overlay => {
                    super::overlay::page::show(ui, &mut state.overlay, settings);
                }
                Category::Alerts => alerts(ui, &mut settings.window, reading),
                Category::Blocking => blocking(ui, state, settings),
                Category::Game => game(ui, state, settings, env, &mut out),
                // Drawn by the window (`App::actions_page`).
                #[cfg(feature = "actions")]
                Category::Actions => {}
                Category::Hotkeys => {
                    hotkey_rows(ui, state, &mut settings.window.hotkeys, env, reading);
                }
                Category::Data => data_rows(ui, state, settings, env, &mut out),
                Category::About => about(ui),
            }
            ui.add_space(theme::GAP_L);
        });
    out
}

/// Draw the list of categories down the left of `ui` (the whole area
/// between the bar and the footer) and take a click on one. Returns the
/// area right of it, where the chosen category's rows go.
pub fn categories(ui: &mut Ui, state: &mut State) -> Rect {
    let full = ui.available_rect_before_wrap();
    ui.allocate_rect(full, Sense::hover());

    let list = Rect::from_min_size(full.min, Vec2::new(CATEGORIES, full.height()));
    ui.painter().line_segment(
        [list.right_top(), list.right_bottom()],
        Stroke::new(1.0, theme::LINE),
    );
    let mut side = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(list.shrink2(Vec2::new(theme::GAP_S, 10.0)))
            .layout(Layout::top_down(Align::Min)),
    );
    side.spacing_mut().item_spacing.y = 2.0;
    for category in Category::ALL {
        let chosen = state.category == category;
        if parts::section_item(&mut side, chosen, category.label()).clicked() {
            state.category = category;
        }
    }

    Rect::from_min_max(
        Pos2::new(list.right() + 22.0, full.top()),
        Pos2::new(full.right(), full.bottom()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env() -> Env {
        Env {
            data_dir: String::new(),
            settings_file: String::new(),
            database: Database::DbIp,
            database_started: None,
            database_waiting: false,
            adding: false,
            purge_here: true,
            purge: (0, 0),
            windows_animations: true,
            started: None,
            hotkeys_failed: false,
        }
    }

    #[test]
    fn the_game_is_read_as_the_running_monitor_started() {
        let game = cfg!(feature = "game");
        #[allow(unused_mut)]
        let mut s = Settings::default();
        #[allow(unused_mut)]
        let mut env = env();
        assert_eq!(reading(&s, &env), game, "on at first");
        #[cfg(feature = "game")]
        {
            // Before monitoring starts the switch counts as it is.
            s.read_game = false;
            assert!(!reading(&s, &env));
            // Once started, what the monitor started with, until a restart.
            env.started = Some(Settings::default());
            assert!(reading(&s, &env));
            s.read_game = true;
            env.started = Some(Settings {
                read_game: false,
                ..Settings::default()
            });
            assert!(!reading(&s, &env));
        }
        // The note that takes the place of a setting's own.
        let own = Some(("own", true));
        assert_eq!(or_needs_reader(true, own), own);
        assert_eq!(or_needs_reader(false, own), Some((NEEDS_READER, false)));
        assert_eq!(or_needs_reader(false, None), Some((NEEDS_READER, false)));
    }

    #[cfg(feature = "actions")]
    #[test]
    fn the_game_actions_keys_say_what_they_do_without_the_reader() {
        assert_eq!(key_note(Function::RefreshBlocks, true), None);
        assert_eq!(
            key_note(Function::RefreshBlocks, false),
            Some((NEEDS_READER, false))
        );
        assert!(
            key_note(Function::Leave, false)
                .unwrap()
                .0
                .contains("firewall")
        );
        assert_eq!(key_note(Function::ClosePanel, false), None);
    }

    #[test]
    fn a_home_location_is_both_values_or_neither() {
        assert_eq!(parse_home("", "  "), Ok(None));
        assert_eq!(parse_home("48.5", "-1.25"), Ok(Some((48.5, -1.25))));
        // A decimal comma, as many keyboards type it.
        assert_eq!(parse_home(" 48,5 ", "2"), Ok(Some((48.5, 2.0))));
        assert_eq!(parse_home("-90", "180"), Ok(Some((-90.0, 180.0))));
        for (lat, lon, wrong) in [
            ("48.5", "", HomeError::OneField),
            ("", "2", HomeError::OneField),
            ("91", "2", HomeError::Latitude),
            ("-90.5", "2", HomeError::Latitude),
            ("48", "181", HomeError::Longitude),
            ("48", "-180,5", HomeError::Longitude),
            ("north", "2", HomeError::Latitude),
            ("NaN", "2", HomeError::Latitude),
            ("inf", "2", HomeError::Latitude),
            // The latitude is named first.
            ("100", "200", HomeError::Latitude),
        ] {
            assert_eq!(parse_home(lat, lon), Err(wrong), "{lat} {lon}");
        }
        assert_eq!(
            HomeError::OneField.text(),
            "Fill in both fields, or leave both empty."
        );
    }

    #[test]
    fn the_home_row_says_what_is_in_use_never_the_estimate() {
        let mut e = env();
        assert_eq!(home_note(true, &e), "In use: your own coordinates.");
        let estimated = "In use: estimated from your connection at each start.";
        assert_eq!(home_note(false, &e), estimated);
        // A running monitor started with coordinates keeps them until it
        // starts again.
        e.started = Some(Settings {
            home_lat: Some(48.5),
            home_lon: Some(2.0),
            ..Settings::default()
        });
        assert_eq!(
            home_note(false, &e),
            format!("{estimated} Takes effect the next time ds3sm starts.")
        );
        // Coordinates typed in are taken at once.
        assert_eq!(home_note(true, &e), "In use: your own coordinates.");
        for note in [home_note(false, &e), home_note(true, &e)] {
            let words = note.replace("ds3sm", "");
            assert!(!words.chars().any(|c| c.is_ascii_digit()), "{note}");
        }
    }

    #[test]
    fn the_purge_row_says_what_would_happen() {
        let mut e = env();
        // Off: nothing to say.
        assert_eq!(purge_note(None, &e), None);
        let said = |e: &Env| purge_note(Some(30), e).unwrap();
        assert_eq!(said(&e), ("No run file is old enough yet.".into(), false));
        e.purge = (1, 5 * 1024 * 1024);
        assert_eq!(
            said(&e).0,
            "1 run file (5 MB) is old enough and goes at the next start."
        );
        e.purge = (14, 310 * 1024 * 1024);
        assert_eq!(
            said(&e),
            (
                "14 run files (310 MB) are old enough and go at the next start.".into(),
                true
            )
        );
        // Another folder than ds3sm's own: never, whatever is there.
        e.purge_here = false;
        assert!(said(&e).0.starts_with("Not active here"));
    }

    #[test]
    fn the_database_row_says_which_is_used_and_from_when() {
        let mut e = env();
        assert_eq!(
            database_note(&e),
            ("In use: DB-IP City Lite.".into(), false)
        );
        e.database_started = Some(Database::DbIp);
        assert_eq!(database_note(&e).0, "In use: DB-IP City Lite.");
        // Added while a monitor runs on the other one.
        e.database = Database::GeoLite;
        assert_eq!(
            database_note(&e),
            (
                "GeoLite2 City is used from the next start of ds3sm.".into(),
                true
            )
        );
        // The old file was in use: the new one waits.
        e.database_waiting = true;
        assert!(database_note(&e).0.starts_with("GeoLite2 City was added"));
        e.adding = true;
        assert_eq!(database_note(&e).0, "Checking and copying the file…");
        let mut e = env();
        e.database = Database::None;
        assert!(database_note(&e).1);
    }

    #[test]
    fn a_start_only_setting_is_marked_once_it_differs() {
        let mut e = env();
        // No monitor yet: the setting applies to its start, nothing to say.
        assert_eq!(start_note(true, &e), None);
        e.started = Some(Settings::default());
        assert_eq!(start_note(false, &e).map(|n| n.1), Some(false));
        let (text, warn) = start_note(true, &e).unwrap();
        assert!(warn && text.starts_with("Changed"));
    }

    #[test]
    fn the_display_advice_names_the_mode_for_the_windows_version() {
        assert!(display_advice(true).contains("use the borderless window"));
        assert!(display_advice(false).contains("fullscreen"));
        assert!(crate::win::DISPLAY_GUIDE.ends_with("/guides/display-settings.md"));
    }

    #[test]
    fn the_borderless_text_fits_the_windows_version() {
        assert!(borderless_text(true).contains("optimizations for windowed games"));
        let old = borderless_text(false);
        assert!(old.contains("fullscreen mode is more responsive"));
        assert!(!old.contains("turns on"));
    }

    #[test]
    fn a_restart_is_offered_once_a_start_only_setting_differs() {
        let mut e = env();
        let mut s = Settings::default();
        // No monitor yet: nothing to restart for.
        s.tcp_fallback = !s.tcp_fallback;
        assert!(!restart_due(&s, &e));
        e.started = Some(Settings::default());
        assert!(restart_due(&s, &e));
        s.tcp_fallback = !s.tcp_fallback;
        assert!(!restart_due(&s, &e));
        // A setting that applies at once asks for no restart.
        s.borderless = !s.borderless;
        assert!(!restart_due(&s, &e));
        // Nor does "Find shared copies".
        s.owner_reader = !s.owner_reader;
        assert!(!restart_due(&s, &e));
        #[cfg(feature = "game")]
        {
            s.read_game = !s.read_game;
            assert!(restart_due(&s, &e));
        }
    }

    #[test]
    fn dropdown_choices() {
        assert_eq!(nearest(&SIZES, 100), 1);
        assert_eq!(nearest(&SIZES, 104), 1);
        assert_eq!(nearest(&SIZES, 400), 6);
        assert_eq!(purge_label(0), "Never");
        assert_eq!(purge_label(30), "After 30 days");
        assert_eq!(purge_label(365), "After 1 year");
        assert_eq!(purge_label(45), "After 45 days");
        let at = if cfg!(feature = "actions") { 6 } else { 5 };
        assert_eq!(Category::ALL.map(Category::label)[at], "Hotkeys");
        assert_eq!(Category::ALL.map(Category::label)[at + 1], "Data");
    }
}
