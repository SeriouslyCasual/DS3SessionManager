//! The actions area (`actions` feature): what this build may do in the game,
//! shown and asked for in the window.
//!
//! Everything the actions add to the window lives in this file, so a build
//! without the feature holds none of its words. Other files only have
//! small `#[cfg(feature = "actions")]` hooks that call in here:
//!
//! - the Actions page ([`App::actions_page`]): the state of the actions,
//!   the two things they do (leave the session, refresh the game's block
//!   list) with their switches, and the action log;
//! - the top bar's Leave button ([`bar_button`], placed by `shell::bar`);
//! - the toasts for new results and the page's upkeep
//!   ([`App::actions_frame`]);
//! - the Session page's strip during a leave through the game
//!   ([`leaving_strip`]);
//! - what the user asked for (`detail::Action::Leave`, `RefreshBlocks`,
//!   `SetSwitches`, carried out by [`App::apply_action`]);
//! - the two hotkeys of this area, their names and what they do
//!   ([`HOTKEY_LEAVE`], [`HOTKEY_REFRESH`], [`App::hotkey_leave`],
//!   [`App::hotkey_refresh`]): the Leave key leaves at once, without the
//!   button's second press.
//!
//! # Leave in two steps
//!
//! The first press arms the button: it says "Confirm leave" for
//! [`ARMED_FOR`], then falls back by itself; a second press in that time
//! leaves. Escape or the window losing the focus disarms it. While armed
//! the window asks for one repaint at the moment it falls back, and none
//! otherwise. Leave can be pressed whenever a monitored game runs and no
//! leave is in progress: when the game's own leave is not ready the monitor
//! leaves by the firewall, and the tooltip and the page say so beforehand.
//!
//! # The switches
//!
//! The two switches of `ds3sm-actions.toml` are written at once on a change
//! (`crate::actions::save_switches`) and a running monitor is told to read
//! them again (`Command::ReloadSettings`). Until its snapshot shows the new
//! values the page shows what was written. With no monitor running the
//! file is read when the page opens (`switches_now`).

use super::detail::Action;
use super::icons::Icon;
use super::localtime::{Civil, local};
use super::parts::{self, ButtonKind, Tone};
use super::shell::Tab;
use super::{App, lock, people, settings, theme};
use crate::actions::{LogEntry, Switches};
use crate::game::SessionRole;
use crate::view::{ActionResult, ActionsView, Command, Phase};
use eframe::egui::{self, Align, Layout, Rect, RichText, Sense, Ui, UiBuilder, Vec2};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// The name of the area's category on the Settings page.
pub const TAB: &str = "Actions";
/// How long the Leave button waits for its second press.
pub const ARMED_FOR: Duration = Duration::from_secs(3);
/// How long "Refresh now" stays off after a press.
const REFRESH_PAUSE: Duration = Duration::from_secs(3);
/// How long after a press of "Refresh now" a refresh counts as asked for
/// (its result raises a toast even when it simply worked).
const ASKED_FOR: Duration = Duration::from_secs(15);
/// How long the page shows switches it wrote before the monitor's snapshot
/// shows them.
const PENDING_FOR: Duration = Duration::from_secs(5);
/// How many log lines the page shows, and how often it reads the log while
/// open.
const LOG_LINES: usize = 50;
const LOG_EVERY: Duration = Duration::from_secs(5);
/// The least height the log keeps before the page scrolls instead.
const LOG_MIN_H: f32 = 160.0;
/// The room the log's text keeps on the right for the log's own scroll
/// bar: the same as a table's cells keep (`parts::table_with`).
const BAR_ROOM: f32 = theme::GAP_S;

/// The room the page keeps on the right for its scroll bar, `bar` wide
/// (with its margin): the bar and the usual gap while it shows, none
/// otherwise, so the page lines up with the others.
fn bar_room(shown: bool, bar: f32) -> f32 {
    if shown { bar + theme::GAP_S } else { 0.0 }
}

/// The words of the Leave button.
const LEAVE: &str = "Leave";
const CONFIRM: &str = "Confirm leave";
/// How the firewall's leave is described before it happens.
const FIREWALL: &str = "by the firewall (slow: Steam's traffic is cut for up to 45 s)";
/// Why Leave and "Refresh now" are off with no monitored game.
const NOT_LIVE: &str = "Available while ds3sm monitors a running game.";
/// Why the game actions do nothing while "Read the game" is off (the one
/// switch governs reading the game and both actions), and the leave's
/// reason then.
const READER_OFF: &str =
    "The game actions are off because \"Read the game\" is off (Settings, Game).";
const READER_OFF_LEAVE: &str = "\"Read the game\" is off";
/// What "Refresh now", the Automatic switch and the in-game leave switch
/// say while "Read the game" is off.
pub const NEEDS_READER: &str = "Needs \"Read the game\" (Settings, Game).";
/// What a missing settings file means: both switches on.
const SWITCHES_DEFAULT: Switches = Switches {
    auto_refresh: true,
    game_leave: true,
};

/// What the actions area remembers between frames.
#[derive(Debug, Default)]
pub struct State {
    /// The Leave button waits for its second press until then.
    armed_until: Option<Instant>,
    /// When "Refresh now" was last pressed (it is off for a moment), and
    /// whether its result is still awaited.
    refresh_pressed: Option<Instant>,
    refresh_asked: Option<Instant>,
    /// The newest lines of the action log, newest first, when they were
    /// read, and the newest results then (a new one reads the log again).
    log: Vec<LogEntry>,
    /// Raised each time `log` changes; the log's stamps and column widths
    /// as worked out for a version (`LogLayout`).
    log_version: u64,
    log_layout: Option<(u64, LogLayout)>,
    log_read: Option<Instant>,
    log_results: Option<Seen>,
    /// The switches as the settings file has them, read with no monitor
    /// running (`None`: not read).
    file: Option<Result<Switches, String>>,
    /// Switches written but not yet shown by the monitor, and when.
    pending: Option<(Switches, Instant)>,
    /// The newest results of this run already seen (`None`: no snapshot of
    /// this run seen yet; its results then are not news).
    told: Option<Seen>,
    /// The page was open in the last frame, with a monitored game.
    was_open: bool,
    was_live: bool,
}

/// The times of the newest refresh and leave results.
type Seen = (Option<i128>, Option<i128>);

fn seen(view: &ActionsView) -> Seen {
    (
        view.last_refresh.as_ref().map(|r| r.at_ns),
        view.last_leave.as_ref().map(|r| r.at_ns),
    )
}

impl State {
    /// A new monitor run: its first snapshot's results are not news.
    pub fn new_run(&mut self) {
        self.told = None;
        self.armed_until = None;
        self.refresh_pressed = None;
        self.refresh_asked = None;
        self.pending = None;
    }
}

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

/// What a press of the Leave button did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Press {
    /// The first press: it now waits for the second.
    Armed,
    /// The second, in time: leave.
    Confirmed,
}

/// Whether the button still waits for its second press at `now`.
fn is_armed(armed_until: Option<Instant>, now: Instant) -> bool {
    armed_until.is_some_and(|until| now < until)
}

/// A press of the Leave button at `now`.
fn press(armed_until: &mut Option<Instant>, now: Instant) -> Press {
    if is_armed(*armed_until, now) {
        *armed_until = None;
        Press::Confirmed
    } else {
        *armed_until = Some(now + ARMED_FOR);
        Press::Armed
    }
}

/// The Leave button's label.
fn leave_label(armed: bool) -> &'static str {
    if armed { CONFIRM } else { LEAVE }
}

/// Which way a leave would go now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Way<'a> {
    /// Not known: no monitored game, or the monitor has not said yet.
    Unknown,
    /// The game's own leave.
    Game,
    /// The firewall's leave, for this reason.
    Firewall(&'a str),
}

fn way(view: &ActionsView, live: bool) -> Way<'_> {
    let unknown = matches!(&view.state, Err(why) if why.is_empty());
    match &view.leave_not_ready {
        _ if !live || unknown => Way::Unknown,
        None => Way::Game,
        Some(why) => Way::Firewall(why),
    }
}

/// A sentence saying which way a leave goes.
fn way_text(way: Way) -> String {
    match way {
        Way::Game => "A leave goes through the game.".into(),
        Way::Firewall(why) => format!("A leave would go {FIREWALL}: {why}."),
        Way::Unknown => {
            "A leave goes through the game when it is ready, otherwise by the firewall.".into()
        }
    }
}

/// The player's part in the session, as the Leave row says it.
fn role_text(role: Option<SessionRole>) -> Option<&'static str> {
    match role? {
        SessionRole::Host | SessionRole::Creating => Some("you are the host"),
        SessionRole::Client | SessionRole::Joining => Some("you are in another world"),
        SessionRole::None => Some("you are not in a session"),
        SessionRole::Leaving => Some("you are leaving"),
        SessionRole::Failed(_) | SessionRole::Unknown(_) => None,
    }
}

/// `text` with its first letter in capitals.
fn capital(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// The Leave row's line: which way a leave goes now, with the role when
/// known; during a leave, which way it goes.
fn leave_line(way: Way, role: Option<&str>, leaving: Option<bool>) -> String {
    match (leaving, way, role) {
        (Some(true), ..) => "Leaving through the game…".into(),
        (Some(false), ..) => "Leaving by the firewall…".into(),
        (None, Way::Game, Some(role)) => format!("Ready: {role}. A leave goes through the game."),
        (None, Way::Game, None) => "Ready: a leave goes through the game.".into(),
        (None, Way::Firewall(_), Some(role)) => format!("{}. {}", capital(role), way_text(way)),
        (None, way, _) => way_text(way),
    }
}

/// Why Leave can't be pressed now (`None`: it can).
fn leave_off(live: bool, leaving: bool) -> Option<&'static str> {
    if !live {
        Some(NOT_LIVE)
    } else if leaving {
        Some("A leave is in progress.")
    } else {
        None
    }
}

/// Why the actions are off for this run, when they are (`state`'s
/// reason; an empty one means the monitor has not said yet).
fn actions_off(state: &Result<Switches, String>) -> Option<&str> {
    match state {
        Err(why) if !why.is_empty() => Some(why),
        _ => None,
    }
}

/// Why "Refresh now" can't be pressed now (`None`: it can). `reader_off`:
/// "Read the game" is off; `off`: why the actions are off for this run.
/// With the automatic refresh switched off it can still be pressed.
fn refresh_off(
    reader_off: bool,
    live: bool,
    off: Option<&str>,
    pressed: Option<Instant>,
    now: Instant,
) -> Option<String> {
    if reader_off {
        Some(NEEDS_READER.into())
    } else if !live {
        Some(NOT_LIVE.into())
    } else if let Some(why) = off {
        Some(format!("Actions are off: {why}."))
    } else if pressed.is_some_and(|t| now.duration_since(t) < REFRESH_PAUSE) {
        Some("Asked for just now.".into())
    } else {
        None
    }
}

/// The tooltip of "Refresh now".
fn refresh_tip(off: Option<&str>) -> String {
    const DOES: &str = "Make the game read its block list now.";
    match off {
        Some(why) => format!("{DOES} {why}"),
        None => DOES.into(),
    }
}

/// The Leave button's tooltip.
fn leave_tip(way: Way, off: Option<&str>, armed: bool) -> String {
    const TWICE: &str = "Press twice: the first press asks to confirm.";
    if let Some(why) = off {
        return format!("Leave the session. {why}");
    }
    if armed {
        return "Press again within 3 s to leave the session.".into();
    }
    match way {
        Way::Game => format!("Leave the session through the game. {TWICE}"),
        Way::Firewall(why) => format!("Leave the session {FIREWALL}: {why}. {TWICE}"),
        Way::Unknown => format!("Leave the session. {TWICE}"),
    }
}

/// The strip at the top of the page: its tone, icon and text.
/// `reader_off`: "Read the game" is off, so neither action runs whatever
/// the switches say.
fn strip(state: &Result<Switches, String>, live: bool, reader_off: bool) -> (Tone, Icon, String) {
    if reader_off {
        let text = format!("{READER_OFF} Leave still works, by the firewall.");
        return (Tone::Neutral, Icon::Alert, text);
    }
    match state {
        Err(why) if !why.is_empty() => (Tone::Warn, Icon::Alert, format!("Actions are off: {why}")),
        Ok(_) if live => (
            Tone::Neutral,
            Icon::Check,
            "This build can change the game: it calls the game's leave function and refreshes \
             its block list."
                .into(),
        ),
        _ => (
            Tone::Neutral,
            Icon::Clock,
            "Actions start with monitoring.".into(),
        ),
    }
}

/// The refresh row's line: what starts it, the game's count and when it
/// reads the list next, when known; with "Read the game" off, that it
/// can't run.
fn refresh_line(game_list: Option<(usize, Option<f32>)>, reader_off: bool) -> String {
    if reader_off {
        return NEEDS_READER.into();
    }
    let mut line = "Runs by itself when your Steam block list changes.".to_owned();
    if let Some((count, next)) = game_list {
        let accounts = if count == 1 {
            "1 account".to_owned()
        } else {
            format!("{count} accounts")
        };
        line.push_str(&format!(" The game's list holds {accounts}"));
        match next {
            Some(secs) => {
                line.push_str(&format!(", read again in {}.", super::blocks::clock(secs)))
            }
            None => line.push('.'),
        }
    }
    line
}

/// The small line under a row: the newest result and how long ago.
fn last_text(result: Option<&ActionResult>, now_ns: i128) -> Option<String> {
    let r = result?;
    Some(format!(
        "Last: {}, {}.",
        r.text,
        super::connection::ago(now_ns - r.at_ns)
    ))
}

/// The toast for a new block-list refresh result: (tone, text), or `None`
/// for none. An automatic refresh that simply worked is in the log only;
/// `by_hand`: "Refresh now" asked for this one.
fn refresh_toast(text: &str, by_hand: bool) -> Option<(Tone, String)> {
    const NOT: &str = "Block list not refreshed";
    if text == "written" {
        return by_hand.then(|| (Tone::Neutral, "Block list refreshed".to_owned()));
    }
    Some(if let Some(why) = text.strip_prefix("skipped: ") {
        (Tone::Neutral, format!("{NOT}: {why}"))
    } else if let Some(why) = text
        .strip_prefix("failed: ")
        .or_else(|| text.strip_prefix("not done: "))
    {
        (Tone::Warn, format!("{NOT}: {why}"))
    } else {
        (Tone::Neutral, format!("Block list refresh: {text}"))
    })
}

/// The toast for a new leave result: (tone, text), or `None` while the
/// game's leave is still under way (the Session page's strip says so).
fn leave_toast(text: &str) -> Option<(Tone, String)> {
    if text.starts_with("left through the game") {
        Some((Tone::Neutral, "Left the session through the game".into()))
    } else if let Some(rest) = text.strip_prefix("through the game, but ") {
        Some((Tone::Warn, format!("Leave through the game: {rest}")))
    } else if text.starts_with("through the game") {
        None
    } else if let Some(why) = text.strip_prefix("by the firewall: ") {
        Some((Tone::Neutral, format!("Leave went by the firewall: {why}")))
    } else if let Some(why) = text.strip_prefix("not left: ") {
        Some((Tone::Warn, format!("Not left: {why}")))
    } else {
        Some((Tone::Neutral, capital(text)))
    }
}

/// The Session page's strip during a leave through the game (`None`: the
/// strip keeps its own words).
pub fn leaving_strip(view: &ActionsView) -> Option<String> {
    view.leaving_by_game
        .then(|| "Leaving through the game…".to_owned())
}

/// The plain name of a logged action.
fn action_name(action: &str) -> &str {
    match action {
        "block-refresh" => "Block list refresh",
        "leave" => "Leave",
        other => other,
    }
}

// ---------------------------------------------------------------------------
// Time of a log line
// ---------------------------------------------------------------------------

/// The log's stamps and the widths of its first two columns, worked out
/// once per read of the log rather than each frame.
#[derive(Debug)]
struct LogLayout {
    stamps: Vec<String>,
    time_w: f32,
    name_w: f32,
}

impl LogLayout {
    fn of(ui: &Ui, entries: &[LogEntry], now_ns: i128) -> LogLayout {
        let (y, m, d, ..) = local((now_ns / 1_000_000_000).max(0) as u64);
        let stamps: Vec<String> = entries
            .iter()
            .map(|e| stamp(local(e.unix_s), (y, m, d)))
            .collect();
        // The stamps are drawn with equal-width digits, wider than plain
        // text.
        let font = theme::number(theme::SIZE_BODY);
        let time_w = stamps
            .iter()
            .map(|t| parts::number_width(ui, t, &font))
            .fold(0.0, f32::max)
            + theme::GAP_L;
        let name_font = theme::strong(theme::SIZE_BODY);
        let name_w = entries
            .iter()
            .map(|e| {
                ui.painter()
                    .layout_no_wrap(
                        action_name(&e.action).to_owned(),
                        name_font.clone(),
                        theme::MUTED,
                    )
                    .size()
                    .x
            })
            .fold(0.0, f32::max)
            + theme::GAP_L;
        LogLayout {
            stamps,
            time_w,
            name_w,
        }
    }
}

/// A log line's time: `HH:MM:SS` on `today`'s date, with the date before
/// it on another.
fn stamp(at: Civil, today: (i64, u32, u32)) -> String {
    let (y, mo, d, h, mi, s) = at;
    if (y, mo, d) == today {
        format!("{h:02}:{mi:02}:{s:02}")
    } else {
        format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}")
    }
}

// ---------------------------------------------------------------------------
// The Leave button
// ---------------------------------------------------------------------------

/// What the Leave button shows this frame (the top bar's and the page's).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BarLeave {
    pub armed: bool,
    /// Why it can't be pressed (`None`: it can).
    pub off: Option<&'static str>,
    pub tip: String,
}

/// The button's width with its label (the longer one, so the bar doesn't
/// shift when it arms) and as an icon only.
pub fn bar_widths(ui: &Ui, _: &BarLeave) -> (f32, f32) {
    (
        parts::button_width(ui, true, CONFIRM),
        theme::CONTROL_HEIGHT,
    )
}

/// Draw the Leave button in `slot` of the top bar, its label right-aligned
/// against the tabs (or its icon only, `compact`). Returns whether it was
/// pressed.
pub fn bar_button(ui: &mut Ui, slot: Rect, leave: &BarLeave, compact: bool) -> bool {
    let place = Rect::from_center_size(
        slot.center(),
        Vec2::new(slot.width(), theme::CONTROL_HEIGHT),
    );
    let mut child = ui.new_child(
        UiBuilder::new()
            .max_rect(place)
            .layout(Layout::right_to_left(Align::Center)),
    );
    leave_button(&mut child, leave, compact)
}

/// The Leave button where `ui` puts it; returns whether it was pressed.
fn leave_button(ui: &mut Ui, leave: &BarLeave, compact: bool) -> bool {
    let kind = if leave.armed {
        ButtonKind::Warn
    } else {
        ButtonKind::Plain
    };
    let label = leave_label(leave.armed);
    let response = ui
        .add_enabled_ui(leave.off.is_none(), |ui| {
            if compact {
                parts::button_icon_only(ui, kind, Icon::Leave, label)
            } else {
                parts::button(ui, kind, Some(Icon::Leave), label)
            }
        })
        .inner;
    parts::tooltip(response, &leave.tip)
        .on_disabled_hover_text(&leave.tip)
        .clicked()
}

// ---------------------------------------------------------------------------
// The window's side
// ---------------------------------------------------------------------------

/// What the page and the button need from the shared state, in one look.
struct Facts {
    view: ActionsView,
    /// A monitored game runs: the monitor can be asked to act.
    live: bool,
    /// A leave in progress (`Some(true)`: through the game).
    leaving: Option<bool>,
    role: Option<SessionRole>,
    game_list: Option<(usize, Option<f32>)>,
}

impl App {
    /// Whether a monitor run watches a running game, so Leave and "Refresh
    /// now" can be sent.
    fn actions_live(&self) -> bool {
        if self.first_run || self.halted() || self.shared.ended.load(Ordering::SeqCst) {
            return false;
        }
        lock(&self.shared.snapshot)
            .as_ref()
            .is_some_and(|s| s.phase == Phase::Running)
    }

    /// Whether a monitor thread runs that a settings reload reaches.
    fn monitor_running(&self) -> bool {
        self.monitor.is_some() && !self.shared.ended.load(Ordering::SeqCst)
    }

    fn facts(&self) -> Facts {
        let mut f = self.facts_read();
        // With "Read the game" off a leave goes by the firewall.
        if self.reader_off() && f.live && f.view.leave_not_ready.is_none() {
            f.view.leave_not_ready = Some(READER_OFF_LEAVE.into());
        }
        f
    }

    fn facts_read(&self) -> Facts {
        let live = self.actions_live();
        let guard = lock(&self.shared.snapshot);
        match guard.as_ref() {
            Some(s) if live => Facts {
                view: s.actions.clone(),
                live,
                leaving: s.leaving.as_ref().map(|_| s.actions.leaving_by_game),
                role: s.session_role,
                game_list: super::game_list(s),
            },
            other => {
                // No monitored game: the switches are the file's; the
                // results of the last run still tell.
                let mut view = other.map(|s| s.actions.clone()).unwrap_or_default();
                view.state = self.actions.file.clone().unwrap_or(Err(String::new()));
                view.leave_not_ready = None;
                view.leaving_by_game = false;
                Facts {
                    view,
                    live,
                    leaving: None,
                    role: None,
                    game_list: None,
                }
            }
        }
    }

    /// The switches as the page shows them.
    fn shown_switches(&self, view: &ActionsView) -> Switches {
        if let Some((s, _)) = self.actions.pending {
            return s;
        }
        match &view.state {
            Ok(s) => *s,
            Err(_) => SWITCHES_DEFAULT,
        }
    }

    /// Why "Refresh now" can't be pressed at this moment (`None`: it can).
    fn refresh_off_now(&self) -> Option<String> {
        let f = self.facts();
        refresh_off(
            self.reader_off(),
            f.live,
            actions_off(&f.view.state),
            self.actions.refresh_pressed,
            Instant::now(),
        )
    }

    /// The Leave button as it is this frame.
    pub(super) fn bar_leave(&self) -> BarLeave {
        let f = self.facts();
        let off = leave_off(f.live, f.leaving.is_some());
        let armed = off.is_none() && is_armed(self.actions.armed_until, Instant::now());
        BarLeave {
            armed,
            off,
            tip: leave_tip(way(&f.view, f.live), off, armed),
        }
    }

    /// The Leave button was pressed (the top bar's or the page's): arm it,
    /// or leave on the second press in time.
    pub(super) fn leave_pressed(&mut self, ctx: &egui::Context) {
        if self.bar_leave().off.is_some() {
            return;
        }
        match press(&mut self.actions.armed_until, Instant::now()) {
            Press::Armed => ctx.request_repaint_after(ARMED_FOR),
            Press::Confirmed => self.apply(ctx, Action::Leave),
        }
    }

    /// Once a frame, after the top bar: disarm the Leave button when its
    /// time is up, on Escape, when the window loses the focus or when a
    /// leave begins; raise the
    /// toasts for new results; keep the page's switches and log up to
    /// date.
    pub(super) fn actions_frame(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        if let Some(until) = self.actions.armed_until {
            let away = ctx.input(|i| !i.focused || i.key_pressed(egui::Key::Escape));
            // Also when it can no longer be pressed (a leave began).
            if now >= until || away || self.bar_leave().off.is_some() {
                self.actions.armed_until = None;
            } else {
                ctx.request_repaint_after(until - now);
            }
        }
        if self
            .actions
            .refresh_asked
            .is_some_and(|t| now.duration_since(t) >= ASKED_FOR)
        {
            self.actions.refresh_asked = None;
        }

        let live = self.actions_live();
        let latest = live
            .then(|| {
                lock(&self.shared.snapshot)
                    .as_ref()
                    .map(|s| s.actions.clone())
            })
            .flatten();
        if let Some(view) = &latest {
            self.tell_results(view);
            if let Some((s, since)) = self.actions.pending
                && (view.state == Ok(s) || now.duration_since(since) >= PENDING_FOR)
            {
                self.actions.pending = None;
            }
        } else if self
            .actions
            .pending
            .is_some_and(|(_, since)| now.duration_since(since) >= PENDING_FOR)
        {
            self.actions.pending = None;
        }

        let open = self.tab == Tab::Settings && self.prefs.category == settings::Category::Actions;
        let opened = open && !self.actions.was_open;
        let stopped = open && self.actions.was_live && !live;
        self.actions.was_open = open;
        self.actions.was_live = live;
        if !open {
            return;
        }
        // The file, with no monitor to ask: when the page opens, and when
        // the monitored game goes away while it is open.
        if !live && (opened || stopped) {
            self.actions.file = Some(crate::actions::switches_now());
        }
        let results = latest.as_ref().map(seen);
        let due = opened
            || (results.is_some() && results != self.actions.log_results)
            || self
                .actions
                .log_read
                .is_none_or(|t| now.duration_since(t) >= LOG_EVERY);
        if due {
            self.actions.log = crate::actions::read_log(LOG_LINES);
            self.actions.log_version += 1;
            self.actions.log_read = Some(now);
            if results.is_some() {
                self.actions.log_results = results;
            }
        }
    }

    /// A toast for each result that is new in this run's snapshots.
    fn tell_results(&mut self, view: &ActionsView) {
        let now = seen(view);
        let Some(before) = self.actions.told.replace(now) else {
            return;
        };
        if let Some(r) = &view.last_refresh
            && before.0 != now.0
        {
            let by_hand = self.actions.refresh_asked.take().is_some();
            if let Some((tone, text)) = refresh_toast(&r.text, by_hand) {
                self.toast(tone, text, Vec::new());
            }
        }
        if let Some(r) = &view.last_leave
            && before.1 != now.1
            && let Some((tone, text)) = leave_toast(&r.text)
        {
            self.toast(tone, text, Vec::new());
        }
    }

    /// Carry out an action of this area; `false` for any other action.
    pub(super) fn apply_action(&mut self, ctx: &egui::Context, action: &Action) -> bool {
        match action {
            Action::Leave => self.leave(),
            Action::RefreshBlocks => self.refresh_now(ctx),
            Action::SetSwitches(s) => self.set_switches(*s),
            _ => return false,
        }
        true
    }

    /// Leave the session: the monitor chooses the way.
    fn leave(&mut self) {
        if self.commands.send(Command::Leave).is_err() {
            let text = "Not left: monitoring has stopped.".to_owned();
            self.toast(Tone::Warn, text, Vec::new());
        }
    }

    /// "Refresh now".
    fn refresh_now(&mut self, ctx: &egui::Context) {
        if self.refresh_off_now().is_some() {
            return;
        }
        let sent = self.commands.send(Command::RefreshBlockList).is_ok();
        if sent {
            let now = Instant::now();
            self.actions.refresh_pressed = Some(now);
            self.actions.refresh_asked = Some(now);
            ctx.request_repaint_after(REFRESH_PAUSE);
        }
    }

    /// A switch was changed: write the file and tell a running monitor.
    fn set_switches(&mut self, s: Switches) {
        // On an error the page shows the switches as they were.
        if let Err(why) = crate::actions::save_switches(s) {
            let text = format!("The switches were not saved: {why}");
            self.toast(Tone::Warn, text, Vec::new());
            return;
        }
        self.actions.pending = Some((s, Instant::now()));
        self.actions.file = Some(Ok(s));
        if self.monitor_running() {
            let _ = self.commands.send(Command::ReloadSettings);
        }
    }

    /// The Actions page.
    pub(super) fn actions_page(&mut self, ui: &mut Ui, out: &mut Vec<Action>) {
        let f = self.facts();
        let now = Instant::now();
        let now_ns = people::now_ns();
        let leave = self.bar_leave();
        let switches = self.shown_switches(&f.view);
        let reader_off = self.reader_off();
        let refresh_off = refresh_off(
            reader_off,
            f.live,
            actions_off(&f.view.state),
            self.actions.refresh_pressed,
            now,
        );
        let version = self.actions.log_version;
        if self
            .actions
            .log_layout
            .as_ref()
            .is_none_or(|(v, _)| *v != version)
        {
            let layout = LogLayout::of(ui, &self.actions.log, now_ns);
            self.actions.log_layout = Some((version, layout));
        }
        let mut leave_hit = false;

        // Whether the page's scroll bar showed last frame: the page then
        // keeps clear of it, and runs to the same right edge as the others
        // otherwise.
        let bar_id = ui.scope_id().with("actions-bar");
        let bar_shown = ui.data(|d| d.get_temp::<bool>(bar_id)).unwrap_or(false);
        let scroll = ui.spacing().scroll;
        let room = bar_room(bar_shown, scroll.bar_width + scroll.bar_outer_margin);
        let output = egui::ScrollArea::vertical()
            .id_salt("actions")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                // The same margins as the Settings page's other categories.
                ui.set_max_width((ui.available_width() - room.max(22.0)).max(0.0));
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.add_space(6.0);
                let (tone, icon, text) = strip(&f.view.state, f.live, reader_off);
                parts::strip(ui, tone, icon, &text, None);
                ui.add_space(theme::GAP_XS);

                // Leave the session.
                let control = control_width(ui, CONFIRM, "In-game leave");
                let line = leave_line(way(&f.view, f.live), role_text(f.role), f.leaving);
                let last = last_text(f.view.last_leave.as_ref(), now_ns);
                settings::row(
                    ui,
                    "Leave session",
                    &line,
                    last.as_deref().map(|t| (t, false)),
                    control,
                    |ui| {
                        leave_hit = leave_button(ui, &leave, false);
                        let mut s = switches;
                        if labelled_switch(ui, !reader_off, &mut s.game_leave, "In-game leave") {
                            out.push(Action::SetSwitches(s));
                        }
                    },
                );

                // Refresh the game's block list.
                let control = control_width(ui, "Refresh now", "Automatic");
                let last = last_text(f.view.last_refresh.as_ref(), now_ns);
                settings::row(
                    ui,
                    "Refresh the game's block list",
                    &refresh_line(f.game_list, reader_off),
                    last.as_deref().map(|t| (t, false)),
                    control,
                    |ui| {
                        let response = ui
                            .add_enabled_ui(refresh_off.is_none(), |ui| {
                                parts::button(ui, ButtonKind::Plain, None, "Refresh now")
                            })
                            .inner;
                        let tip = refresh_tip(refresh_off.as_deref());
                        if parts::tooltip(response, &tip)
                            .on_disabled_hover_text(&tip)
                            .clicked()
                        {
                            out.push(Action::RefreshBlocks);
                        }
                        let mut s = switches;
                        if labelled_switch(ui, !reader_off, &mut s.auto_refresh, "Automatic") {
                            out.push(Action::SetSwitches(s));
                        }
                    },
                );

                ui.add_space(theme::GAP_XL);
                ui.label(RichText::new("Action log").font(theme::strong(theme::SIZE_BODY)));
                ui.add_space(theme::GAP_S);
                if let Some((_, layout)) = &self.actions.log_layout {
                    log(ui, &self.actions.log, layout);
                }
                ui.add_space(theme::GAP_L);
            });
        let shown = output.content_size.y > output.inner_rect.height() + 0.5;
        if shown != bar_shown {
            ui.data_mut(|d| d.insert_temp(bar_id, shown));
            ui.ctx().request_repaint();
        }
        if leave_hit {
            self.leave_pressed(ui.ctx());
        }
    }
}

// ---------------------------------------------------------------------------
// Hotkeys
// ---------------------------------------------------------------------------

/// The two hotkey functions of this area (`hotkeys.rs`): the name in the
/// settings file, the Settings row's title and its line.
pub const HOTKEY_LEAVE: (&str, &str, &str) = (
    "leave",
    "Leave session",
    "Leaves at once, with no second press: the same as a confirmed Leave button.",
);
pub const HOTKEY_REFRESH: (&str, &str, &str) = (
    "refresh_blocks",
    "Refresh the game's block list",
    "The same as Refresh now in Settings, Actions.",
);

impl App {
    /// The Leave hotkey: leave at once, as the button's confirmed second
    /// press does; or say why not.
    pub(super) fn hotkey_leave(&mut self, ctx: &egui::Context) {
        if let Some(why) = self.bar_leave().off {
            self.toast(Tone::Neutral, format!("Not left. {why}"), Vec::new());
            return;
        }
        self.actions.armed_until = None;
        self.apply(ctx, Action::Leave);
    }

    /// The refresh hotkey: as "Refresh now", with its pause between
    /// presses; or say why not.
    pub(super) fn hotkey_refresh(&mut self, ctx: &egui::Context) {
        if let Some(why) = self.refresh_off_now() {
            let text = format!("Block list not refreshed. {why}");
            self.toast(Tone::Neutral, text, Vec::new());
            return;
        }
        self.apply(ctx, Action::RefreshBlocks);
    }
}

/// The width a row keeps for a button and a labelled switch.
fn control_width(ui: &Ui, button: &str, switch: &str) -> f32 {
    let label = ui
        .painter()
        .layout_no_wrap(
            switch.to_owned(),
            theme::text(theme::SIZE_SMALL),
            theme::MUTED,
        )
        .size()
        .x;
    // Button, gap, switch, gap, its label.
    parts::button_width(ui, true, button) + theme::GAP_L + 36.0 + theme::GAP_S + label
}

/// A switch with a small label before it, added right to left (the switch
/// first), shown off and greyed while it can do nothing (`enabled` false,
/// with [`NEEDS_READER`] as its tooltip). Returns whether it was changed.
fn labelled_switch(ui: &mut Ui, enabled: bool, on: &mut bool, label: &str) -> bool {
    ui.add_space(theme::GAP_L - ui.spacing().item_spacing.x);
    let changed = ui
        .add_enabled_ui(enabled, |ui| {
            parts::switch(ui, on, label).on_disabled_hover_text(NEEDS_READER)
        })
        .inner
        .changed();
    ui.label(
        RichText::new(label)
            .size(theme::SIZE_SMALL)
            .color(theme::MUTED),
    );
    changed
}

/// The action log, newest first, in a list that scrolls inside the page
/// once it is longer than the room left.
fn log(ui: &mut Ui, entries: &[LogEntry], layout: &LogLayout) {
    if entries.is_empty() {
        ui.label(RichText::new("Nothing has been done yet.").color(theme::MUTED));
        return;
    }
    let room = (ui.clip_rect().bottom() - ui.cursor().top() - theme::GAP_L).max(LOG_MIN_H);
    let font = theme::number(theme::SIZE_BODY);
    let name_font = theme::strong(theme::SIZE_BODY);
    let LogLayout {
        stamps,
        time_w,
        name_w,
    } = layout;
    let (time_w, name_w) = (*time_w, *name_w);
    egui::ScrollArea::vertical()
        .id_salt("action-log")
        .max_height(room)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing = Vec2::new(0.0, theme::GAP_XS);
            for (e, at) in entries.iter().zip(stamps) {
                ui.horizontal_top(|ui| {
                    let cell = |ui: &mut Ui, w: f32, add: &mut dyn FnMut(&mut Ui)| {
                        ui.allocate_ui_with_layout(
                            Vec2::new(w, 0.0),
                            Layout::left_to_right(Align::Min),
                            |ui| {
                                ui.set_min_width(w);
                                add(ui);
                            },
                        );
                    };
                    cell(ui, time_w, &mut |ui| {
                        parts::number(ui, at, font.clone(), theme::MUTED);
                    });
                    cell(ui, name_w, &mut |ui| {
                        ui.label(
                            RichText::new(action_name(&e.action))
                                .font(name_font.clone())
                                .color(theme::TEXT),
                        );
                    });
                    // The text wraps short of the scroll bar.
                    let w = (ui.available_width() - BAR_ROOM).max(0.0);
                    ui.allocate_ui_with_layout(
                        Vec2::new(w, 0.0),
                        Layout::top_down(Align::Min),
                        |ui| {
                            ui.add(
                                egui::Label::new(RichText::new(&e.outcome).color(theme::TEXT))
                                    .wrap(),
                            );
                        },
                    );
                });
                let (line, _) =
                    ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
                ui.painter().rect_filled(line, 0, theme::LINE);
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::localtime::civil;

    #[test]
    fn the_leave_button_arms_then_confirms_within_its_time() {
        let t0 = Instant::now();
        let mut armed = None;
        assert!(!is_armed(armed, t0));
        assert_eq!(press(&mut armed, t0), Press::Armed);
        assert!(is_armed(armed, t0 + Duration::from_millis(2900)));
        assert_eq!(leave_label(is_armed(armed, t0)), "Confirm leave");
        // The second press in time leaves, and the button is plain again.
        assert_eq!(
            press(&mut armed, t0 + Duration::from_secs(2)),
            Press::Confirmed
        );
        assert_eq!(armed, None);
        assert_eq!(leave_label(false), "Leave");
        // Too late: the button fell back, so the press arms it again.
        assert_eq!(press(&mut armed, t0), Press::Armed);
        let late = t0 + ARMED_FOR;
        assert!(!is_armed(armed, late));
        assert_eq!(press(&mut armed, late), Press::Armed);
        assert!(is_armed(armed, late + Duration::from_secs(1)));
    }

    fn view(state: Result<Switches, String>, not_ready: Option<&str>) -> ActionsView {
        ActionsView {
            state,
            leave_not_ready: not_ready.map(str::to_owned),
            ..ActionsView::default()
        }
    }

    #[test]
    fn the_way_of_a_leave_is_said_before_it_is_pressed() {
        let on = Ok(SWITCHES_DEFAULT);
        assert_eq!(way(&view(on.clone(), None), true), Way::Game);
        let screen = view(on.clone(), Some("still joining"));
        assert_eq!(way(&screen, true), Way::Firewall("still joining"));
        // No monitored game, or nothing said yet.
        assert_eq!(way(&view(on, None), false), Way::Unknown);
        assert_eq!(way(&ActionsView::default(), true), Way::Unknown);
        // Actions off: the monitor says why the game's leave isn't ready.
        let off = view(Err("refused".into()), Some("actions are off"));
        assert_eq!(way(&off, true), Way::Firewall("actions are off"));

        assert_eq!(
            way_text(Way::Firewall("still joining")),
            "A leave would go by the firewall (slow: Steam's traffic is cut for up to 45 s): \
             still joining."
        );
        assert_eq!(
            leave_line(Way::Game, role_text(Some(SessionRole::Host)), None),
            "Ready: you are the host. A leave goes through the game."
        );
        assert_eq!(
            leave_line(Way::Game, None, None),
            "Ready: a leave goes through the game."
        );
        let line = leave_line(
            Way::Firewall("in-game leave is switched off"),
            role_text(Some(SessionRole::Client)),
            None,
        );
        assert!(line.starts_with("You are in another world. A leave would go by the firewall"));
        assert!(line.ends_with("in-game leave is switched off."));
        assert_eq!(
            leave_line(Way::Game, None, Some(true)),
            "Leaving through the game…"
        );
        assert_eq!(
            leave_line(Way::Game, None, Some(false)),
            "Leaving by the firewall…"
        );
        assert_eq!(role_text(Some(SessionRole::Unknown(9))), None);
        assert_eq!(role_text(None), None);
    }

    #[test]
    fn leave_is_off_only_without_a_game_or_during_a_leave() {
        assert_eq!(leave_off(true, false), None);
        assert_eq!(leave_off(false, false), Some(NOT_LIVE));
        assert!(leave_off(true, true).is_some());
        // Its tooltip says why, or which way it goes.
        assert!(leave_tip(Way::Game, Some(NOT_LIVE), false).ends_with(NOT_LIVE));
        assert!(leave_tip(Way::Game, None, false).contains("through the game"));
        assert!(
            leave_tip(Way::Firewall("still joining"), None, false)
                .contains("by the firewall (slow")
        );
        assert!(leave_tip(Way::Game, None, true).starts_with("Press again"));
    }

    #[test]
    fn the_page_keeps_clear_of_its_scroll_bar_only_while_it_shows() {
        assert_eq!(bar_room(false, 10.0), 0.0);
        assert_eq!(bar_room(true, 10.0), 10.0 + theme::GAP_S);
    }

    #[test]
    fn refresh_now_rests_after_a_press() {
        let t0 = Instant::now();
        assert_eq!(refresh_off(false, true, None, None, t0), None);
        assert_eq!(
            refresh_off(false, false, None, None, t0).as_deref(),
            Some(NOT_LIVE)
        );
        assert!(refresh_off(false, true, None, Some(t0), t0 + Duration::from_secs(2)).is_some());
        assert_eq!(
            refresh_off(false, true, None, Some(t0), t0 + REFRESH_PAUSE),
            None
        );
        // "Read the game" off: nothing to refresh, whatever else holds.
        assert_eq!(
            refresh_off(true, true, None, None, t0).as_deref(),
            Some(NEEDS_READER)
        );
        assert_eq!(
            refresh_off(true, false, None, None, t0).as_deref(),
            Some(NEEDS_READER)
        );
    }

    #[test]
    fn refresh_now_is_off_with_its_reason_while_the_actions_are_off() {
        let t0 = Instant::now();
        let why = "this executable's name contains \"readonly\"";
        let off = view(Err(why.into()), None);
        assert_eq!(actions_off(&off.state), Some(why));
        let said = refresh_off(false, true, actions_off(&off.state), None, t0).unwrap();
        assert_eq!(said, format!("Actions are off: {why}."));
        assert_eq!(
            refresh_tip(Some(&said)),
            format!("Make the game read its block list now. Actions are off: {why}.")
        );
        // Not yet said by the monitor, or the automatic refresh switched off
        // only: it can be pressed.
        assert_eq!(actions_off(&Err(String::new())), None);
        let manual = Ok(Switches {
            auto_refresh: false,
            game_leave: true,
        });
        assert_eq!(actions_off(&manual), None);
        assert_eq!(
            refresh_off(false, true, actions_off(&manual), None, t0),
            None
        );
        assert_eq!(refresh_tip(None), "Make the game read its block list now.");
    }

    #[test]
    fn the_strip_says_whether_the_actions_are_on() {
        let on = strip(&Ok(SWITCHES_DEFAULT), true, false);
        assert_eq!(on.0, Tone::Neutral);
        assert!(on.2.starts_with("This build can change the game"));
        // "Read the game" off: neither action runs, whatever the switches.
        for live in [true, false] {
            let reader_off = strip(&Ok(SWITCHES_DEFAULT), live, true).2;
            assert!(reader_off.starts_with("The game actions are off because"));
            assert!(reader_off.contains("Leave still works, by the firewall."));
        }
        let off = strip(&Err("bad name".into()), true, false);
        assert_eq!(
            (off.0, off.2.as_str()),
            (Tone::Warn, "Actions are off: bad name")
        );
        assert_eq!(
            strip(&Err(String::new()), true, false).2,
            "Actions start with monitoring."
        );
        // The file read with no monitor: not on yet.
        assert_eq!(
            strip(&Ok(SWITCHES_DEFAULT), false, false).2,
            "Actions start with monitoring."
        );
    }

    #[test]
    fn the_refresh_row_counts_the_game_list() {
        let base = "Runs by itself when your Steam block list changes.";
        assert_eq!(refresh_line(None, false), base);
        assert_eq!(
            refresh_line(Some((38, Some(161.0))), false),
            format!("{base} The game's list holds 38 accounts, read again in 2:41.")
        );
        assert_eq!(
            refresh_line(Some((1, None)), false),
            format!("{base} The game's list holds 1 account.")
        );
        assert_eq!(refresh_line(Some((1, None)), true), NEEDS_READER);
        let r = ActionResult {
            at_ns: 0,
            text: "written".into(),
        };
        assert_eq!(
            last_text(Some(&r), 120 * 1_000_000_000).as_deref(),
            Some("Last: written, 2 minutes ago.")
        );
        assert_eq!(last_text(None, 0), None);
    }

    #[test]
    fn results_become_plain_toasts() {
        // An automatic refresh that worked is for the log only.
        assert_eq!(refresh_toast("written", false), None);
        assert_eq!(
            refresh_toast("written", true),
            Some((Tone::Neutral, "Block list refreshed".into()))
        );
        assert_eq!(
            refresh_toast("skipped: a refresh was tried less than 10 s ago", true),
            Some((
                Tone::Neutral,
                "Block list not refreshed: a refresh was tried less than 10 s ago".into()
            ))
        );
        assert_eq!(
            refresh_toast("failed: timer write failed", false),
            Some((
                Tone::Warn,
                "Block list not refreshed: timer write failed".into()
            ))
        );
        assert_eq!(
            refresh_toast("not done: actions are off: bad name", true),
            Some((
                Tone::Warn,
                "Block list not refreshed: actions are off: bad name".into()
            ))
        );

        assert_eq!(
            leave_toast("left through the game: sessions gone 1200 ms after the call"),
            Some((Tone::Neutral, "Left the session through the game".into()))
        );
        // The call alone: the leave is still under way.
        assert_eq!(
            leave_toast("through the game (role host, returned 1)"),
            None
        );
        assert_eq!(
            leave_toast("through the game, but a session was still there 45 s after the call"),
            Some((
                Tone::Warn,
                "Leave through the game: a session was still there 45 s after the call".into()
            ))
        );
        assert_eq!(
            leave_toast("by the firewall: still joining"),
            Some((
                Tone::Neutral,
                "Leave went by the firewall: still joining".into()
            ))
        );
        assert_eq!(
            leave_toast("not left: not in a session"),
            Some((Tone::Warn, "Not left: not in a session".into()))
        );
        assert_eq!(
            leave_toast("something new"),
            Some((Tone::Neutral, "Something new".into()))
        );
    }

    #[test]
    fn the_session_strip_names_a_leave_through_the_game() {
        let mut v = ActionsView::default();
        assert_eq!(leaving_strip(&v), None);
        v.leaving_by_game = true;
        assert_eq!(
            leaving_strip(&v).as_deref(),
            Some("Leaving through the game…")
        );
    }

    #[test]
    fn log_lines_read_plainly() {
        assert_eq!(action_name("block-refresh"), "Block list refresh");
        assert_eq!(action_name("leave"), "Leave");
        assert_eq!(action_name("other"), "other");
        // 2026-12-14 21:05:09 UTC, and the first second of 1970.
        assert_eq!(civil(1_797_282_309), (2026, 12, 14, 21, 5, 9));
        assert_eq!(civil(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(civil(951_782_400), (2000, 2, 29, 0, 0, 0));
        let at = (2026, 12, 14, 9, 5, 7);
        assert_eq!(stamp(at, (2026, 12, 14)), "09:05:07");
        assert_eq!(stamp(at, (2026, 12, 15)), "2026-12-14 09:05:07");
        // The local time is the UTC time moved by whole quarter hours at
        // most a day, on any PC.
        let utc = civil(1_797_282_309);
        let here = local(1_797_282_309);
        assert_eq!(here.5, utc.5);
        assert_eq!(here.4 % 15, utc.4 % 15);
    }

    #[test]
    fn a_capital_starts_a_sentence() {
        assert_eq!(capital("you are the host"), "You are the host");
        assert_eq!(capital(""), "");
    }
}
