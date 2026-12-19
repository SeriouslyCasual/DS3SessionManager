//! The window (`ds3sm.exe`, `gui` feature): an egui front end to the monitor.
//!
//! # How it fits together
//!
//! The monitor (`monitor::run`) runs on its own thread, exactly as under
//! `ds3sm-cli monitor`, and is steered through [`Control`]: a stop flag, a
//! [`Latest`] slot it puts one [`Snapshot`] into per poll, and a channel of
//! [`Command`]s. The window draws snapshots and sends commands; it leaves
//! Steam, the game's memory and the network to the monitor. Of the game it
//! reads only the installed files, for the item pictures (`gameicons.rs`),
//! and finds its window, for the overlay; the hotkeys read which program is
//! in front.
//!
//! # Overhead
//!
//! The window draws only when there is something new: a snapshot changed
//! what it shows, or the user moved the mouse or pressed a key. A small
//! thread (the waker) waits on the snapshot slot, keeps the histories and
//! asks egui for a repaint, and for none while the window is minimised.
//! There is no continuous redraw. In the state the window is in during
//! play (the Session page, no panel, no row expanded, no menu, rows not in
//! graph mode) it asks only when the digest of what is shown changes
//! (`shown.rs`), and at least every `shown::SAFETY_NET`; in every other
//! state, for each snapshot. Each frame tells it which state it drew.
//!
//! # Settings
//!
//! The window holds every setting of `ds3sm.toml` ([`App::settings`]). The
//! Settings page edits them; each change is applied at once and the file
//! written ([`App::settings_changed`]). What the monitor owns (enforcement,
//! block-back, the kept marks, the borderless game window, the home
//! location) follows through [`Command::ReloadSettings`]; a few settings
//! are read only when monitoring starts, and their rows say so.
//!
//! The `[window]` table (`config::WindowSettings`) also holds what the
//! window remembers by itself: its position, size, whether it was
//! maximised and the Details panel's width, written when it closes.
//!
//! # The first start
//!
//! Until the first-run card's button is pressed (`first_run_done`), no
//! monitor is started: nothing is watched and the game is not opened. From
//! then on monitoring starts with the window ([`App::start_monitor`]),
//! after two chores in the data folder: a picked location database that
//! waited for this start is put in place, and run files older than the
//! chosen age are deleted (`data.rs` says exactly which, and where never).
//!
//! # Stopping and going on
//!
//! A monitor run ends when the game closes, or with an error. The window
//! stays: after the game has closed it starts a new run by itself, which
//! waits for the game again ([`App::follow_monitor`]); after an error it
//! says what went wrong, in its own words for the causes the monitor names
//! ([`StopCause`]), and offers "Reconnect" ([`App::reconnect`]). Each run
//! gets a fresh [`Shared`], command channel and waker thread, and starts
//! only once the thread of the run before has finished: two never overlap.
//! Without administrator rights no run is started at all; the page says so
//! and offers to start ds3sm again with them.
//!
//! # What the user can do to a player
//!
//! Rows, their menus and the Details panel only report what was asked for
//! (`detail::Action`); [`App::apply`] carries each out. A block, an unblock
//! and a temporary block go to the monitor as a [`Command`] (it owns the
//! block list and the firewall rules) and are answered with a toast that
//! offers Undo. Notes and tags are written by the window itself
//! (`people.rs`).
//!
//! # Hotkeys
//!
//! `hotkeys.rs` reads the keys on a thread of its own (Windows' Raw Input,
//! no hook, no polling) and passes on the presses and the keys being set;
//! [`App::hotkeys_frame`] keeps that thread told and carries the presses
//! out as the same clicks would. It runs from `eframe::App::logic`, which
//! eframe calls before every frame and also while the window is minimised
//! whenever a frame is asked for, as the thread does for each press: the
//! keys work with the window minimised too.
//!
//! # Files
//!
//! - this file: the window, the monitor thread and a clean stop;
//! - `shell.rs`: the top bar (title bar and tabs in one), the footer, the
//!   resize edges;
//! - `winframe.rs`: the few direct calls to Windows about the window;
//! - `theme.rs`: colours, fonts, sizes (the design tokens);
//! - `icons.rs`: our own outline icons, drawn as lines;
//! - `parts.rs`: the building blocks (button, switch, chip, ...);
//! - `toasts.rs`: the toasts (a queue, fades, sticky ones) and the alerts
//!   that raise them;
//! - `rows.rs`: what each Session row and the Details panel say, as data;
//! - `session.rs`: the Session page; `expand.rs`: a row's expanded part;
//! - `shown.rs`: what the window shows from a snapshot, as one number, and
//!   when the waker asks for a frame;
//! - `detail.rs`: the Details panel;
//! - `people.rs`: notes, tags and the block list, from the player history;
//! - `players.rs`, `blocks.rs`: the Players and Blocks pages, from the
//!   player history (they work with no game running);
//! - `connection.rs`: the Connection page (your own connection, the
//!   thorough check);
//! - `settings.rs`: the Settings page; `data.rs`: what it does to files
//!   in the data folder (old run files, a picked location database);
//! - `firstrun.rs`: the card shown before the first start;
//! - `localtime.rs`: calendar times, in UTC and the PC's own time;
//! - `hotkeys.rs`: the hotkeys: what each can do, their keys, the thread
//!   that reads them;
//! - `actions.rs` (`actions` feature): the Actions page, the top bar's
//!   Leave button and their toasts; everything of the actions in the
//!   window is there, so a build without them holds none of it;
//! - `overlay/`: the in-game overlay, a window of its own over the game,
//!   drawn on the processor and only when what it shows changes;
//! - `sound.rs`: the two optional alert sounds.

#[cfg(feature = "actions")]
mod actions;
mod blocks;
mod connection;
pub mod crashlog;
mod data;
mod detail;
mod expand;
mod firstrun;
#[cfg(feature = "game")]
mod gameicons;
mod hotkeys;
mod icons;
pub mod keeper;
mod localtime;
mod overlay;
mod parts;
mod people;
mod players;
mod report;
mod rows;
mod script;
mod session;
mod settings;
mod shell;
mod shown;
mod sound;
pub mod startup;
mod theme;
mod toasts;
mod winframe;

use crate::MonitorArgs;
use crate::config::{self, Settings, WindowSettings};
use crate::model::SteamId;
use crate::view::{Command, Control, Latest, Phase, Snapshot, StopCause};
use anyhow::{Result, anyhow};
use detail::Action;
use eframe::egui;
use parts::Tone;
use shell::{Status, Tab};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

/// The window's title and the name eframe knows the app by.
const TITLE: &str = "ds3sm";
/// How long the waker thread waits for a snapshot before checking the stop
/// flag again.
const WAKE_CHECK: Duration = Duration::from_millis(250);
/// How long closing the window waits for the monitor to finish its cleanup
/// (firewall rules, the run file) before giving up on it.
const STOP_WAIT: Duration = Duration::from_secs(10);
/// A second Block or Unblock of the same player within this time is not
/// carried out: it is the second click of a double-click, which lands on
/// the button the first one turned into.
const BLOCK_REPEAT: Duration = Duration::from_millis(500);
/// The Blocks page's times ("40 s ago") are worked out again at least this
/// often while it is shown.
const BLOCK_TIMES: i128 = 10 * 1_000_000_000;
/// The window's size when none is remembered, and the smallest it goes.
const DEFAULT_SIZE: [f32; 2] = [1056.0, 660.0];
/// Room left between a window grown for the first-run card and the
/// screen's height (the taskbar, the window's own frame).
const SCREEN_MARGIN: f32 = 80.0;
const MIN_SIZE: [f32; 2] = [720.0, 360.0];
/// How many frames the window is looked for to put it in its remembered
/// place before it is left where Windows opened it.
const PLACE_TRIES: u32 = 30;
/// The text tabs of the top bar.
const TABS: [Tab; 4] = [Tab::Session, Tab::Players, Tab::Blocks, Tab::Connection];
/// The Details panel stands beside the rows while they keep this much
/// width; in a narrower window it covers their right side instead.
const ROWS_BESIDE_PANEL: f32 = 600.0;
/// From this window width up, the panel is drawn no wider than leaves the
/// rows [`ROWS_BESIDE_PANEL`], so it stands beside them and the Session
/// table keeps its Ping column; below it, a wide panel covers the rows.
const CAP_PANEL_FROM: f32 = 960.0;
/// The panel's names for the toolkit: its own width, and the cap.
const PANEL: &str = "details";
const PANEL_CAPPED: &str = "details-capped";

/// The Details panel's drawn width from the remembered one (`None`: the
/// default), the width of the space it opens in and the window's width;
/// and whether it is capped. The remembered width is never changed here.
fn panel_width(stored: Option<f32>, space: f32, window: f32) -> (f32, bool) {
    let width = stored
        .unwrap_or(detail::WIDTH)
        .clamp(detail::WIDTH_MIN, detail::WIDTH_MAX);
    if window < CAP_PANEL_FROM {
        return (width, false);
    }
    let cap = (space - ROWS_BESIDE_PANEL).floor().max(detail::WIDTH_MIN);
    if width > cap {
        (cap, true)
    } else {
        (width, false)
    }
}
/// Put `text` on Windows' clipboard and say so with `done`, or say that it
/// could not be done.
fn copied(text: &str, done: &str) -> (Tone, String) {
    if winframe::copy_text(text) {
        (Tone::Neutral, done.to_owned())
    } else {
        (
            Tone::Warn,
            "Not copied: another program is using the clipboard. Try again.".to_owned(),
        )
    }
}

/// What stands in egui's own clipboard from the first frame on. eframe is
/// built without its clipboard support (and that support's packages), so
/// egui keeps copied text to itself and pastes only that. With something
/// always in there, Ctrl+V always arrives as a paste, and [`paste_in`]
/// swaps in what Windows' clipboard really holds.
const CLIPBOARD_SEED: &str = "\u{1}";

/// After a frame: what a field copied or cut in it (Ctrl+C, Ctrl+X) goes
/// to Windows' clipboard too.
fn copy_out(ctx: &egui::Context) {
    static SEEDED: AtomicBool = AtomicBool::new(false);
    let texts: Vec<String> = ctx.output(|o| {
        o.commands
            .iter()
            .filter_map(|c| match c {
                egui::OutputCommand::CopyText(t) if t != CLIPBOARD_SEED => Some(t.clone()),
                _ => None,
            })
            .collect()
    });
    if let Some(text) = texts.last() {
        winframe::copy_text(text);
    }
    if !SEEDED.swap(true, Ordering::Relaxed) {
        ctx.copy_text(CLIPBOARD_SEED.to_owned());
    }
}

/// Before a frame: a paste brings the text of Windows' clipboard (one
/// line: the window's fields are single lines), not egui's own copy.
fn paste_in(raw_input: &mut egui::RawInput) {
    if !raw_input
        .events
        .iter()
        .any(|e| matches!(e, egui::Event::Paste(_)))
    {
        return;
    }
    let text = winframe::clipboard_text().map(|t| {
        t.chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect::<String>()
    });
    raw_input.events.retain_mut(|e| match (e, &text) {
        (egui::Event::Paste(old), Some(new)) if !new.is_empty() => {
            old.clone_from(new);
            true
        }
        (egui::Event::Paste(_), _) => false,
        _ => true,
    });
}

/// How long the Connection page waits for the monitor to say a thorough
/// check has started before its button is free again.
const CHECK_ASKED: Duration = Duration::from_secs(3);

/// The least time between two runs the window starts by itself: a monitor
/// that keeps ending at once is left stopped, with its "Reconnect".
const AUTO_RESTART_GAP: Duration = Duration::from_secs(5);

/// Why a monitor run ended with an error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Stopped {
    /// The cause the monitor named (`None`: anything else).
    pub cause: Option<StopCause>,
    /// The error in the monitor's own words.
    pub detail: String,
}

/// What the helper thread of the file dialog reports.
enum Picking {
    /// A file was chosen; it is being checked and copied.
    Chosen,
    Done(Result<data::Added, String>),
}

/// A Session row coming or going.
#[derive(Clone, Copy, Debug)]
struct Fade {
    since: Instant,
    /// Going: the row is no longer in the session and is drawn for the
    /// fade only.
    out: bool,
}

/// The Session rows of the last frame the page was drawn, and for each row
/// that is fading in or out the moment that began.
struct Fader<R> {
    last: Vec<R>,
    fading: HashMap<u64, Fade>,
}

impl<R: Clone> Fader<R> {
    fn new() -> Self {
        Self {
            last: Vec::new(),
            fading: HashMap::new(),
        }
    }

    /// The page is not drawn: nothing it showed counts any more.
    fn forget(&mut self) {
        self.last.clear();
        self.fading.clear();
    }

    /// One drawn frame: `rows` (this frame's, each named by `key`) gets the
    /// rows that are fading out put back in their old places, `fades` the
    /// strength of each fading row and `gone` those only fading out.
    /// Nothing fades with `moves` off or when no rows were drawn last
    /// (the page just came into view). True while some row fades.
    fn step(
        &mut self,
        rows: &mut Vec<R>,
        key: impl Fn(&R) -> u64,
        moves: bool,
        now: Instant,
        fades: &mut HashMap<u64, f32>,
        gone: &mut HashSet<u64>,
    ) -> bool {
        let fresh = self.last.is_empty();
        if moves && !fresh {
            for row in rows.iter() {
                let k = key(row);
                if !self.last.iter().any(|r| key(r) == k) {
                    self.fading.insert(
                        k,
                        Fade {
                            since: now,
                            out: false,
                        },
                    );
                }
            }
            for row in &self.last {
                let k = key(row);
                let left = !rows.iter().any(|r| key(r) == k);
                if left && !self.fading.get(&k).is_some_and(|f| f.out) {
                    self.fading.insert(
                        k,
                        Fade {
                            since: now,
                            out: true,
                        },
                    );
                }
            }
        }
        let over = |f: &Fade| now.duration_since(f.since).as_secs_f32() >= theme::MOTION_FAST_S;
        self.fading.retain(|_, f| moves && !fresh && !over(f));
        // A row that came back while it was fading out is simply there.
        self.fading
            .retain(|k, f| !f.out || !rows.iter().any(|r| key(r) == *k));
        // The rows of this frame, with those fading out kept in their old
        // places; remembered whole for the next frame.
        for (at, row) in self.last.iter().enumerate() {
            if self.fading.get(&key(row)).is_some_and(|f| f.out) {
                rows.insert(at.min(rows.len()), row.clone());
            }
        }
        for (k, f) in &self.fading {
            let t = now.duration_since(f.since).as_secs_f32() / theme::MOTION_FAST_S;
            let eased = theme::ease(t);
            fades.insert(*k, if f.out { 1.0 - eased } else { eased });
            if f.out {
                gone.insert(*k);
            }
        }
        self.last.clone_from(rows);
        !self.fading.is_empty()
    }
}

/// What the Session page and its panel show in one frame.
struct SessionData {
    rows: Vec<rows::RowView>,
    /// How strongly each row that is fading in or out is drawn (0 to 1),
    /// and which rows are only fading out.
    fades: HashMap<u64, f32>,
    gone: HashSet<u64>,
    strips: Vec<String>,
    /// The connection facts of the player the Details panel is open for.
    connection: Vec<rows::Section>,
    /// The rows whose player is on ds3sm's block list.
    listed: HashSet<u64>,
    avatars: HashMap<u64, egui::TextureId>,
}

/// What the Players and Blocks pages and their panel show in one frame,
/// besides the lists of the player history.
struct ListData {
    /// The game's Recently Played With list (`None`: not read).
    recent: Option<HashSet<SteamId>>,
    /// The accounts on ds3sm's block list.
    blocked: HashSet<SteamId>,
    /// The Blocks page's table (empty on the Players page).
    block_rows: Arc<Vec<blocks::Row>>,
    /// Changes whenever `block_rows` does.
    block_version: u64,
    /// The game's own block list: how many accounts, seconds to refresh.
    game: Option<(usize, Option<f32>)>,
    /// A session is being monitored (Steam's block list is read).
    running: bool,
    /// The player the Details panel is open for, and whether they are on
    /// ds3sm's block list.
    selected: Option<(rows::RowView, bool)>,
}

/// What the window and its two helper threads share.
#[derive(Default)]
struct Shared {
    /// The newest snapshot, kept after it is drawn (the window redraws from
    /// it on mouse movement too).
    snapshot: Mutex<Option<Snapshot>>,
    /// The number of the snapshot in `snapshot`, from [`next_seq`]; changed
    /// (while its lock is held) whenever the snapshot is, so what is worked
    /// out from one snapshot can be kept until the next.
    seq: AtomicU64,
    /// The monitor's error, if it stopped with one.
    error: Mutex<Option<Stopped>>,
    /// The last minute of each player's ping, for the graph row mode.
    /// Kept by the waker thread, so it stays whole while the window is
    /// minimised and not drawing.
    history: Mutex<rows::PingHistory>,
    /// The last five minutes of the user's own connection and the last
    /// thorough check, kept by the waker thread like the ping history.
    own: Mutex<connection::OwnHistory>,
    /// The monitor thread has returned.
    ended: AtomicBool,
    /// The window is minimised: snapshots are kept but not drawn.
    minimised: AtomicBool,
    /// What the window drew in its last frame, for the waker's digest
    /// (`shown.rs`); put there each frame.
    view: Mutex<shown::View>,
}

/// Numbers for snapshots, unique for the life of the window: a new run's
/// [`Shared`] never repeats one an earlier run used.
static SNAPSHOT_SEQ: AtomicU64 = AtomicU64::new(0);

fn next_seq() -> u64 {
    SNAPSHOT_SEQ.fetch_add(1, Ordering::Relaxed) + 1
}

impl Shared {
    /// Put `snap` in place, with a new number.
    fn put(&self, snap: Option<Snapshot>) {
        let mut slot = lock(&self.snapshot);
        *slot = snap;
        self.seq.store(next_seq(), Ordering::SeqCst);
    }
}

/// The Session rows worked out from one snapshot, and what they were
/// worked out for: the snapshot's number, the lead setting and the rows
/// shown in full.
struct RowCache {
    seq: u64,
    lead: config::LeadName,
    full: Vec<u64>,
    built: rows::Built,
}

/// What the Blocks page's rows are worked out from, as far as it changes:
/// the history's lists, the running monitor's lists and the time.
struct BlockKey {
    lists: u64,
    steam: Option<Arc<Vec<crate::view::Who>>>,
    game: Option<Arc<HashSet<SteamId>>>,
    temporary: Vec<crate::view::TempBlockView>,
    marks: Vec<(crate::view::Who, crate::blockedme::Mark)>,
    tick: i128,
}

impl BlockKey {
    /// Whether both hold the same lists: the monitor's two shared lists by
    /// identity (it keeps one for as long as it does not change).
    fn same(&self, other: &BlockKey) -> bool {
        fn same_arc<T>(a: &Option<Arc<T>>, b: &Option<Arc<T>>) -> bool {
            match (a, b) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
        }
        self.lists == other.lists
            && same_arc(&self.steam, &other.steam)
            && same_arc(&self.game, &other.game)
            && self.temporary == other.temporary
            && self.marks == other.marks
            && self.tick == other.tick
    }
}

/// Whether a Block or Unblock of `id` at `now` repeats the last one
/// (`last`) too soon to be meant ([`BLOCK_REPEAT`]).
fn block_repeat(last: Option<(SteamId, Instant)>, id: SteamId, now: Instant) -> bool {
    last.is_some_and(|(was, at)| was == id && now.saturating_duration_since(at) < BLOCK_REPEAT)
}

/// The toast for a temporary block: the profile opens only when Steam's
/// block list does not have the player yet.
fn temp_block_words(name: &str, opens: bool) -> String {
    if opens {
        format!(
            "Temporary block of {name} started. Block them on their Steam profile, which opens now."
        )
    } else {
        format!("Tracked {name} as a temporary block")
    }
}

/// The settings a run started with: the window's, with the start-only ones
/// as the monitor says it took them (`Snapshot::started`), so a change made
/// between the window's start and the monitor's is still seen as pending.
fn started_settings(now: &Settings, started: Option<crate::view::StartedWith>) -> Settings {
    let mut s = now.clone();
    let Some(started) = started else {
        return s;
    };
    s.tcp_fallback = started.tcp_fallback;
    #[cfg(feature = "game")]
    {
        s.read_game = started.read_game;
    }
    s
}

/// The toast for a settings file that could not be read when the Settings
/// page was opened: unlike at the start, the settings in use stay.
fn unreadable_text(kept: bool) -> String {
    let mut text =
        "The settings file could not be read, so the settings in use stay as they were.".to_owned();
    if kept {
        text.push_str(&format!(
            " The old file is kept as {}.bad.",
            config::FILE_NAME
        ));
    }
    text
}

/// The window's state.
struct App {
    shared: Arc<Shared>,
    /// Stops the monitor (and with it the waker thread).
    stop: Arc<AtomicBool>,
    /// Commands to the monitor.
    commands: Sender<Command>,
    /// Notes, tags and the block list.
    people: people::People,
    /// The keys of the Session rows that are expanded.
    open: HashSet<u64>,
    /// The Details panel, when open.
    detail: Option<detail::State>,
    toasts: toasts::Stack,
    /// The alerts of the last snapshot, so each raises its toast once.
    seen: toasts::Seen,
    /// The players' Steam avatars as the renderer holds them, by Steam ID.
    textures: HashMap<u64, egui::TextureHandle>,
    /// What was chosen on the Players and Blocks pages.
    players: players::State,
    blocks: blocks::State,
    connection: connection::State,
    /// When a thorough check was asked for, until the monitor shows it.
    check_asked: Option<Instant>,
    /// The finished thorough check a toast has been shown for (its time).
    check_told: Option<i128>,
    /// The players (row keys) a toast has said have invalid stats, in this
    /// run of the window.
    stat_told: HashSet<u64>,
    /// The snapshot `tell_stats` last looked at (its number).
    stats_seq: u64,
    /// The last occupant of each game slot (the key of a game-only row),
    /// and the snapshot that was seen in (`follow_slots`).
    occupants: HashMap<u64, (String, Option<u64>)>,
    occupants_seq: u64,
    /// The Session rows of the latest snapshot (`session_data`).
    row_cache: Option<RowCache>,
    /// The Blocks page's rows, what they were worked out from, and their
    /// version (raised each time they are worked out again).
    block_cache: Option<(BlockKey, Arc<Vec<blocks::Row>>)>,
    block_version: u64,
    /// The last Block or Unblock carried out: whom and when.
    last_block: Option<(SteamId, Instant)>,
    /// The settings file could not be read when the Settings page was
    /// opened: the settings in use were kept, and closing the window does
    /// not write the file.
    unreadable_file: bool,
    /// The keys of the settings file whose values could not be used, as
    /// last said in a toast.
    ignored_told: Vec<String>,
    /// This run's monitor has no player history, and that was said.
    history_told: bool,
    /// The hotkeys' keys, parsed once per change of their texts.
    bindings: hotkeys::Bindings,
    monitor: Option<JoinHandle<()>>,
    waker: Option<JoinHandle<()>>,
    /// The page shown.
    tab: Tab,
    /// The page shown when the top bar was drawn in the last frame (set
    /// right after it each frame, so later in a frame it is this frame's
    /// page): the Settings page is read anew when it is opened.
    last_tab: Tab,
    /// The overlay was last told to show its preview (`overlay_preview`).
    overlay_previewed: bool,
    /// The clock of the ping history: its times are seconds since this.
    started: Instant,
    /// Every setting of `ds3sm.toml`. The Settings page changes them and
    /// each change is written at once; the `[window]` part also holds where
    /// the window is, written on exit.
    settings: Settings,
    /// The Settings page, and the facts it shows beside the settings.
    prefs: settings::State,
    env: settings::Env,
    /// The data folder (`runs/`, `geo/`).
    data_dir: PathBuf,
    /// The first-run card is up: no monitor has been started.
    first_run: bool,
    /// The window was looked at once for the first-run card's height
    /// ([`App::fit_first_run`]).
    first_run_fitted: bool,
    /// The window has no administrator rights, so no monitor is started.
    not_elevated: bool,
    /// The game closed while this window was open, and no session has been
    /// seen since: the waiting screen says so.
    game_closed: bool,
    /// When the window last started a run by itself.
    auto_restarted: Option<Instant>,
    /// The toast about a missing location database has been shown.
    told_no_database: bool,
    /// The Details panel is sliding shut: still drawn, no longer used.
    detail_shut: bool,
    /// A text field had the keyboard in the last frame (Escape then only
    /// leaves the field).
    typing_last: bool,
    /// The Session rows of the last frame the page was drawn, and the rows
    /// fading in or out (`fade_rows`); forgotten while the page is not
    /// drawn.
    row_fades: Fader<rows::RowView>,
    /// What a monitor is started with, until one is.
    unstarted: Option<(Control, Latest)>,
    /// The file dialog's helper thread, while it runs.
    picking: Option<Receiver<Picking>>,
    /// The problem report's helper thread, while it runs (`report.rs`).
    report: report::Export,
    /// Windows' own title bar still has to be coloured (the fallback).
    tint_pending: bool,
    /// The window still has to be given the exe's icon.
    icon_pending: bool,
    /// The size setting the window's smallest size was last set for.
    min_zoom: Option<f32>,
    /// The window still has to be moved to its remembered place (and then
    /// maximised, if the flag says so).
    place_pending: Option<(i32, i32, bool)>,
    /// Frames in which the window was not found to be put in its place
    /// (given up at [`PLACE_TRIES`]).
    place_tries: u32,
    /// The window is to be minimised once it has its place (it follows a
    /// minimised one, `Opened`).
    minimise_pending: bool,
    /// The Actions page and the Leave button (`actions.rs`).
    #[cfg(feature = "actions")]
    actions: actions::State,
    /// The hotkeys' thread, from the first time a key is to be read.
    hotkeys: Option<hotkeys::Hotkeys>,
    /// The window's side of setting a key (`hotkeys::CaptureState`).
    capture: hotkeys::CaptureState,
    /// Draw every snapshot, as before `shown.rs`: never in this build.
    repaint_always: bool,
    /// The in-game overlay (`overlay/`): told each snapshot by the waker
    /// thread and each change of its settings by the window.
    overlay: Arc<overlay::Driver>,
}

/// How the window opens: where it was, as large as it was, with or without
/// Windows' own title bar.
fn options(window: &WindowSettings, opened: Opened) -> eframe::NativeOptions {
    // In the window's own units (points at size 100 %), as the size is
    // remembered: the smallest window grows with the size setting.
    let min = min_size(window.zoom());
    let size = match (window.width, window.height) {
        (Some(w), Some(h)) => [w, h],
        _ => DEFAULT_SIZE,
    };
    let size = [size[0].max(min[0]), size[1].max(min[1])];
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(TITLE)
        .with_inner_size(size)
        .with_min_inner_size(min)
        .with_decorations(window.native_title_bar)
        // An empty icon: the toolkit then sets none (not its own), and the
        // window takes the exe's (`winframe::exe_icon`).
        .with_icon(egui::IconData::default());
    // With a place to return to, the window is moved there and only then
    // maximised (`App::place_window`), so it maximises on the monitor it
    // was on; without one it opens where Windows puts it.
    if place_of(window).is_none() {
        viewport = viewport.with_maximized(window.maximized);
    }
    // A window that opens by itself after the game closed takes the front
    // from nothing.
    if opened.after_game {
        viewport = viewport.with_active(false);
    }
    eframe::NativeOptions {
        viewport,
        ..Default::default()
    }
}

/// The smallest window at the size setting `zoom`, in the window's own
/// units (points at size 100 %): [`MIN_SIZE`] points at that size.
fn min_size(zoom: f32) -> [f32; 2] {
    [MIN_SIZE[0] * zoom, MIN_SIZE[1] * zoom]
}

/// The height a window `inner` points high grows to when its page is
/// `short_by` points too short for the first-run card: just enough, and
/// never past the screen (`screen` points high, less [`SCREEN_MARGIN`]).
/// `None`: the card fits, or there is no room to grow.
fn fitted_height(inner: f32, short_by: f32, screen: Option<f32>) -> Option<f32> {
    if short_by <= 0.5 {
        return None;
    }
    let wanted = inner + short_by.ceil();
    let height = screen.map_or(wanted, |s| wanted.min(s - SCREEN_MARGIN));
    (height > inner + 0.5).then_some(height)
}

/// The size (points at the current size setting) a window of `inner`
/// points must grow to, to be no smaller than [`MIN_SIZE`]; `None`: it is
/// large enough.
fn grown(inner: egui::Vec2) -> Option<egui::Vec2> {
    let min = egui::Vec2::from(MIN_SIZE);
    // A little slack: the size arrives rounded to whole pixels.
    (inner.x < min.x - 0.5 || inner.y < min.y - 0.5).then(|| inner.max(min))
}

/// The remembered top-left corner, in screen pixels, if a display still
/// shows it.
fn place_of(window: &WindowSettings) -> Option<(i32, i32)> {
    let (x, y) = (window.x?, window.y?);
    winframe::on_a_display(x, y).then_some((x, y))
}

/// Open the window and run until it is closed. Returns after the monitor
/// (if one was started) has stopped and cleaned up.
pub fn run() -> Result<()> {
    winframe::dpi_aware();
    let (settings, fallback) = config::load_checked(&config::path());
    let opened = Opened::from_args(std::env::args().skip(1));
    eframe::run_native(
        TITLE,
        options(&settings.window, opened),
        Box::new(move |cc| {
            theme::install(&cc.egui_ctx);
            cc.egui_ctx.set_zoom_factor(settings.window.zoom());
            let mut app = App::start(cc.egui_ctx.clone(), settings);
            app.game_closed = opened.after_game;
            app.minimise_pending = opened.minimised;
            // An unreadable settings file: said once, until dismissed.
            if let Some(fallback) = fallback {
                let toast = toasts::Toast::new(Tone::Warn, fallback.text()).sticky();
                app.toasts.push(toast, Instant::now());
            }
            Ok(Box::new(app))
        }),
    )
    // eframe's error holds types that can't cross threads; keep its text.
    .map_err(|e| anyhow!("the window could not be opened: {e}"))?;
    // "Restart ds3sm" (Settings, Game): the window is closed and its
    // monitor stopped, so the next one meets nothing of this one. The
    // keeper starts it once this process has ended; a window without a
    // keeper starts it itself.
    if RESTART.load(Ordering::SeqCst) && !keeper::ask(keeper::Next::Restart) {
        winframe::start_again(&[]).map_err(|e| anyhow!("ds3sm could not be started again: {e}"))?;
    }
    Ok(())
}

/// Set by "Restart ds3sm": the program is started again after the window
/// has closed ([`run`]).
static RESTART: AtomicBool = AtomicBool::new(false);

/// The window was started by the keeper after the window before it asked
/// for that, when the game closed ([`App::follow_monitor`]).
const AFTER_GAME: &str = "--after-game";
/// With [`AFTER_GAME`]: the window before it was minimised, so this one is.
const MINIMISED: &str = "--minimised";

/// How this window was started, from the program's arguments.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Opened {
    after_game: bool,
    minimised: bool,
}

impl Opened {
    fn from_args(args: impl Iterator<Item = String>) -> Opened {
        let mut opened = Opened::default();
        for arg in args {
            match arg.as_str() {
                AFTER_GAME => opened.after_game = true,
                MINIMISED => opened.minimised = true,
                _ => {}
            }
        }
        // Minimised only as the window before it was.
        opened.minimised &= opened.after_game;
        opened
    }
}

impl App {
    /// Build the window's state and, unless this is the first start, start
    /// monitoring.
    fn start(ctx: egui::Context, settings: Settings) -> Self {
        let shared = Arc::new(Shared::default());
        let stop = Arc::new(AtomicBool::new(false));
        let (commands, rx) = mpsc::channel();
        let started = Instant::now();
        let args = MonitorArgs::defaults().with_data_paths();
        let data_dir = crate::paths::data_dir().to_path_buf();
        let env = blank_env(&data_dir);
        let people = people::People::open(&args.players_db);
        let window = &settings.window;
        let mut app = App {
            shared: Arc::clone(&shared),
            stop: Arc::clone(&stop),
            commands,
            people,
            open: HashSet::new(),
            detail: None,
            toasts: toasts::Stack::default(),
            seen: toasts::Seen::default(),
            textures: HashMap::new(),
            players: players::State::default(),
            blocks: blocks::State::default(),
            connection: connection::State::default(),
            check_asked: None,
            check_told: None,
            stat_told: HashSet::new(),
            stats_seq: 0,
            occupants: HashMap::new(),
            occupants_seq: 0,
            row_cache: None,
            block_cache: None,
            block_version: 0,
            last_block: None,
            unreadable_file: false,
            ignored_told: Vec::new(),
            history_told: false,
            bindings: hotkeys::Bindings::default(),
            monitor: None,
            waker: None,
            tab: Tab::Session,
            last_tab: Tab::Session,
            overlay_previewed: false,
            started,
            tint_pending: window.native_title_bar,
            icon_pending: true,
            min_zoom: None,
            place_pending: place_of(window).map(|(x, y)| (x, y, window.maximized)),
            place_tries: 0,
            minimise_pending: false,
            settings,
            prefs: settings::State::default(),
            env,
            data_dir,
            first_run: false,
            first_run_fitted: false,
            not_elevated: false,
            game_closed: false,
            auto_restarted: None,
            told_no_database: false,
            detail_shut: false,
            typing_last: false,
            row_fades: Fader::new(),
            unstarted: None,
            picking: None,
            report: report::Export::default(),
            #[cfg(feature = "actions")]
            actions: actions::State::default(),
            hotkeys: None,
            capture: hotkeys::CaptureState::default(),
            repaint_always: repaint_always(),
            overlay: Arc::new(overlay::Driver::new()),
        };
        app.overlay.configure(
            &app.settings.window.overlay,
            app.settings.window.sounds,
            None,
        );
        // Once at the start, for the count on the Blocks tab; after that
        // only while the Players or Blocks page is open.
        app.people.load_lists();
        // Said once: the marker is gone after this.
        if crashlog::take_news(&app.data_dir) {
            let toast = toasts::Toast::new(
                Tone::Warn,
                "ds3sm hit an error last time. The details are in crash.log in the data folder.",
            )
            .with("Open folder", Some(Action::OpenDataFolder))
            .sticky();
            app.toasts.push(toast, Instant::now());
        }
        app.refresh_env();
        app.apply_animations(&ctx);

        let latest = Latest::default();
        let ctl = Control {
            stop,
            snapshots: Some(latest.clone()),
            commands: Some(rx),
        };
        app.unstarted = Some((ctl, latest));
        if app.settings.window.first_run_done {
            app.begin(&ctx, true);
        } else {
            app.first_run = true;
        }
        app
    }

    /// Start monitoring, or say why not: without administrator rights the
    /// packet timing cannot start, so no run is begun (it would wait for
    /// the game and fail only then).
    fn begin(&mut self, ctx: &egui::Context, purge: bool) {
        self.not_elevated = !crate::win::is_admin();
        if !self.not_elevated {
            self.start_monitor(ctx, purge);
        }
    }

    /// Start a new run after the last one ended: a fresh shared state,
    /// command channel and waker for it. Nothing happens while the last
    /// run's thread is still at work (two runs must never overlap) or once
    /// the window is closing.
    fn reconnect(&mut self, ctx: &egui::Context) {
        if self.stop.load(Ordering::SeqCst) || self.first_run {
            return;
        }
        if self.monitor.as_ref().is_some_and(|h| !h.is_finished()) {
            return;
        }
        if let Some(h) = self.monitor.take() {
            let _ = h.join();
        }
        // The old waker ends by itself: its run's state says "ended".
        self.waker = None;
        self.shared = Arc::new(Shared::default());
        let (commands, rx) = mpsc::channel();
        self.commands = commands;
        let latest = Latest::default();
        let ctl = Control {
            stop: Arc::clone(&self.stop),
            snapshots: Some(latest.clone()),
            commands: Some(rx),
        };
        self.unstarted = Some((ctl, latest));
        self.check_asked = None;
        self.check_told = None;
        self.env.started = None;
        self.history_told = false;
        #[cfg(feature = "actions")]
        self.actions.new_run();
        self.begin(ctx, false);
    }

    /// After the game has closed, wait for it again: the run that watched
    /// it has ended without an error. A run that ended with an error stays
    /// stopped (the page offers "Reconnect").
    ///
    /// The waiting is done by a new ds3sm, and this one closes. Steam
    /// counts every program that named the game through its library as
    /// the game until that program ends (ending the library's use is not
    /// enough), so a ds3sm that stayed would keep the game "running" in
    /// Steam. The new one has not touched Steam's library, and does so
    /// only when the game is back. It opens where this one is, minimised
    /// if this one is, and takes the front from nothing. Not while a field
    /// is typed in: the text would be lost.
    ///
    /// The new one is started by the keeper ([`keeper`]) after this one
    /// has ended, never by this one: Steam counts what this process
    /// starts as the game too. With no keeper waiting, this one goes on
    /// as before (a new run in this process).
    fn follow_monitor(&mut self, ctx: &egui::Context) {
        if self.first_run || self.not_elevated {
            return;
        }
        let phase = lock(&self.shared.snapshot).as_ref().map(|s| s.phase);
        if phase == Some(Phase::Running) {
            self.game_closed = false;
        }
        if !self.shared.ended.load(Ordering::SeqCst)
            || lock(&self.shared.error).is_some()
            || phase != Some(Phase::GameExited)
        {
            return;
        }
        // A run that ends again at once is not started a third time.
        if self
            .auto_restarted
            .is_some_and(|t| t.elapsed() < AUTO_RESTART_GAP)
        {
            // Looked at again when the gap is over, with no input needed.
            ctx.request_repaint_after(AUTO_RESTART_GAP);
            return;
        }
        if ctx.text_edit_focused() {
            ctx.request_repaint_after(Duration::from_secs(1));
            return;
        }
        self.auto_restarted = Some(Instant::now());
        self.game_closed = true;
        // The place and size first: the new window reads them.
        self.save_window();
        let minimised = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        if keeper::ask(keeper::Next::AfterGame { minimised }) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        } else {
            self.reconnect(ctx);
        }
    }

    /// Start the monitor thread and the waker thread, after the chores in
    /// the data folder that must come before a monitor opens its files.
    /// `purge`: old run files may be deleted now (never at the very first
    /// start, when the user has not seen the setting yet).
    fn start_monitor(&mut self, ctx: &egui::Context, purge: bool) {
        let Some((ctl, latest)) = self.unstarted.take() else {
            return;
        };
        data::finish_pending(&self.data_dir);
        if purge {
            self.purge_old_runs();
        }
        // GeoLite2 when the user has added it, in every build; otherwise
        // the build's own default.
        let database = data::database(&self.data_dir);
        self.env.database = database;
        self.env.database_waiting = false;
        self.env.database_started = Some(database);
        if database == data::Database::None && !self.told_no_database {
            self.told_no_database = true;
            self.toast(
                Tone::Neutral,
                "No location database in the geo folder, so players' places are not shown.".into(),
                vec![("Settings", Action::ShowData)],
            );
        }
        let mut args = MonitorArgs::defaults();
        if database == data::Database::GeoLite {
            args.geo = self.data_dir.join(crate::geo::GEOLITE_CITY);
        }
        let stop = Arc::clone(&self.stop);
        let started = self.started;
        self.monitor = {
            let shared = Arc::clone(&self.shared);
            let ctx = ctx.clone();
            std::thread::Builder::new()
                .name("monitor".into())
                .spawn(move || {
                    // A panic must end the run like an error does, or the
                    // window would wait for it for ever.
                    let run = std::panic::AssertUnwindSafe(|| crate::monitor::run(args, ctl));
                    let stopped = match std::panic::catch_unwind(run) {
                        Ok(Ok(())) => None,
                        Ok(Err(e)) => {
                            let cause = e.downcast_ref::<StopCause>().copied();
                            let all = format!("{e:#}");
                            // The window says a named cause in its own
                            // words: keep only what lies behind it.
                            let detail = cause
                                .and_then(|c| all.strip_prefix(&format!("{c}: ")))
                                .unwrap_or(&all)
                                .to_owned();
                            Some(Stopped { cause, detail })
                        }
                        Err(_) => Some(Stopped {
                            cause: None,
                            detail: "the monitor stopped unexpectedly".into(),
                        }),
                    };
                    if stopped.is_some() {
                        *lock(&shared.error) = stopped;
                    }
                    shared.ended.store(true, Ordering::SeqCst);
                    ctx.request_repaint();
                })
                .ok()
        };
        let shared = Arc::clone(&self.shared);
        if self.monitor.is_none() {
            *lock(&shared.error) = Some(Stopped {
                cause: None,
                detail: "the monitor thread could not be started".into(),
            });
            shared.ended.store(true, Ordering::SeqCst);
        }
        self.waker = spawn_waker(
            ctx.clone(),
            shared,
            latest,
            stop,
            started,
            true,
            self.repaint_always,
            Arc::clone(&self.overlay),
        );
    }

    /// Delete the run files older than the chosen age, if the data folder
    /// is ds3sm's own (`data.rs` has the exact rules), and say so.
    fn purge_old_runs(&mut self) {
        let Some(days) = self.settings.window.purge_after() else {
            return;
        };
        if !data::own_folder(&self.data_dir, &crate::paths::exe_dir()) {
            return;
        }
        let plan = data::purge_plan(&self.data_dir.join("runs"), days, SystemTime::now());
        let (files, bytes) = data::purge(&plan);
        if files > 0 {
            let text = format!(
                "Deleted run files older than {days} days ({} freed).",
                data::size_text(bytes)
            );
            self.toast(Tone::Neutral, text, Vec::new());
        }
    }

    /// Bring the facts the Settings page shows up to date.
    fn refresh_env(&mut self) {
        self.env.windows_animations = winframe::windows_animations();
        let days = self.settings.window.purge_after();
        self.env.database = data::database(&self.data_dir);
        self.env.database_waiting = data::pending(&self.data_dir);
        self.env.purge_here = data::own_folder(&self.data_dir, &crate::paths::exe_dir());
        self.env.purge = match days {
            Some(days) if self.env.purge_here => {
                let runs = self.data_dir.join("runs");
                let plan = data::purge_plan(&runs, days, SystemTime::now());
                (plan.runs, plan.bytes)
            }
            _ => (0, 0),
        };
    }

    /// Let things move, or not: the setting, and Windows' own.
    fn apply_animations(&self, ctx: &egui::Context) {
        let on = self.settings.window.animations && self.env.windows_animations;
        let time = if on { theme::MOTION_S } else { 0.0 };
        ctx.all_styles_mut(|style| style.animation_time = time);
    }

    /// The Settings page was opened: take what changed in the file since
    /// (by hand, or by the command line), and look at the data folder. A
    /// file that can't be read changes nothing: the settings in use stay,
    /// and the window does not write the file when it closes.
    fn open_settings(&mut self) {
        let (loaded, fallback) = config::load_checked(&config::path());
        match fallback {
            // The file is not valid TOML: nothing of it is taken.
            Some(config::Fallback::Defaults { kept }) => {
                if !self.unreadable_file {
                    let toast = toasts::Toast::new(Tone::Warn, unreadable_text(kept));
                    self.toasts.push(toast.sticky(), Instant::now());
                }
                self.unreadable_file = true;
            }
            // Read, whole or apart from values that keep their defaults
            // (said once for the same keys).
            usable => {
                let window = self.settings.window.clone();
                self.settings = loaded;
                self.settings.window = window;
                self.unreadable_file = false;
                let ignored = match &usable {
                    Some(config::Fallback::Ignored(keys)) => keys.clone(),
                    _ => Vec::new(),
                };
                if let Some(fallback) = usable
                    && ignored != self.ignored_told
                {
                    let toast = toasts::Toast::new(Tone::Warn, fallback.text());
                    self.toasts.push(toast.sticky(), Instant::now());
                }
                self.ignored_told = ignored;
            }
        }
        self.refresh_env();
    }

    /// A setting was changed in the window: apply it now and write the
    /// file. `before` is what the settings were.
    fn settings_changed(&mut self, ctx: &egui::Context, before: &Settings) {
        let now = self.settings.window.clone();
        let was = &before.window;
        if now.size_percent != was.size_percent {
            ctx.set_zoom_factor(now.zoom());
        }
        if now.animations != was.animations {
            self.apply_animations(ctx);
        }
        if now.native_title_bar != was.native_title_bar {
            ctx.send_viewport_cmd(egui::ViewportCommand::Decorations(now.native_title_bar));
            self.tint_pending = now.native_title_bar;
        }
        if now.purge_days != was.purge_days {
            self.refresh_env();
        }
        if now.overlay != was.overlay || now.sounds != was.sounds {
            // A copy, so no lock is held while the overlay's thread starts
            // or ends.
            let snap = lock(&self.shared.snapshot).clone();
            self.overlay
                .configure(&now.overlay, now.sounds, snap.as_ref());
        }
        match config::save(&self.settings) {
            // A file that could not be read is now the settings in use.
            Ok(()) => self.unreadable_file = false,
            Err(e) => {
                let text = format!("The settings were not saved: {e:#}");
                self.toast(Tone::Warn, text, Vec::new());
            }
        }
        // What is not the window's own is the monitor's: tell it.
        let mut window_only = before.clone();
        window_only.window = now;
        let running = self.monitor.is_some() && !self.shared.ended.load(Ordering::SeqCst);
        if window_only != self.settings && running {
            let _ = self.commands.send(Command::ReloadSettings);
        }
    }

    /// "Start monitoring" on the first-run card.
    fn first_start(&mut self, ctx: &egui::Context) {
        self.first_run = false;
        self.settings.window.first_run_done = true;
        if let Err(e) = config::save(&self.settings) {
            let text = format!("The settings were not saved: {e:#}");
            self.toast(Tone::Warn, text, Vec::new());
        }
        self.begin(ctx, false);
    }

    /// Carry out what the Settings page asked for that is not a setting.
    fn act(&mut self, ctx: &egui::Context, act: settings::Act) {
        use settings::Act;
        let said = match act {
            Act::Copy(text) => Some(copied(&text, "Path copied")),
            Act::ExportReport { week } => {
                let data_dir = self.data_dir.clone();
                self.report
                    .start(ctx, data_dir, config::path(), week)
                    .err()
                    .map(|e| (Tone::Warn, e))
            }
            Act::Restart => {
                // The new window is started by `run`, once this one has
                // closed and its monitor has stopped.
                RESTART.store(true, Ordering::SeqCst);
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                None
            }
            Act::ChooseDatabase => {
                self.choose_database(ctx);
                None
            }
            Act::OpenGeolitePage => crate::win::open_geolite_page()
                .err()
                .map(|e| (Tone::Warn, format!("{e:#}"))),
            Act::OpenDisplayGuide => crate::win::open_display_guide()
                .err()
                .map(|e| (Tone::Warn, format!("{e:#}"))),
            Act::OpenDataFolder => {
                let folder = std::path::absolute(or_here(&self.data_dir));
                folder
                    .map_err(anyhow::Error::from)
                    .and_then(|folder| crate::win::open_folder(&folder))
                    .err()
                    .map(|e| (Tone::Warn, format!("{e:#}")))
            }
        };
        if let Some((tone, text)) = said {
            self.toast(tone, text, Vec::new());
        }
    }

    /// Ask for a GeoLite2 City file with Windows' own dialog, on a helper
    /// thread (the call returns only when the dialog closes), and add it.
    fn choose_database(&mut self, ctx: &egui::Context) {
        if self.picking.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let data_dir = self.data_dir.clone();
        let ctx = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("file-dialog".into())
            .spawn(move || {
                let filter = [
                    ("MaxMind database (*.mmdb)", "*.mmdb"),
                    ("All files", "*.*"),
                ];
                let title = "Choose the GeoLite2 City file";
                if let Some(file) = winframe::pick_file(TITLE, title, &filter) {
                    let _ = tx.send(Picking::Chosen);
                    ctx.request_repaint();
                    let _ = tx.send(Picking::Done(data::add_geolite(&file, &data_dir)));
                }
                drop(tx);
                ctx.request_repaint();
            });
        if spawned.is_ok() {
            self.picking = Some(rx);
        }
    }

    /// Take the problem report's result, once its thread has finished, and
    /// tell the Settings page whether one is being made.
    fn poll_report(&mut self) {
        if let Some(result) = self.report.poll() {
            self.toasts.push(report::toast(&result), Instant::now());
        }
        self.prefs.report_busy = self.report.busy();
    }

    /// Take what the file dialog's thread has reported.
    fn poll_picking(&mut self) {
        let Some(rx) = &self.picking else { return };
        let mut done = None;
        let mut over = false;
        loop {
            match rx.try_recv() {
                Ok(Picking::Chosen) => self.env.adding = true,
                Ok(Picking::Done(result)) => done = Some(result),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    over = true;
                    break;
                }
            }
        }
        if over {
            self.picking = None;
            self.env.adding = false;
        }
        let Some(result) = done else { return };
        self.refresh_env();
        let (tone, text) = match result {
            Ok(data::Added::Now) => (Tone::Neutral, "GeoLite2 City was added.".to_owned()),
            Ok(data::Added::AtNextStart) => (
                Tone::Neutral,
                "GeoLite2 City was added. It is used from the next start of ds3sm.".to_owned(),
            ),
            Err(why) => (Tone::Warn, why),
        };
        self.toast(tone, text, Vec::new());
    }

    /// Keep the size setting inside its limits (Ctrl + and Ctrl - are
    /// egui's own and know no limits) and remember it.
    fn keep_size(&mut self, ctx: &egui::Context) {
        let zoom = ctx.zoom_factor();
        let (min, max) = (
            WindowSettings::SIZE_MIN as f32 / 100.0,
            WindowSettings::SIZE_MAX as f32 / 100.0,
        );
        let kept = zoom.clamp(min, max);
        if kept != zoom {
            ctx.set_zoom_factor(kept);
        }
        self.settings.window.size_percent = (kept * 100.0).round() as u32;
        self.keep_min_size(ctx, kept);
    }

    /// Once, the first time the first-run card is drawn: grow an ordinary
    /// window that is too short for the whole card ([`fitted_height`]), so
    /// the card opens without a scroll bar whatever the size setting and
    /// the build's lines. After that the window's size is the user's.
    fn fit_first_run(&mut self, ctx: &egui::Context, short_by: f32) {
        if self.first_run_fitted {
            return;
        }
        let seen = ctx.input(|i| {
            let v = i.viewport();
            let ordinary = !v.maximized.unwrap_or(false)
                && !v.fullscreen.unwrap_or(false)
                && !v.minimized.unwrap_or(false);
            v.inner_rect
                .map(|r| (r.size(), v.monitor_size.map(|m| m.y), ordinary))
        });
        let Some((inner, screen, ordinary)) = seen else {
            return;
        };
        self.first_run_fitted = true;
        if !ordinary {
            return;
        }
        if let Some(h) = fitted_height(inner.y, short_by, screen) {
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(inner.x, h)));
        }
    }

    /// Once per size setting: make the smallest window [`MIN_SIZE`] points
    /// at that size (the toolkit turns points into pixels with the size
    /// applied), and grow an ordinary window that is now smaller.
    fn keep_min_size(&mut self, ctx: &egui::Context, zoom: f32) {
        if self.min_zoom == Some(zoom) {
            return;
        }
        // The window's size as of this frame, unless it is minimised (then
        // it is done once it is shown again).
        let grow = ctx.input(|i| {
            let v = i.viewport();
            if v.minimized.unwrap_or(false) {
                return Err(());
            }
            let ordinary = !v.maximized.unwrap_or(false) && !v.fullscreen.unwrap_or(false);
            Ok(v.inner_rect
                .filter(|_| ordinary)
                .and_then(|r| grown(r.size())))
        });
        let Ok(grow) = grow else {
            return;
        };
        self.min_zoom = Some(zoom);
        ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(MIN_SIZE.into()));
        if let Some(size) = grow {
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
        }
    }

    /// Put the window back where it was (first frames only). Returns true
    /// while that is still to do; the window's place is not noted until
    /// then, or the default place would overwrite the remembered one.
    fn place_window(&mut self, ctx: &egui::Context) -> bool {
        let Some((x, y, maximise)) = self.place_pending else {
            return false;
        };
        if !winframe::place(TITLE, x, y) {
            // Not found yet: tried again next frame, but not forever.
            self.place_tries += 1;
            if self.place_tries >= PLACE_TRIES {
                self.place_pending = None;
                return false;
            }
            ctx.request_repaint();
            return true;
        }
        if maximise {
            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(true));
        }
        self.place_pending = None;
        // One more frame, so the move is seen before anything is noted.
        ctx.request_repaint();
        true
    }

    /// Note where the window is, for the next start. Returns (minimised,
    /// maximised).
    fn track_window(&mut self, ctx: &egui::Context) -> (bool, bool) {
        let placing = self.place_window(ctx);
        let zoom = ctx.zoom_factor();
        let pixels_per_point = ctx.pixels_per_point();
        ctx.input(|i| {
            let v = i.viewport();
            let minimised = v.minimized.unwrap_or(false);
            let maximised = v.maximized.unwrap_or(false);
            let fullscreen = v.fullscreen.unwrap_or(false);
            if minimised || placing {
                return (minimised, maximised);
            }
            self.settings.window.maximized = maximised;
            // Position and size are those of the ordinary window: kept from
            // before it was maximised or minimised.
            if !maximised
                && !fullscreen
                && let (Some(outer), Some(inner)) = (v.outer_rect, v.inner_rect)
            {
                self.settings.window.x = Some((outer.left() * pixels_per_point).round() as i32);
                self.settings.window.y = Some((outer.top() * pixels_per_point).round() as i32);
                self.settings.window.width = Some((inner.width() * zoom).round());
                self.settings.window.height = Some((inner.height() * zoom).round());
            }
            (minimised, maximised)
        })
    }

    /// Write the `[window]` table, leaving the file's other settings as
    /// they are on disk now.
    fn save_window(&self) {
        if self.unreadable_file {
            return;
        }
        let (mut settings, fallback) = config::load_checked(&config::path());
        if matches!(fallback, Some(config::Fallback::Defaults { .. })) {
            return;
        }
        let before = settings.clone();
        settings.window = self.settings.window.clone();
        if settings != before {
            // Nothing can be shown once the window is closing; a failure
            // only means the window opens at its default place next time.
            let _ = config::save(&settings);
        }
    }

    /// The session's status for the top bar.
    fn status(&self) -> Status {
        let plain = |rest: &str| Status {
            strong: None,
            rest: rest.to_owned(),
        };
        if self.first_run {
            return plain("Not started yet");
        }
        if self.not_elevated {
            return plain("Needs administrator rights");
        }
        if let Some(stopped) = lock(&self.shared.error).as_ref() {
            let rest = match stopped.cause {
                Some(StopCause::NoSteam) => "Steam could not be reached".into(),
                Some(StopCause::NotElevated) => "needs administrator rights".into(),
                Some(StopCause::RunFile) => "the run file could not be opened".into(),
                None => stopped.detail.clone(),
            };
            return Status {
                strong: Some("Stopped".into()),
                rest,
            };
        }
        let ended = self.shared.ended.load(Ordering::SeqCst);
        match lock(&self.shared.snapshot).as_ref() {
            None if ended => plain("Monitoring has stopped"),
            None => plain("Starting…"),
            Some(s) => match s.phase {
                Phase::WaitingForGame if s.steam_missing => plain("Steam is not running"),
                Phase::WaitingForGame => plain("Waiting for Dark Souls III"),
                Phase::GameExited => plain("The game has closed"),
                Phase::Running => running_status(s),
            },
        }
    }

    /// The footer's facts about your own connection, and a remark for its
    /// right side (temporary blocks still in force).
    fn footer_facts(&self) -> (Vec<shell::FootItem>, Option<String>) {
        footer_of(lock(&self.shared.snapshot).as_ref())
    }

    /// What the Session page says when there is nobody to list, and what
    /// it and the Connection page say when nothing is monitored.
    fn waiting(&self) -> session::Waiting {
        let say = |title: &str, text: &str| session::Waiting {
            title: title.to_owned(),
            text: text.to_owned(),
            trouble: false,
            detail: None,
            action: None,
        };
        let stopped = |title: &str, text: &str, detail: Option<String>| session::Waiting {
            trouble: true,
            detail,
            action: Some(("Reconnect", Action::Reconnect)),
            ..say(title, text)
        };
        let no_rights = || session::Waiting {
            trouble: true,
            action: Some(("Restart as administrator", Action::RestartElevated)),
            ..say(
                "ds3sm needs administrator rights",
                "Windows only lets an administrator time network packets. Players, Blocks and \
                 Settings work without.",
            )
        };
        if self.not_elevated {
            return no_rights();
        }
        if let Some(e) = lock(&self.shared.error).as_ref() {
            let detail = Some(e.detail.clone());
            return match e.cause {
                Some(StopCause::NoSteam) => stopped(
                    "Steam could not be reached",
                    "Start Steam and sign in, then reconnect.",
                    detail,
                ),
                Some(StopCause::NotElevated) => no_rights(),
                Some(StopCause::RunFile) => stopped(
                    "The run file could not be opened",
                    "ds3sm keeps each run in the runs folder beside it. Check that the folder \
                     can be written to, then reconnect.",
                    detail,
                ),
                None => stopped("Monitoring has stopped", "Something went wrong.", detail),
            };
        }
        let ended = self.shared.ended.load(Ordering::SeqCst);
        match lock(&self.shared.snapshot).as_ref() {
            Some(s) if s.phase == Phase::GameExited => say(
                "The game has closed",
                "Monitoring starts again when the game does",
            ),
            _ if ended => stopped("Monitoring has stopped", "", None),
            None => say("Starting…", "Getting ready to watch your connections"),
            Some(s) => match s.phase {
                Phase::WaitingForGame if s.steam_missing => say(
                    "Steam is not running",
                    "Start Steam and sign in. Monitoring starts when the game does.",
                ),
                Phase::WaitingForGame if self.game_closed => say(
                    "Waiting for Dark Souls III",
                    "The game has closed. Monitoring starts again when it does.",
                ),
                Phase::WaitingForGame | Phase::GameExited => say(
                    "Waiting for Dark Souls III",
                    "Monitoring starts when the game does",
                ),
                Phase::Running if searching(s) => say(
                    "Searching for an invasion",
                    "Players appear here as they connect",
                ),
                Phase::Running => say("No other players", "Players appear here as they connect"),
            },
        }
    }

    /// Whether nothing is monitored and the page should say why: no
    /// rights, or a run that ended with an error.
    fn halted(&self) -> bool {
        self.not_elevated
            || lock(&self.shared.error).is_some()
            || (self.shared.ended.load(Ordering::SeqCst)
                && lock(&self.shared.snapshot)
                    .as_ref()
                    .is_none_or(|s| s.phase != Phase::GameExited))
    }

    /// Work out what the Session page and its panel show this frame, and
    /// keep the window's own state in step with who is in the session.
    fn session_data(&mut self, ctx: &egui::Context) -> SessionData {
        let lead = self.settings.window.lead;
        let keep = self.settings.window.keep_expanded;
        let detail_key = self.detail.as_ref().map(|d| d.key);
        let mut data = SessionData {
            rows: Vec::new(),
            fades: HashMap::new(),
            gone: HashSet::new(),
            strips: Vec::new(),
            connection: Vec::new(),
            listed: HashSet::new(),
            avatars: HashMap::new(),
        };
        {
            let guard = lock(&self.shared.snapshot);
            let Some(s) = guard.as_ref().filter(|s| s.phase == Phase::Running) else {
                drop(guard);
                self.open.clear();
                // A note being typed when the session ends is kept.
                if let Some((id, text)) = self.detail.take().and_then(|d| d.typed_note())
                    && let Err(e) = self.people.set_note(id, &text)
                {
                    self.toast(
                        Tone::Warn,
                        format!("The note was not saved: {e}"),
                        Vec::new(),
                    );
                }
                self.textures.clear();
                self.row_fades.forget();
                return data;
            };
            // A row's character is worked out in full only while something
            // shows it: the row expanded (or still folding) or the panel.
            let open = &self.open;
            let full: Vec<u64> = rows::character_keys(s)
                .into_iter()
                .filter(|&key| {
                    keep || open.contains(&key)
                        || detail_key == Some(key)
                        || session::showing_expanded(ctx, key)
                })
                .collect();
            // Worked out again only for a new snapshot or another choice.
            let seq = self.shared.seq.load(Ordering::SeqCst);
            let kept = self
                .row_cache
                .as_ref()
                .is_some_and(|c| c.seq == seq && c.lead == lead && c.full == full);
            if !kept {
                let built = rows::build(s, lead, &|key| full.contains(&key));
                self.row_cache = Some(RowCache {
                    seq,
                    lead,
                    full,
                    built,
                });
            }
            data.rows = self
                .row_cache
                .as_ref()
                .map_or_else(Vec::new, |c| c.built.rows.clone());
            data.strips = rows::strips(s);
            if let Some(key) = detail_key {
                data.connection = rows::connection(s, SteamId(key));
            }
            // The avatars Steam has given since the last frame.
            for p in &s.peers {
                if let Some(image) = &p.avatar {
                    self.textures.entry(p.steam_id.0).or_insert_with(|| {
                        let size = [image.width as usize, image.height as usize];
                        let pixels = egui::ColorImage::from_rgba_unmultiplied(size, &image.rgba);
                        ctx.load_texture(
                            format!("avatar-{}", p.steam_id.0),
                            pixels,
                            egui::TextureOptions::LINEAR,
                        )
                    });
                }
            }
            self.textures
                .retain(|id, _| s.peers.iter().any(|p| p.steam_id.0 == *id));
        }
        data.avatars = self.textures.iter().map(|(k, t)| (*k, t.id())).collect();

        // Rows that are gone take their state with them.
        let present: HashSet<u64> = data.rows.iter().map(|r| r.key).collect();
        self.open.retain(|k| present.contains(k));
        if detail_key.is_some_and(|k| !present.contains(&k)) {
            // A note being typed for a player who just left is kept.
            if let Some((id, text)) = self.detail.take().and_then(|d| d.typed_note())
                && let Err(e) = self.people.set_note(id, &text)
            {
                self.toast(
                    Tone::Warn,
                    format!("The note was not saved: {e}"),
                    Vec::new(),
                );
            }
        }
        if keep {
            self.open.clone_from(&present);
        }
        self.fade_rows(ctx, &mut data);
        let detail_key = self.detail.as_ref().map(|d| d.key);
        for row in &data.rows {
            let Some(id) = row.steam_id else { continue };
            if self.people.listed(id) {
                data.listed.insert(row.key);
            }
            if self.open.contains(&row.key) || detail_key == Some(row.key) {
                self.people.ensure(id);
            }
        }
        data
    }

    /// Let rows that joined fade in and rows that left fade out (design
    /// brief, round 7), over `theme::MOTION_FAST_S`. A row that left is
    /// drawn once more, where it stood, from what it last showed. Nothing
    /// fades with motion off, or on the frame the page comes back into
    /// view (its rows were there all along): what it showed is forgotten
    /// on every frame the page is not drawn (`Fader::forget`).
    fn fade_rows(&mut self, ctx: &egui::Context, data: &mut SessionData) {
        let fading = self.row_fades.step(
            &mut data.rows,
            |r| r.key,
            theme::moves(ctx),
            Instant::now(),
            &mut data.fades,
            &mut data.gone,
        );
        if fading {
            ctx.request_repaint();
        }
    }

    /// "Read the game" is off for this run (`settings::reading`): nothing
    /// of the game is read and neither game action runs.
    #[cfg_attr(not(feature = "actions"), allow(dead_code))]
    fn reader_off(&self) -> bool {
        !settings::reading(&self.settings, &self.env)
    }

    /// Whether a monitor is at work on a session: it then carries out
    /// blocks (and puts their firewall rules in place) and follows
    /// temporary blocks. Otherwise the window writes to the history itself.
    fn monitored(&self) -> bool {
        !self.shared.ended.load(Ordering::SeqCst)
            && lock(&self.shared.snapshot)
                .as_ref()
                .is_some_and(|s| s.phase == Phase::Running)
    }

    /// Whether the running monitor has a session, live or connecting, with
    /// this player.
    fn in_session_with(&self, id: SteamId) -> bool {
        self.monitored()
            && lock(&self.shared.snapshot).as_ref().is_some_and(|s| {
                s.peers
                    .iter()
                    .any(|p| p.steam_id == id && p.state != crate::view::SessionState::Ended)
            })
    }

    /// How many temporary blocks are on Steam (the count on the Blocks
    /// tab): the monitor's and the history's, each account once.
    fn temporary_on_steam(&self) -> usize {
        use crate::tempblock::Stage;
        let mut ids: HashSet<SteamId> = self
            .people
            .lists()
            .temporary
            .iter()
            .filter(|(_, stage, _, _)| *stage != Stage::Requested)
            .map(|(id, _, _, _)| *id)
            .collect();
        if let Some(s) = lock(&self.shared.snapshot).as_ref() {
            for t in &s.temp_blocks {
                if t.state == Stage::Requested {
                    ids.remove(&t.who.steam_id);
                } else {
                    ids.insert(t.who.steam_id);
                }
            }
        }
        ids.len()
    }

    /// Work out what the Players or Blocks page and its panel show this
    /// frame. The history's lists are brought up to date first.
    fn list_data(&mut self, ctx: &egui::Context) -> ListData {
        self.people.load_lists();
        if self.tab == Tab::Players {
            // Worked out on a helper thread, which asks for a frame when
            // they are ready.
            let ctx = ctx.clone();
            self.people.load_suggestions(move || ctx.request_repaint());
        }
        let mut data = ListData {
            recent: None,
            blocked: HashSet::new(),
            block_rows: Arc::default(),
            block_version: 0,
            game: None,
            running: false,
            selected: None,
        };
        let lists = self.people.lists();
        data.blocked = lists.blocks.iter().map(|b| b.steam_id).collect();
        let mut live_name = None;
        // A panel opened on a player only the game lists has that
        // player's slot as its key, which is no Steam ID: nobody to show
        // here.
        let detail_id = self
            .detail
            .as_ref()
            .filter(|d| d.key > rows::SLOT_KEY_MAX)
            .map(|d| SteamId(d.key));
        {
            let guard = lock(&self.shared.snapshot);
            let running = guard.as_ref().filter(|s| s.phase == Phase::Running);
            data.running = running.is_some();
            data.recent = running.and_then(recent_ids);
            data.game = running.and_then(game_list);
            if self.tab == Tab::Blocks {
                let now_ns = people::now_ns();
                let key = BlockKey {
                    lists: self.people.lists_version(),
                    steam: running.map(|s| Arc::clone(&s.steam_blocks)),
                    game: running.and_then(|s| s.game_blocked.clone()),
                    temporary: running.map_or_else(Vec::new, |s| s.temp_blocks.clone()),
                    // Marks of a run that has ended are gone with it.
                    marks: running
                        .filter(|_| !self.shared.ended.load(Ordering::SeqCst))
                        .map_or_else(Vec::new, |s| s.blocked_me_run.clone()),
                    tick: now_ns.div_euclid(BLOCK_TIMES),
                };
                // Worked out again only when a list changed, or for the
                // times ("14 min ago").
                if !self.block_cache.as_ref().is_some_and(|(k, _)| k.same(&key)) {
                    let rows = blocks::rows(&blocks::Sources {
                        lists,
                        steam: key.steam.as_deref().map(Vec::as_slice),
                        game_blocked: key.game.as_deref(),
                        live_temporary: &key.temporary,
                        run_marks: &key.marks,
                        now_ns,
                    });
                    self.block_version += 1;
                    self.block_cache = Some((key, Arc::new(rows)));
                }
                if let Some((_, rows)) = &self.block_cache {
                    data.block_rows = Arc::clone(rows);
                    data.block_version = self.block_version;
                }
            }
            // A name for a selected player the history has none for.
            if let (Some(id), Some(s)) = (detail_id, running) {
                live_name = s
                    .steam_blocks
                    .iter()
                    .chain(s.temp_blocks.iter().map(|t| &t.who))
                    .find(|w| w.steam_id == id)
                    .and_then(|w| w.name.clone());
            }
        }
        if let Some(id) = detail_id {
            let known = lists.player(id);
            let name = known
                .and_then(|p| p.steam_name.clone())
                .or(live_name)
                .unwrap_or_else(|| id.to_string());
            let row = rows::known_row(
                id,
                name,
                known.and_then(|p| p.char_name.clone()),
                known
                    .filter(|p| p.times_met > 0)
                    .map(|p| (p.times_met, p.last_seen_ns)),
            );
            self.people.ensure(id);
            let listed = self.people.listed(id);
            data.selected = Some((row, listed));
        }
        data
    }

    /// The Details panel: beside the rows in a wide window, over their
    /// right side in a narrow one.
    fn details(
        &mut self,
        ui: &mut egui::Ui,
        row: &rows::RowView,
        connection: &[rows::Section],
        listed: bool,
        actions: &mut Vec<Action>,
    ) {
        let Some(state) = &mut self.detail else {
            return;
        };
        let view = detail::View {
            row,
            connection,
            person: row.steam_id.and_then(|id| self.people.get(id)),
            listed,
            no_history: self.people.unavailable(),
        };
        let space = ui.available_rect_before_wrap();
        let (width, capped) = panel_width(
            self.settings.window.panel_width,
            space.width(),
            ui.ctx().content_rect().width(),
        );
        // A drag stops where the cap would: the Ping column stays visible.
        let widest = if ui.ctx().content_rect().width() >= CAP_PANEL_FROM {
            (space.width() - ROWS_BESIDE_PANEL)
                .floor()
                .clamp(detail::WIDTH_MIN, detail::WIDTH_MAX)
        } else {
            detail::WIDTH_MAX
        };
        // Sliding shut: drawn, but what is pressed on it no longer counts.
        let shut = self.detail_shut;
        let mut closed = false;
        if space.width() - width >= ROWS_BESIDE_PANEL {
            let mut open = !shut;
            // Capped, it is drawn at the cap under a name of its own, so
            // the width the user chose is kept for a wider window.
            let panel = if capped {
                egui::Panel::right(PANEL_CAPPED)
                    .resizable(false)
                    .exact_size(width)
            } else {
                egui::Panel::right(PANEL)
                    .resizable(true)
                    .default_size(width)
                    .size_range(detail::WIDTH_MIN..=widest)
            };
            let shown = panel
                .drag_to_open(false)
                .show_separator_line(false)
                .frame(detail::frame())
                .show_collapsible(ui, &mut open, |ui| detail::show(ui, state, &view));
            match shown {
                Some(shown) if !shut => {
                    if open {
                        let width = shown.response.rect.width().round();
                        // Not while it slides: that is not its width; nor
                        // the cap, which is not the user's choice.
                        if width >= detail::WIDTH_MIN && !capped {
                            self.settings.window.panel_width = Some(width);
                        }
                    } else {
                        // Dragged shut by its edge.
                        actions.push(Action::CloseDetails);
                    }
                    actions.extend(shown.inner);
                }
                Some(_) => {}
                None => closed = true,
            }
        } else {
            let width = width.min(space.width() - theme::GAP_XL).max(200.0);
            let frame = detail::frame().shadow(theme::SHADOW);
            let margin = frame.total_margin().sum();
            // Over the rows it slides in from the window's right edge.
            let id = egui::Id::unique("details-over");
            let t = ui.ctx().animate_bool_with_time_and_easing(
                id.with("slide"),
                !shut,
                theme::MOTION_S,
                theme::ease,
            );
            closed = shut && t <= 0.0;
            let left = space.right() - width * t;
            let shown = egui::Area::new(id)
                .order(egui::Order::Middle)
                .fixed_pos(egui::pos2(left, space.top()))
                .constrain(false)
                // It slides; faded as well, the rows would show through it.
                .fade_in(false)
                .show(ui.ctx(), |ui| {
                    ui.set_clip_rect(space);
                    frame
                        .show(ui, |ui| {
                            ui.set_width(width - margin.x);
                            ui.set_height(space.height() - margin.y);
                            detail::show(ui, state, &view)
                        })
                        .inner
                });
            if !shut {
                actions.extend(shown.inner);
            }
        }
        if closed {
            self.detail = None;
            self.detail_shut = false;
        }
    }

    /// With no panel open, keep its place known to the toolkit as shut, so
    /// that the next one slides in from there (also the first one).
    fn details_closed(&self, ui: &mut egui::Ui) {
        let space = ui.available_rect_before_wrap();
        let (width, capped) = panel_width(
            self.settings.window.panel_width,
            space.width(),
            ui.ctx().content_rect().width(),
        );
        if space.width() - width >= ROWS_BESIDE_PANEL {
            let id = if capped { PANEL_CAPPED } else { PANEL };
            egui::Panel::right(id)
                .resizable(false)
                .frame(detail::frame())
                .show_collapsible(ui, &mut false, |_| ());
        } else {
            let id = egui::Id::unique("details-over").with("slide");
            ui.ctx()
                .animate_bool_with_time_and_easing(id, false, theme::MOTION_S, theme::ease);
        }
    }

    /// Close the Details panel: sliding with motion on, at once without.
    fn close_details(&mut self, ctx: &egui::Context) {
        if self.detail.is_some() && theme::moves(ctx) {
            self.detail_shut = true;
        } else {
            self.detail = None;
            self.detail_shut = false;
        }
    }

    /// Put up a toast with text and actions (`toasts.rs` keeps it, queues
    /// it when two are up and lets it go).
    fn toast(&mut self, tone: Tone, text: String, actions: Vec<(&'static str, Action)>) {
        let mut toast = toasts::Toast::new(tone, text);
        for (label, action) in actions {
            toast = toast.with(label, Some(action));
        }
        self.toasts.push(toast, Instant::now());
    }

    /// Put up a toast for each alert that appeared since the last frame's
    /// snapshot, as the `[window.toasts]` switches allow.
    fn tell_alerts(&mut self) {
        let news = {
            let snapshot = lock(&self.shared.snapshot);
            self.seen
                .news(snapshot.as_ref(), &self.settings.window.toasts)
        };
        let now = Instant::now();
        for toast in news {
            self.toasts.push(toast, now);
        }
    }

    /// Carry out what the user asked for.
    fn apply(&mut self, ctx: &egui::Context, action: Action) {
        #[cfg(feature = "actions")]
        if self.apply_action(ctx, &action) {
            return;
        }
        // Blocks are kept in the player history: without it there is
        // nowhere to put one.
        let blocks_off = |app: &mut App| match app.people.unavailable() {
            Some(why) => {
                let text =
                    format!("Blocking needs the player history, which is not available: {why}");
                app.toast(Tone::Warn, text, Vec::new());
                true
            }
            None => false,
        };
        match action {
            Action::Toggle(key) => {
                if !self.settings.window.keep_expanded && !self.open.remove(&key) {
                    self.open.insert(key);
                }
            }
            Action::Details(key, tab, focus) => match &mut self.detail {
                Some(state) if state.key == key => {
                    if tab.is_some() {
                        state.tab = tab;
                    }
                    state.focus = focus;
                    self.detail_shut = false;
                }
                _ => {
                    self.detail = Some(detail::State::new(key, tab, focus));
                    self.detail_shut = false;
                }
            },
            Action::CloseDetails => self.close_details(ctx),
            Action::ShowAccount(id) => {
                // The Blocks page keeps its panel; any other goes to Players.
                if self.tab != Tab::Blocks {
                    self.tab = Tab::Players;
                }
                self.detail = Some(detail::State::new(id.0, Some(detail::Tab::History), None));
                self.detail_shut = false;
            }
            Action::OpenProfile(id) => {
                if let Err(e) = crate::win::open_steam_profile(id.0) {
                    self.toast(Tone::Warn, format!("{e:#}"), Vec::new());
                }
            }
            Action::CopyId(id) => {
                let (tone, text) = copied(&id.to_string(), "Steam ID copied");
                self.toast(tone, text, Vec::new());
            }
            Action::Block(id, name) => {
                if block_repeat(self.last_block, id, Instant::now()) || blocks_off(self) {
                    return;
                }
                self.last_block = Some((id, Instant::now()));
                if self.monitored() {
                    let _ = self.commands.send(Command::Block(id));
                    self.people.set_listed(id, true);
                } else if let Err(e) = self.people.block_now(id) {
                    self.toast(Tone::Warn, format!("Not blocked: {e}"), Vec::new());
                    return;
                }
                // A block of a connected player waits for the session's end
                // (`monitor/block_wait.rs`): this toast is the only word on it.
                let waits = self.in_session_with(id);
                let text = if waits {
                    format!(
                        "Blocked {name}. The block applies once this session with them has ended."
                    )
                } else {
                    format!("Blocked {name}")
                };
                self.toast(
                    Tone::Neutral,
                    text,
                    vec![
                        ("Undo", Action::Unblock(id, name)),
                        (
                            "Add note",
                            Action::Details(
                                id.0,
                                Some(detail::Tab::History),
                                Some(detail::Focus::Note),
                            ),
                        ),
                    ],
                );
            }
            Action::Unblock(id, name) => {
                if block_repeat(self.last_block, id, Instant::now()) || blocks_off(self) {
                    return;
                }
                self.last_block = Some((id, Instant::now()));
                if self.monitored() {
                    let _ = self.commands.send(Command::Unblock(id));
                    self.people.set_listed(id, false);
                } else if let Err(e) = self.people.unblock_now(id) {
                    self.toast(Tone::Warn, format!("Not unblocked: {e}"), Vec::new());
                    return;
                }
                self.toast(
                    Tone::Neutral,
                    format!("Unblocked {name}"),
                    vec![("Undo", Action::Block(id, name))],
                );
            }
            Action::TempBlock(id, name) => {
                if blocks_off(self) {
                    return;
                }
                if !self.monitored() {
                    // ds3sm follows a temporary block through Steam's own
                    // list, which the monitor reads while the game runs.
                    self.toast(
                        Tone::Neutral,
                        "A temporary block needs the game running: ds3sm follows it from there."
                            .into(),
                        Vec::new(),
                    );
                    return;
                }
                // The monitor opens the profile only when Steam's list does
                // not have the player yet (`monitor/temp_block.rs`).
                let opens = lock(&self.shared.snapshot).as_ref().is_none_or(|s| {
                    use crate::tempblock::Stage;
                    !s.steam_blocks.iter().any(|w| w.steam_id == id)
                        && s.temp_blocks
                            .iter()
                            .find(|t| t.who.steam_id == id)
                            .is_none_or(|t| t.state == Stage::Requested)
                });
                let _ = self.commands.send(Command::TempBlock(id));
                self.toast(Tone::Neutral, temp_block_words(&name, opens), Vec::new());
            }
            Action::SaveNote(id, text) => {
                if let Err(e) = self.people.set_note(id, &text) {
                    self.toast(
                        Tone::Warn,
                        format!("The note was not saved: {e}"),
                        Vec::new(),
                    );
                }
            }
            Action::AddTag(id, tag) => {
                if let Err(e) = self.people.add_tag(id, &tag) {
                    self.toast(
                        Tone::Warn,
                        format!("The tag was not added: {e}"),
                        Vec::new(),
                    );
                }
            }
            Action::RemoveTag(id, tag) => {
                if let Err(e) = self.people.remove_tag(id, &tag) {
                    self.toast(
                        Tone::Warn,
                        format!("The tag was not removed: {e}"),
                        Vec::new(),
                    );
                }
            }
            Action::Link(a, b, names) => {
                let said = match self.people.link(a, b) {
                    Ok(()) => (Tone::Neutral, format!("Linked {names} as one person")),
                    Err(e) => (Tone::Warn, format!("Not linked: {e}")),
                };
                self.toast(said.0, said.1, Vec::new());
            }
            Action::DismissLink(a, b) => {
                if let Err(e) = self.people.dismiss(a, b) {
                    self.toast(Tone::Warn, format!("Not saved: {e}"), Vec::new());
                }
            }
            Action::Unlink(id, name) => {
                let said = match self.people.unlink(id) {
                    Ok(()) => (Tone::Neutral, format!("Unlinked {name}")),
                    Err(e) => (Tone::Warn, format!("Not unlinked: {e}")),
                };
                self.toast(said.0, said.1, Vec::new());
            }
            Action::KeepTemporary(id, name) => {
                let said = match self.people.keep_temporary(id) {
                    Ok(()) => (
                        Tone::Neutral,
                        format!("{name} stays blocked on Steam. ds3sm no longer reminds you."),
                    ),
                    Err(e) => (Tone::Warn, format!("Not changed: {e}")),
                };
                self.toast(said.0, said.1, Vec::new());
            }
            Action::RemoveAddress(hash) => {
                let said = match self.people.remove_address(hash) {
                    Ok(()) => (Tone::Neutral, "Address block removed".to_owned()),
                    Err(e) => (Tone::Warn, format!("Not removed: {e}")),
                };
                self.toast(said.0, said.1, Vec::new());
            }
            Action::ForgetBlockedMe(id, name) => {
                let said = match self.people.forget_blocked_me(id) {
                    Ok(()) => (Tone::Neutral, format!("Forgot the mark on {name}")),
                    Err(e) => (Tone::Warn, format!("Not forgotten: {e}")),
                };
                self.toast(said.0, said.1, Vec::new());
            }
            Action::ClearBlockedMe => {
                if self.monitored() {
                    // The monitor holds the marks of this run: it clears
                    // them and the kept ones.
                    let _ = self.commands.send(Command::ClearBlockedMe);
                    self.toast(Tone::Neutral, "Marks cleared".into(), Vec::new());
                    return;
                }
                let said = match self.people.clear_blocked_me() {
                    Ok(1) => (Tone::Neutral, "Forgot 1 player".to_owned()),
                    Ok(n) => (Tone::Neutral, format!("Forgot {n} players")),
                    Err(e) => (Tone::Warn, format!("Not cleared: {e}")),
                };
                self.toast(said.0, said.1, Vec::new());
            }
            Action::ThoroughCheck => {
                if self.commands.send(Command::ThoroughCheck).is_ok() {
                    self.check_asked = Some(Instant::now());
                    ctx.request_repaint_after(CHECK_ASKED);
                }
            }
            Action::ShowConnection => self.tab = Tab::Connection,
            Action::ShowPlayer(key) => {
                self.tab = Tab::Session;
                self.detail = Some(detail::State::new(key, None, None));
                self.detail_shut = false;
            }
            Action::Reconnect => self.reconnect(ctx),
            Action::RestartElevated => {
                if let Err(why) = winframe::restart_elevated() {
                    self.toast(Tone::Warn, why, Vec::new());
                } else {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
            Action::ShowData => {
                self.tab = Tab::Settings;
                self.prefs.category = settings::Category::Data;
            }
            Action::OpenDataFolder => self.act(ctx, settings::Act::OpenDataFolder),
            Action::OpenReports => {
                if let Err(e) = report::open_folder(&self.data_dir) {
                    self.toast(Tone::Warn, format!("{e:#}"), Vec::new());
                }
            }
            Action::OpenBlockedPage => {
                if let Err(e) = crate::win::open_steam_blocked_page() {
                    self.toast(Tone::Warn, format!("{e:#}"), Vec::new());
                }
            }
            // Carried out above (`actions.rs`).
            #[cfg(feature = "actions")]
            Action::Leave | Action::RefreshBlocks | Action::SetSwitches(_) => {}
        }
    }

    /// Keep the hotkeys' thread told what to read (`hotkeys.rs`), and carry
    /// out the keys pressed and set since the last call. Runs before every
    /// frame and, while the window is minimised, whenever a key fires.
    fn hotkeys_frame(&mut self, ctx: &egui::Context) {
        // Setting a key ends when its page is left or the window loses the
        // keyboard.
        let on_page =
            self.tab == Tab::Settings && self.prefs.category == settings::Category::Hotkeys;
        let focused = ctx.input(|i| i.focused);
        if self.prefs.capture.is_some() && (!on_page || !focused) {
            self.prefs.capture = None;
        }
        let capture = self.capture.follow(self.prefs.capture);
        let h = &self.settings.window.hotkeys;
        let on = h.enabled && h.chosen;
        let plan = hotkeys::Plan {
            keys: if on {
                self.bindings.of(&h.keys).to_vec()
            } else {
                Vec::new()
            },
            everywhere: h.everywhere,
            // Nothing fires while a field of this window is typed in (a
            // bare key would act instead of typing).
            quiet: focused && ctx.text_edit_focused(),
            capture,
        };
        let needed = !plan.keys.is_empty() || capture.is_some();
        if self.hotkeys.is_none() && needed {
            self.hotkeys = hotkeys::Hotkeys::start(ctx.clone());
        }
        let Some(keys) = &mut self.hotkeys else {
            self.env.hotkeys_failed = needed;
            return;
        };
        keys.plan(plan);
        self.env.hotkeys_failed = keys.failed();
        for event in keys.events() {
            match event {
                hotkeys::Event::Fired(f) => self.hotkey(ctx, f),
                hotkeys::Event::Captured(id, got) => {
                    if let Some(f) = self.capture.function(id) {
                        self.set_captured(ctx, f, got);
                    }
                }
            }
        }
    }

    /// Carry out a hotkey: what the same click does. A key that changes
    /// only what this window shows says nothing; one that could not act on
    /// the game or the connection says why in a toast.
    fn hotkey(&mut self, ctx: &egui::Context, f: hotkeys::Function) {
        use hotkeys::Function as F;
        match f {
            #[cfg(feature = "actions")]
            F::Leave => self.hotkey_leave(ctx),
            #[cfg(feature = "actions")]
            F::RefreshBlocks => self.hotkey_refresh(ctx),
            F::Expand(n) => {
                if let Some(key) = self.session_key(n) {
                    self.tab = Tab::Session;
                    self.apply(ctx, Action::Toggle(key));
                }
            }
            F::Details(n) => {
                if let Some(key) = self.session_key(n) {
                    self.tab = Tab::Session;
                    let open =
                        !self.detail_shut && self.detail.as_ref().is_some_and(|d| d.key == key);
                    if open {
                        self.close_details(ctx);
                    } else {
                        self.apply(ctx, Action::Details(key, None, None));
                    }
                }
            }
            F::ThoroughCheck => match self.check_off() {
                Some(why) => {
                    let text = format!("Thorough check not started. {why}");
                    self.toast(Tone::Neutral, text, Vec::new());
                }
                None => self.apply(ctx, Action::ThoroughCheck),
            },
            F::ShowHide => winframe::show_or_hide(TITLE),
            F::Overlay => {
                let snap = lock(&self.shared.snapshot).clone();
                let hidden = self.overlay.toggle_hidden(snap.as_ref());
                if hidden.is_none() {
                    let text =
                        "The overlay is switched off. Settings \u{203a} Overlay turns it on.";
                    self.toast(Tone::Neutral, text.to_owned(), Vec::new());
                }
            }
            F::ClosePanel => {
                self.close_details(ctx);
                if !self.settings.window.keep_expanded {
                    self.open.clear();
                }
            }
        }
        ctx.request_repaint();
    }

    /// The key of the Session page's `n`th row (from 1), in the order the
    /// page shows them; `None` when there is no such row.
    fn session_key(&self, n: u8) -> Option<u64> {
        if self.first_run {
            return None;
        }
        let snapshot = lock(&self.shared.snapshot);
        let s = snapshot.as_ref().filter(|s| s.phase == Phase::Running)?;
        let rows = rows::rows(s, self.settings.window.lead, &|_| false);
        let at = usize::from(n).checked_sub(1)?;
        rows.get(at).map(|r| r.key)
    }

    /// Why the thorough check can't be started now, as its button on the
    /// Connection page can't (`None`: it can).
    fn check_off(&self) -> Option<&'static str> {
        let running = !self.first_run
            && !self.halted()
            && !self.shared.ended.load(Ordering::SeqCst)
            && lock(&self.shared.snapshot)
                .as_ref()
                .is_some_and(|s| s.phase == Phase::Running);
        if !running {
            Some("Available while Dark Souls III is running.")
        } else if lock(&self.shared.own).running_since().is_some() {
            Some("A check is running already.")
        } else if self.check_asked.is_some_and(|t| t.elapsed() < CHECK_ASKED) {
            Some("It was asked for just now.")
        } else {
            None
        }
    }

    /// A key button's capture ended (Settings, Hotkeys): set the key of `f`
    /// as the hotkeys' thread read it.
    fn set_captured(&mut self, ctx: &egui::Context, f: hotkeys::Function, got: hotkeys::Captured) {
        self.prefs.capture = None;
        let chord = match got {
            hotkeys::Captured::Cancel => return,
            hotkeys::Captured::Clear => None,
            hotkeys::Captured::Key(chord) => Some(chord),
        };
        let before = self.settings.clone();
        let lost = hotkeys::set_key(&mut self.settings.window.hotkeys, f, chord);
        if let Some(chord) = chord {
            for other in lost {
                let text = format!(
                    "{chord} was the key of {}, which now has none.",
                    other.label()
                );
                self.toast(Tone::Neutral, text, Vec::new());
            }
        }
        if self.settings != before {
            self.settings_changed(ctx, &before);
        }
        ctx.request_repaint();
    }

    /// Tell the waker what this frame drew (`shown.rs`): whether it is the
    /// state its digest knows, the Session page with no panel, no row
    /// expanded and no menu open (and the rows' mode, which it checks).
    fn publish_view(&self, ctx: &egui::Context) {
        let view = shown::View {
            precise: self.tab == Tab::Session
                && !self.first_run
                && self.detail.is_none()
                && self.open.is_empty()
                && !egui::Popup::is_any_open(ctx),
            mode: self.settings.window.rows,
            lead: self.settings.window.lead,
        };
        let mut shared = lock(&self.shared.view);
        if *shared != view {
            *shared = view;
        }
    }

    /// The Connection page.
    fn connection_page(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        let now_ns = people::now_ns();
        let error = lock(&self.shared.error).as_ref().map(|e| e.detail.clone());
        let ended = self.shared.ended.load(Ordering::SeqCst);
        let snapshot = lock(&self.shared.snapshot);
        let history = lock(&self.shared.own);
        use connection::Watch;
        let watch = match (&error, snapshot.as_ref()) {
            (Some(e), _) => Watch::Stopped(e),
            (None, None) if ended => Watch::Stopped(""),
            (None, None) => Watch::Starting,
            (None, Some(s)) => match s.phase {
                Phase::WaitingForGame if s.steam_missing => Watch::NoSteam,
                Phase::WaitingForGame => Watch::WaitingForGame,
                Phase::GameExited => Watch::GameClosed,
                Phase::Running if ended => Watch::Stopped(""),
                Phase::Running => Watch::Running(&s.own),
            },
        };
        let running = snapshot.as_ref().filter(|s| s.phase == Phase::Running);
        // The monitor has answered, or was given time enough to.
        if history.running_since().is_some()
            || self.check_asked.is_some_and(|t| t.elapsed() >= CHECK_ASKED)
        {
            self.check_asked = None;
        }
        let page = connection::Page {
            watch,
            history: &history,
            now_ns,
            relay_header: running.map_or("", |s| s.relay_header),
            unclaimed: running.map_or(&[], |s| s.unattributed_relay.as_slice()),
            other: running.map_or(&[], |s| s.other_endpoints.as_slice()),
            asked: self.check_asked.is_some(),
            joined: running.filter(|_| !ended).and_then(joined_line),
        };
        actions.extend(connection::show(ui, &mut self.connection, &page));
    }

    /// Say that a thorough check has finished, once, unless its page is
    /// the one being looked at.
    fn tell_check(&mut self) {
        let done = lock(&self.shared.own)
            .checked()
            .map(|c| (c.at_ns, connection::check_words(&c.verdict)));
        let Some((at_ns, (trouble, short, _))) = done else {
            return;
        };
        if self.check_told == Some(at_ns) {
            return;
        }
        self.check_told = Some(at_ns);
        if self.tab != Tab::Connection && self.settings.window.toasts.check {
            let tone = if trouble { Tone::Warn } else { Tone::Neutral };
            self.toast(
                tone,
                format!("Thorough check finished: {short}."),
                vec![("Show", Action::ShowConnection)],
            );
        }
    }

    /// Say, once for each player, that the game holds attributes for them
    /// that can't be real (the stat check, `statcheck`).
    fn tell_stats(&mut self) {
        // Once per snapshot, from the Session rows' pass when it was made.
        let found = {
            let guard = lock(&self.shared.snapshot);
            let seq = self.shared.seq.load(Ordering::SeqCst);
            if seq == self.stats_seq {
                return;
            }
            self.stats_seq = seq;
            match (guard.as_ref(), &self.row_cache) {
                (None, _) => return,
                (Some(_), Some(c)) if c.seq == seq => c.built.invalid.clone(),
                (Some(s), _) => rows::invalid_stats(s),
            }
        };
        for (key, who, why) in found {
            if self.stat_told.insert(key) {
                self.toast(
                    Tone::Warn,
                    format!("{who} has invalid stats. {why}"),
                    vec![(
                        "Show",
                        Action::Details(key, Some(detail::Tab::Character), None),
                    )],
                );
            }
        }
    }

    /// Forget what the window keeps for a game-only row (keyed by the
    /// game's slot) once someone else is in that slot: whether its row was
    /// expanded, its panel, and that its stats were told.
    fn follow_slots(&mut self) {
        let now = {
            let guard = lock(&self.shared.snapshot);
            let seq = self.shared.seq.load(Ordering::SeqCst);
            if seq == self.occupants_seq {
                return;
            }
            self.occupants_seq = seq;
            match guard.as_ref() {
                Some(s) => rows::occupants(s),
                None => return,
            }
        };
        for slot in rows::new_occupants(&mut self.occupants, &now) {
            self.open.remove(&slot);
            self.stat_told.remove(&slot);
            if self.detail.as_ref().is_some_and(|d| d.key == slot) {
                self.detail = None;
            }
        }
    }

    /// The Session page.
    fn session(&mut self, ui: &mut egui::Ui, data: &SessionData, actions: &mut Vec<Action>) {
        let waiting = self.waiting();
        let now = self.started.elapsed().as_secs_f64();
        let history = lock(&self.shared.history);
        actions.extend(session::show(
            ui,
            &session::Page {
                strips: &data.strips,
                rows: &data.rows,
                fades: &data.fades,
                gone: &data.gone,
                mode: self.settings.window.rows,
                history: &history,
                now,
                waiting,
                open: &self.open,
                selected: self.detail.as_ref().map(|d| d.key),
                listed: &data.listed,
                avatars: &data.avatars,
                people: &self.people,
            },
        ));
    }

    fn page(
        &mut self,
        ui: &mut egui::Ui,
        data: Option<&SessionData>,
        lists: Option<&ListData>,
        actions: &mut Vec<Action>,
    ) {
        let selected = self.detail.as_ref().map(|d| SteamId(d.key));
        match self.tab {
            // Nothing is monitored yet: the two pages that would show it
            // show the card instead.
            Tab::Session | Tab::Connection if self.first_run => {
                let ctx = ui.ctx().clone();
                let before = self.settings.clone();
                let shown = firstrun::show(ui, &mut self.settings, self.env.database);
                self.fit_first_run(&ctx, shown.short_by);
                if self.settings != before {
                    self.settings_changed(&ctx, &before);
                }
                if shown.start {
                    self.first_start(&ctx);
                }
            }
            Tab::Session => {
                if let Some(data) = data {
                    self.session(ui, data, actions);
                }
            }
            Tab::Players => {
                let Some(data) = lists else { return };
                let page = players::Page {
                    players: &self.people.lists().players,
                    version: self.people.lists_version(),
                    suggestions: self.people.suggestions(),
                    recent: data.recent.as_ref(),
                    blocked: &data.blocked,
                    selected,
                    no_history: self.people.unavailable(),
                };
                actions.extend(players::show(ui, &mut self.players, &page));
            }
            Tab::Blocks => {
                let Some(data) = lists else { return };
                let page = blocks::Page {
                    rows: &data.block_rows,
                    version: data.block_version,
                    game: data.game,
                    steam_read: data.running,
                    monitored: data.running,
                    selected,
                    no_history: self.people.unavailable(),
                };
                actions.extend(blocks::show(ui, &mut self.blocks, &page));
            }
            // Nothing is monitored: say why, as the Session page does.
            Tab::Connection if self.halted() => {
                actions.extend(session::waiting(ui, &self.waiting()));
            }
            Tab::Connection => self.connection_page(ui, actions),
            // The actions' rows are the window's own (`actions.rs`). They
            // open in every state: the switches are the file's when nothing
            // is monitored.
            #[cfg(feature = "actions")]
            Tab::Settings if self.prefs.category == settings::Category::Actions => {
                let rows = settings::categories(ui, &mut self.prefs);
                let mut body = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(rows)
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                );
                self.actions_page(&mut body, actions);
            }
            Tab::Settings => {
                let ctx = ui.ctx().clone();
                let before = self.settings.clone();
                let acts = settings::show(ui, &mut self.prefs, &mut self.settings, &self.env);
                if self.settings != before {
                    self.settings_changed(&ctx, &before);
                }
                for act in acts {
                    self.act(&ctx, act);
                }
            }
        }
    }
}

/// Whether to draw every snapshot, as before `shown.rs`: never in this build.
fn repaint_always() -> bool {
    false
}

/// Start the waker thread: it takes each snapshot from `latest`, notes it
/// in the ping and own-connection histories, keeps it for the window and
/// asks for a frame when the window would show something new
/// (`shown::Pacer`; every snapshot with `always`), never while the window
/// is minimised. It ends with `stop`, or (`until_ended`) when the run
/// ends.
// Each argument is one thing the thread owns; a struct would only rename them.
#[allow(clippy::too_many_arguments)]
fn spawn_waker(
    ctx: egui::Context,
    shared: Arc<Shared>,
    latest: Latest,
    stop: Arc<AtomicBool>,
    started: Instant,
    until_ended: bool,
    always: bool,
    overlay: Arc<overlay::Driver>,
) -> Option<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("gui-waker".into())
        .spawn(move || {
            let mut pacer = shown::Pacer::default();
            while !stop.load(Ordering::SeqCst)
                && !(until_ended && shared.ended.load(Ordering::SeqCst))
            {
                let Some(snap) = latest.wait(WAKE_CHECK) else {
                    continue;
                };
                lock(&shared.history).note(&snap, started.elapsed().as_secs_f64());
                let check_at = {
                    let mut own = lock(&shared.own);
                    own.note(&snap, people::now_ns());
                    own.checked().map(|c| c.at_ns)
                };
                let minimised = shared.minimised.load(Ordering::Relaxed);
                // Worked out before the snapshot is put in place, outside
                // its lock; not at all while minimised or to be drawn anyway.
                let digest = if minimised || always {
                    None
                } else {
                    let view = *lock(&shared.view);
                    shown::digest(&snap, check_at, view)
                };
                // The overlay has its own rule for what is news
                // (`overlay::Driver`); off, this is one lock.
                overlay.note(Some(&snap));
                shared.put(Some(snap));
                if pacer.wants(minimised, digest, Instant::now()) {
                    ctx.request_repaint();
                }
            }
            // The run ended: its last snapshot (it says why) is kept, and
            // the window is woken even when minimised, to follow it.
            if let Some(snap) = latest.take() {
                shared.put(Some(snap));
            }
            // Nothing is monitored any more: nothing over the game.
            overlay.note(None);
            ctx.request_repaint();
        })
        .ok()
}

/// The top bar's status while a session is monitored: searching, or the
/// role and the player count.
fn running_status(s: &Snapshot) -> Status {
    if s.peers.is_empty() && searching(s) {
        return Status {
            strong: Some("Searching".into()),
            rest: "for an invasion".into(),
        };
    }
    let players = match s.peers.len() {
        0 => "No session".to_owned(),
        1 => "1 player".to_owned(),
        n => format!("{n} players"),
    };
    Status {
        strong: role_shown(role_word(s), s.peers.len()),
        rest: players,
    }
}

/// The footer's facts about your own connection and the remark for its
/// right side (temporary blocks still in force), from the newest snapshot.
fn footer_of(snapshot: Option<&Snapshot>) -> (Vec<shell::FootItem>, Option<String>) {
    match snapshot {
        Some(s) if s.phase == Phase::Running => {
            let blocks = match s.temp_blocks.len() {
                0 => None,
                1 => Some("1 temporary block".to_owned()),
                n => Some(format!("{n} temporary blocks")),
            };
            (rows::foot_items(&s.own), blocks)
        }
        _ => (Vec::new(), None),
    }
}

/// The top bar's word for the host's part.
const HOST: &str = "Host";

/// The top bar's word for the part, with `players` in the session: alone
/// in your own world, "Host" says nothing and is left out.
fn role_shown(role: Option<String>, players: usize) -> Option<String> {
    role.filter(|r| players > 0 || r != HOST)
}

/// The word for this player's part in the session, when the game tells.
#[cfg(feature = "game")]
fn role_word(s: &Snapshot) -> Option<String> {
    use crate::game::SessionRole;
    match s.session_role? {
        SessionRole::Host | SessionRole::Creating => Some(HOST.into()),
        SessionRole::Client | SessionRole::Joining => Some("In another world".into()),
        SessionRole::Leaving => Some("Leaving".into()),
        SessionRole::None | SessionRole::Failed(_) | SessionRole::Unknown(_) => None,
    }
}

#[cfg(not(feature = "game"))]
fn role_word(_: &Snapshot) -> Option<String> {
    None
}

/// How this player joined the world they are in, as the Connection page
/// says it (`game` feature; `None`: their own world, or not known).
#[cfg(feature = "game")]
fn joined_line(s: &Snapshot) -> Option<&'static str> {
    use crate::game::JoinMethod;
    Some(match s.join_method? {
        JoinMethod::None => return None,
        JoinMethod::WhiteSign => "You joined this world through a white sign.",
        JoinMethod::RedSign => "You joined this world through a red sign.",
        JoinMethod::RedEyeOrb => "You joined this world through a red eye orb.",
        JoinMethod::Covenant => "You joined this world through a covenant.",
        JoinMethod::Arena => "You joined this world through the arena.",
    })
}

#[cfg(not(feature = "game"))]
fn joined_line(_: &Snapshot) -> Option<&'static str> {
    None
}

/// Whether the game is looking for a world to invade (`game` feature).
#[cfg(feature = "game")]
fn searching(s: &Snapshot) -> bool {
    s.searching_invasion == Some(true)
}

#[cfg(not(feature = "game"))]
fn searching(_: &Snapshot) -> bool {
    false
}

/// The accounts in the game's Recently Played With list, when the game
/// gives one (`game` feature).
#[cfg(feature = "game")]
fn recent_ids(s: &Snapshot) -> Option<HashSet<SteamId>> {
    let ids: HashSet<SteamId> = s.recent.iter().filter_map(|r| r.steam_id).collect();
    (!ids.is_empty()).then_some(ids)
}

#[cfg(not(feature = "game"))]
fn recent_ids(_: &Snapshot) -> Option<HashSet<SteamId>> {
    None
}

/// How many accounts the game's own block list holds and the seconds
/// until it is read again, when the game's list is read (`game` feature).
#[cfg(feature = "game")]
fn game_list(s: &Snapshot) -> Option<(usize, Option<f32>)> {
    s.game_block_count.map(|n| (n, s.game_block_refresh_s))
}

#[cfg(not(feature = "game"))]
fn game_list(_: &Snapshot) -> Option<(usize, Option<f32>)> {
    None
}

/// The folder itself for the empty path (the working folder).
fn or_here(folder: &Path) -> &Path {
    if folder.as_os_str().is_empty() {
        Path::new(".")
    } else {
        folder
    }
}

/// What the Settings page shows beside the settings before the data folder
/// has been looked at ([`App::refresh_env`] does that).
fn blank_env(data_dir: &Path) -> settings::Env {
    let full = std::path::absolute(or_here(data_dir)).unwrap_or_else(|_| data_dir.to_path_buf());
    settings::Env {
        data_dir: full.display().to_string(),
        settings_file: config::path().display().to_string(),
        database: data::Database::None,
        database_started: None,
        database_waiting: false,
        adding: false,
        purge_here: false,
        purge: (0, 0),
        windows_animations: true,
        started: None,
        hotkeys_failed: false,
    }
}

/// The mark beside the app's name: what kind of build this is, when it is
/// not the ordinary one.
fn build_mark() -> Option<&'static str> {
    if cfg!(feature = "actions") {
        None
    } else if cfg!(feature = "game") {
        Some("read-only")
    } else {
        Some("network only")
    }
}

impl eframe::App for App {
    /// Before every frame, and also while the window is minimised whenever
    /// something asks for a frame (a hotkey firing does): the hotkeys.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.hotkeys_frame(ctx);
        // A minimised window gets no `ui` call: what must go on without
        // one is done here. The waker reads the flag, and a run that ended
        // because the game closed is followed by the next one.
        let minimised = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        self.shared.minimised.store(minimised, Ordering::Relaxed);
        if minimised {
            self.row_fades.forget();
        }
        if self.minimise_pending && self.place_pending.is_none() {
            self.minimise_pending = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
        }
        self.follow_monitor(ctx);
        // The overlay shows its preview players while its settings are on
        // screen (and there is nobody to list).
        let preview = !minimised
            && self.tab == Tab::Settings
            && self.prefs.category == settings::Category::Overlay;
        if preview != self.overlay_previewed {
            self.overlay_previewed = preview;
            let snap = lock(&self.shared.snapshot).clone();
            self.overlay.preview(preview, snap.as_ref());
            if !preview {
                // The page's own preview is drawn again when it is next on
                // screen; until then its renderer is not kept.
                self.prefs.overlay.forget_preview();
            }
        }
    }

    /// While a key button waits for keys, the keyboard's events are the
    /// capture's alone: none reaches the page (Escape closes no panel, Tab
    /// moves no focus); nor does a click that is part of the keys.
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        let holding = self.hotkeys.as_ref().is_some_and(|k| k.holding());
        self.capture
            .filter(raw_input, self.prefs.capture.is_some(), holding);
        paste_in(raw_input);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.keep_size(&ctx);
        let (minimised, maximised) = self.track_window(&ctx);
        self.shared.minimised.store(minimised, Ordering::Relaxed);
        #[cfg(feature = "game")]
        gameicons::configure(self.settings.window.game_icons);
        self.poll_picking();
        self.poll_report();
        // Taken before anything is drawn: a menu that Escape closes in this
        // frame still counts as open for the panel's own Escape below.
        let popup_open = egui::Popup::is_any_open(&ctx);
        // From here on the monitor has read the settings it only reads at
        // its start: the Settings page compares with these.
        let run = lock(&self.shared.snapshot)
            .as_ref()
            .filter(|s| s.phase == Phase::Running)
            .map(|s| (s.started, s.history_off.clone()));
        if let Some((started, history_off)) = run {
            if self.env.started.is_none() {
                self.env.started = Some(started_settings(&self.settings, started));
            }
            // The window's own history may be fine while the monitor's is
            // not: the blocks kept there are then not enforced.
            if let Some(why) = history_off.filter(|_| !self.history_told) {
                self.history_told = true;
                let text = format!(
                    "Local blocks, notes and meetings are off in this run: {why}. Blocks on \
                     Steam are still enforced."
                );
                let toast = toasts::Toast::new(Tone::Warn, text).sticky();
                self.toasts.push(toast, Instant::now());
            }
        }

        let custom = !self.settings.window.native_title_bar;
        if self.icon_pending {
            self.icon_pending = !winframe::exe_icon(TITLE);
        }
        if self.tint_pending {
            let [r, g, b, _] = theme::BAR.to_array();
            self.tint_pending = !winframe::tint_title_bar(TITLE, [r, g, b]);
        }
        let window_rect = ctx.content_rect();
        let edge = if custom && !maximised {
            ctx.input(|i| i.pointer.latest_pos())
                .and_then(|p| shell::edge_at(window_rect, p))
        } else {
            None
        };

        let status = self.status();
        let bar = shell::Bar {
            tabs: &TABS,
            mark: build_mark(),
            status: &status,
            custom,
            maximised,
            on_edge: edge.is_some(),
            blocks_count: self.temporary_on_steam(),
            #[cfg(feature = "actions")]
            leave: Some(self.bar_leave()),
        };
        let chrome = egui::Frame::new().fill(theme::BAR);
        let pressed = egui::Panel::top("bar")
            .exact_size(shell::BAR_HEIGHT)
            .resizable(false)
            .show_separator_line(false)
            .frame(chrome)
            .show(ui, |ui| shell::bar(ui, &bar, &mut self.tab))
            .inner;
        #[cfg(feature = "actions")]
        {
            if pressed.leave {
                self.leave_pressed(&ctx);
            }
            self.actions_frame(&ctx);
        }
        #[cfg(not(feature = "actions"))]
        let shell::BarOut {} = pressed;
        if self.tab == Tab::Settings && self.last_tab != Tab::Settings {
            self.open_settings();
        }
        self.last_tab = self.tab;

        let (foot_items, foot_remark) = self.footer_facts();
        let size = self.settings.window.size_percent;
        let on_session = self.tab == Tab::Session;
        egui::Panel::bottom("footer")
            .exact_size(shell::FOOTER_HEIGHT)
            .resizable(false)
            .show_separator_line(false)
            .frame(chrome)
            .show(ui, |ui| {
                shell::footer(ui, &foot_items, |ui| {
                    if let Some(remark) = &foot_remark {
                        ui.label(
                            egui::RichText::new(remark)
                                .size(theme::SIZE_SMALL)
                                .color(theme::MUTED),
                        );
                    }
                    if size != 100 {
                        ui.label(
                            egui::RichText::new(format!("Size {size} %"))
                                .size(theme::SIZE_SMALL)
                                .color(theme::MUTED),
                        );
                    }
                });
            });

        // Escape closes the Details panel, unless it is closing something
        // smaller first: a menu, or the field being typed in (the toolkit
        // has already taken the keyboard out of the field by now, so what
        // counts is whether one had it in the last frame; the field then
        // saves what was typed as it does when it is left any other way).
        let idle = !self.typing_last && !popup_open;
        if idle && self.detail.is_some() && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.close_details(&ctx);
        }
        let mut actions = Vec::new();
        self.follow_slots();
        let data = on_session.then(|| self.session_data(&ctx));
        if !on_session {
            self.row_fades.forget();
        }
        let lists = matches!(self.tab, Tab::Players | Tab::Blocks).then(|| self.list_data(&ctx));
        if let Some(data) = &data {
            let key = self.detail.as_ref().map(|d| d.key);
            if let Some(row) = data.rows.iter().find(|r| Some(r.key) == key) {
                let listed = data.listed.contains(&row.key);
                self.details(ui, row, &data.connection, listed, &mut actions);
            }
        } else if let Some((row, listed)) = lists.as_ref().and_then(|l| l.selected.as_ref()) {
            self.details(ui, row, &[], *listed, &mut actions);
        }
        if self.detail.is_none() && matches!(self.tab, Tab::Session | Tab::Players | Tab::Blocks) {
            self.details_closed(ui);
        }
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(theme::BG)
                    // The Session page's rows and strip run edge to edge,
                    // and so does the Settings page's category list.
                    .inner_margin(if on_session || self.tab == Tab::Settings {
                        0.0
                    } else {
                        theme::GAP_L
                    }),
            )
            .show(ui, |ui| {
                self.page(ui, data.as_ref(), lists.as_ref(), &mut actions);
            });
        self.tell_check();
        self.tell_stats();
        self.tell_alerts();
        self.toasts.show(&ctx, &mut actions);
        for action in actions {
            self.apply(&ctx, action);
        }
        self.typing_last = ctx.text_edit_focused();
        self.publish_view(&ctx);

        if custom && !maximised {
            // The window's own outline, since Windows draws none.
            ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::unique("window-outline"),
            ))
            .rect_stroke(
                window_rect,
                0,
                egui::Stroke::new(1.0, theme::LINE),
                egui::StrokeKind::Inside,
            );
        }
        shell::resize(&ctx, edge);
        copy_out(&ctx);
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        theme::BG.to_normalized_gamma_f32()
    }

    /// The window was closed: remember where it was, stop the monitor and
    /// wait for its cleanup.
    // The parameter is the glow renderer's OpenGL context (unused here).
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // Every hotkey is let go before anything else.
        self.hotkeys = None;
        self.save_window();
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.waker.take() {
            let _ = h.join();
        }
        if let Some(h) = self.monitor.take() {
            // The monitor checks the flag every poll; wait for it, but not
            // forever: a hung monitor must not keep a closed window's
            // process alive.
            let deadline = std::time::Instant::now() + STOP_WAIT;
            while !h.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            if h.is_finished() {
                let _ = h.join();
            } else if !keeper::ask_clean_up() {
                // The monitor may still hold firewall rules (a leave's
                // block of Steam, a player's block) or a capture. The
                // keeper clears them once this process has ended; without
                // one, this window does what it can now.
                startup::clean_after_crash();
            }
        }
    }
}

/// Lock `m`, also after a thread panicked while holding it (the data is a
/// plain value, never left half-written).
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_double_click_on_block_is_one_block() {
        let t0 = Instant::now();
        let (a, b) = (SteamId(7), SteamId(8));
        assert!(!block_repeat(None, a, t0));
        let last = Some((a, t0));
        // The second click of a double-click, on the button it turned into.
        assert!(block_repeat(last, a, t0 + Duration::from_millis(200)));
        // Another player, or the same one a moment later, is meant.
        assert!(!block_repeat(last, b, t0 + Duration::from_millis(200)));
        assert!(!block_repeat(last, a, t0 + BLOCK_REPEAT));
    }

    #[test]
    fn a_temporary_block_says_whether_the_profile_opens() {
        assert_eq!(
            temp_block_words("Nettle", true),
            "Temporary block of Nettle started. Block them on their Steam profile, which opens \
             now."
        );
        let tracked = temp_block_words("Nettle", false);
        assert_eq!(tracked, "Tracked Nettle as a temporary block");
        assert!(!tracked.contains("profile"));
    }

    #[test]
    fn an_unreadable_settings_file_keeps_the_settings_in_use() {
        let text = unreadable_text(true);
        assert!(text.contains("the settings in use stay"));
        assert!(text.ends_with("kept as ds3sm.toml.bad."));
        assert!(!unreadable_text(false).contains(".bad"));
    }

    #[test]
    fn the_blocks_rows_are_kept_while_their_lists_are() {
        let steam = Arc::new(Vec::new());
        let key = |steam: &Arc<Vec<crate::view::Who>>, lists, tick| BlockKey {
            lists,
            steam: Some(Arc::clone(steam)),
            game: None,
            temporary: Vec::new(),
            marks: Vec::new(),
            tick,
        };
        let a = key(&steam, 1, 5);
        assert!(a.same(&key(&steam, 1, 5)));
        assert!(!a.same(&key(&steam, 2, 5)), "the history's lists changed");
        assert!(!a.same(&key(&steam, 1, 6)), "time for new times");
        // A new list from the monitor, even with the same players.
        assert!(!a.same(&key(&Arc::new(Vec::new()), 1, 5)));
    }

    #[test]
    fn every_snapshot_gets_a_number_of_its_own() {
        let shared = Shared::default();
        assert_eq!(shared.seq.load(Ordering::SeqCst), 0);
        shared.put(None);
        let first = shared.seq.load(Ordering::SeqCst);
        // Another run's shared state never repeats it.
        let other = Shared::default();
        other.put(None);
        assert!(other.seq.load(Ordering::SeqCst) > first);
    }

    #[test]
    fn a_window_knows_how_it_was_started() {
        let of = |args: &[&str]| Opened::from_args(args.iter().map(|a| (*a).to_owned()));
        assert_eq!(of(&[]), Opened::default());
        assert!(of(&[AFTER_GAME]).after_game && !of(&[AFTER_GAME]).minimised);
        assert!(of(&[AFTER_GAME, MINIMISED]).minimised);
        // Minimised only after the game; other arguments are not its.
        assert_eq!(of(&[MINIMISED, "--other"]), Opened::default());
    }

    #[test]
    fn rows_fade_only_while_the_page_stays_in_view() {
        let mut fader: Fader<u64> = Fader::new();
        let t0 = Instant::now();
        let step = |fader: &mut Fader<u64>, rows: &[u64], at: Instant| {
            let mut rows = rows.to_vec();
            let (mut fades, mut gone) = (HashMap::new(), HashSet::new());
            let busy = fader.step(&mut rows, |r| *r, true, at, &mut fades, &mut gone);
            (rows, fades, gone, busy)
        };
        // The first frame: nothing fades.
        let (rows, fades, _, busy) = step(&mut fader, &[1, 2], t0);
        assert_eq!((rows, fades.len(), busy), (vec![1, 2], 0, false));
        // 3 joins, 1 leaves: 3 fades in, 1 is drawn in its old place.
        let (rows, fades, gone, busy) = step(&mut fader, &[2, 3], t0);
        assert_eq!(rows, vec![1, 2, 3]);
        assert!(busy && fades.contains_key(&3) && gone.contains(&1) && !gone.contains(&3));
        // Once the fade is over, only the session's rows.
        let later = t0 + Duration::from_secs(1);
        let (rows, fades, _, busy) = step(&mut fader, &[2, 3], later);
        assert_eq!((rows, fades.len(), busy), (vec![2, 3], 0, false));
        // Another page meanwhile: back on this one, nothing fades and the
        // row that left meanwhile is not drawn again.
        fader.forget();
        let (rows, fades, gone, busy) = step(&mut fader, &[3, 4], later);
        assert_eq!(
            (rows, fades.len(), gone.len(), busy),
            (vec![3, 4], 0, 0, false)
        );
        // With motion off nothing fades either.
        let mut rows = vec![5];
        let (mut fades, mut gone) = (HashMap::new(), HashSet::new());
        assert!(!fader.step(&mut rows, |r| *r, false, later, &mut fades, &mut gone));
        assert_eq!((rows, fades.len()), (vec![5], 0));
    }

    #[test]
    fn only_a_build_without_actions_is_marked() {
        let expected = if cfg!(feature = "actions") {
            None
        } else if cfg!(feature = "game") {
            Some("read-only")
        } else {
            Some("network only")
        };
        assert_eq!(build_mark(), expected);
    }

    #[test]
    fn alone_in_your_own_world_the_bar_says_no_session_only() {
        assert_eq!(role_shown(Some(HOST.into()), 0), None);
        assert_eq!(role_shown(Some(HOST.into()), 2).as_deref(), Some(HOST));
        let away = Some("In another world".to_owned());
        assert_eq!(role_shown(away.clone(), 0), away);
        assert_eq!(role_shown(None, 0), None);
    }

    #[cfg(feature = "game")]
    #[test]
    fn the_connection_page_says_how_this_world_was_joined() {
        use crate::game::JoinMethod;
        let with = |m| Snapshot {
            join_method: m,
            ..Snapshot::default()
        };
        assert_eq!(joined_line(&with(None)), None);
        assert_eq!(joined_line(&with(Some(JoinMethod::None))), None);
        assert_eq!(
            joined_line(&with(Some(JoinMethod::RedEyeOrb))),
            Some("You joined this world through a red eye orb.")
        );
    }

    #[test]
    fn the_smallest_window_grows_with_the_size_setting() {
        assert_eq!(min_size(1.0), MIN_SIZE);
        assert_eq!(min_size(1.5), [1080.0, 540.0]);
        // A window remembered at 720 wide opens 1080 wide at size 150 %.
        let window = WindowSettings {
            width: Some(720.0),
            height: Some(600.0),
            size_percent: 150,
            ..WindowSettings::default()
        };
        let o = options(&window, Opened::default());
        assert_eq!(o.viewport.inner_size, Some(egui::vec2(1080.0, 600.0)));
        assert_eq!(o.viewport.min_inner_size, Some(egui::vec2(1080.0, 540.0)));
        // Points at the current size: grown only when smaller.
        assert_eq!(
            grown(egui::vec2(480.0, 400.0)),
            Some(egui::vec2(720.0, 400.0))
        );
        assert_eq!(
            grown(egui::vec2(700.0, 300.0)),
            Some(egui::vec2(720.0, 360.0))
        );
        assert_eq!(grown(egui::vec2(720.0, 360.0)), None);
        assert_eq!(grown(egui::vec2(719.6, 900.0)), None);
    }

    #[test]
    fn a_window_too_short_for_the_first_run_card_grows_to_fit_it() {
        // The card fits: nothing changes.
        assert_eq!(fitted_height(660.0, 0.0, Some(1080.0)), None);
        assert_eq!(fitted_height(660.0, -40.0, None), None);
        // Too short: just enough more, whole points.
        assert_eq!(fitted_height(600.0, 35.2, Some(1080.0)), Some(636.0));
        assert_eq!(fitted_height(600.0, 35.2, None), Some(636.0));
        // Never past the screen, and never smaller than it was.
        assert_eq!(fitted_height(600.0, 200.0, Some(768.0)), Some(688.0));
        assert_eq!(fitted_height(700.0, 200.0, Some(768.0)), None);
    }

    #[test]
    fn the_panel_is_capped_only_in_a_wide_window() {
        // Below 960 nothing changes: a wide panel covers the rows.
        assert_eq!(panel_width(Some(440.0), 900.0, 900.0), (440.0, false));
        // From 960 up the rows keep their room beside it; the width the
        // user chose comes back in a wider window.
        assert_eq!(panel_width(Some(440.0), 960.0, 960.0), (360.0, true));
        assert_eq!(panel_width(Some(440.0), 1200.0, 1200.0), (440.0, false));
        assert_eq!(panel_width(None, 960.0, 960.0), (detail::WIDTH, false));
        // Never below the panel's least width.
        assert_eq!(
            panel_width(Some(440.0), 820.0, 1000.0),
            (detail::WIDTH_MIN, true)
        );
        // Out-of-range widths are brought in first.
        assert_eq!(
            panel_width(Some(900.0), 2000.0, 2000.0),
            (detail::WIDTH_MAX, false)
        );
    }

    #[test]
    fn a_remembered_size_never_opens_below_the_minimum() {
        let window = WindowSettings {
            width: Some(100.0),
            height: Some(2000.0),
            ..WindowSettings::default()
        };
        let o = options(&window, Opened::default());
        assert_eq!(o.viewport.inner_size, Some(egui::vec2(MIN_SIZE[0], 2000.0)));
        assert_eq!(o.viewport.decorations, Some(false));
        let o = options(&WindowSettings::default(), Opened::default());
        assert_eq!(o.viewport.inner_size, Some(DEFAULT_SIZE.into()));
    }
}
