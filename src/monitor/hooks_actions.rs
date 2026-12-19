//! The monitor's actions hook (`actions` feature): the real
//! [`ActionsHook`] behind the dispatch in `hooks.rs`, the only monitor code
//! that writes to or calls into the game.
//!
//! - **Automatic block-list refresh.** When Steam's block list changes in a
//!   way the game's copy has not followed, one `act block-refresh` write
//!   (`actions::block_refresh::write_once`), so a Steam block or unblock
//!   reaches the game in about a second instead of at its next 5-minute
//!   refresh. When to write is [`RefreshTrigger`]; the result shows in the
//!   game reader's own once-a-second read (`game_block_list <n> refresh`).
//! - **In-game leave.** `Command::Leave` calls the game's leave function
//!   once (as `act leave`), and falls back to the firewall leave when that
//!   can't be used or the call failed ([`fallback`]). The monitor follows either leave the same
//!   way (`leave::Leave`: Steam's sessions with the players gone).
//!
//! - **By hand.** `Command::RefreshBlockList` makes the same write
//!   ([`ActionsHook::refresh_now`]), with the same spacing.
//!
//! The name check of `act` runs once at start (`actions::for_monitor`). After a
//! refusal nothing touches the game and the monitor behaves as a build
//! without the actions (a refresh by hand is still answered and logged in
//! the run, as refused). The game reader governs the actions too: with
//! `read_game = false` (or `--no-game`) there is no reader to act through,
//! so the actions are off for the run ("game reader off"), whatever the
//! switches say. The switches are read at start and again at each settings
//! reload ([`ActionsHook::reload`]); with both off nothing runs on its own
//! until one is switched on. Nothing here sleeps: the write returns at
//! once, the call waits at most [`CALL_WAIT`]. The snapshot's
//! `ActionsView` says what the hook is doing.

use super::GameHook;
use crate::actions::leave::Called;
use crate::actions::{self, Guarded, Switches, block_refresh, leave as game_leave};
use crate::leave::{self as fw_leave, Leave, LeaveStep};
use crate::model::SteamId;
use crate::store::Store;
// How long Steam's block list must read empty before that counts as a
// change: the same guard as for temporary blocks.
use crate::tempblock::EMPTY_CONFIRM_NS;
use crate::view::{ActionResult, ActionsView, LeaveView, Snapshot};
use anyhow::Result;
use std::collections::HashSet;
use std::time::Duration;

const S: i128 = 1_000_000_000;
/// Least time between two automatic refresh writes. A change that arrives
/// sooner is served once when the spacing ends.
const MIN_SPACING_NS: i128 = 10 * S;
/// How long the monitor waits for the leave call's thread. The function
/// normally returns well within 100 ms; a thread
/// still running after this counts as called, and the monitor's polling
/// follows the outcome, so the loop never stalls longer.
const CALL_WAIT: Duration = Duration::from_millis(250);
/// The actions' names in the action log, as `act` writes them.
const LOG_REFRESH: &str = "block-refresh";
const LOG_LEAVE: &str = "leave";
/// How often a change whose write failed is served again (each after the
/// spacing), so a lasting failure does not fill the logs.
const MAX_RETRIES: u8 = 3;

/// IDs added to and removed from Steam's block list, not yet served.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Changed {
    added: HashSet<SteamId>,
    removed: HashSet<SteamId>,
}

impl Changed {
    /// Add the change from `prev` to `now`. An ID added and then removed
    /// (or the other way) keeps only its latest direction.
    fn merge(&mut self, prev: &HashSet<SteamId>, now: &HashSet<SteamId>) {
        for id in now.difference(prev) {
            self.removed.remove(id);
            self.added.insert(*id);
        }
        for id in prev.difference(now) {
            self.added.remove(id);
            self.removed.insert(*id);
        }
    }

    /// Take back `older` (a change whose write failed) under this newer
    /// one: an ID this one already names keeps its newer direction.
    fn take_back(&mut self, older: Changed) {
        for id in older.added {
            if !self.removed.contains(&id) {
                self.added.insert(id);
            }
        }
        for id in older.removed {
            if !self.added.contains(&id) {
                self.removed.insert(id);
            }
        }
    }

    /// Whether the game's list has not followed: an added ID missing from
    /// it, or a removed ID still in it.
    fn missed_by(&self, game: &HashSet<SteamId>) -> bool {
        self.added.iter().any(|id| !game.contains(id))
            || self.removed.iter().any(|id| game.contains(id))
    }
}

/// When to make the game refresh its block list (pure; times in ns).
///
/// Edge-triggered on a change of Steam's list as the monitor reads it: the
/// first read is the baseline, and every later difference adds its IDs to
/// the pending change. A pending change is served at most once, when
/// [`MIN_SPACING_NS`] has passed since the last write and the game's list is
/// readable: a write if the game's list still differs in the changed IDs,
/// otherwise nothing. Either way it is then dropped, so a lasting difference
/// between the two lists (the game filtering an entry, say) never causes
/// repeated writes. Only a write that failed ([`RefreshTrigger::failed`])
/// puts its change back, to be served again after the spacing, at most
/// [`MAX_RETRIES`] times.
///
/// A read that turns empty is taken as a change only once it has stayed
/// empty for [`EMPTY_CONFIRM_NS`]: Steam starting or offline reads the same
/// (the guard of `monitor/temp_block.rs`). So unblocking the last account
/// reaches the game about 90 s later.
#[derive(Default)]
struct RefreshTrigger {
    /// Steam's list at the previous read; `None` before the first.
    prev: Option<HashSet<SteamId>>,
    /// Since when Steam's list has read empty.
    empty_since: Option<i128>,
    pending: Option<Changed>,
    last_write: Option<i128>,
    /// The change the last write served, until its outcome is known, and
    /// how often it was put back already.
    serving: Option<(Changed, u8)>,
    /// How often the pending change was put back after a failed write.
    retries: u8,
}

impl RefreshTrigger {
    /// One poll with Steam's list as last read and the game's (`None`: not
    /// readable). True when a refresh write is to be made now. With `hold`
    /// the change is kept and nothing is served: a player blocked on Steam
    /// during the session is still connected, and the game would drop them
    /// on the write (`monitor/block_wait.rs`).
    fn step(
        &mut self,
        steam: &HashSet<SteamId>,
        game: Option<&HashSet<SteamId>>,
        hold: bool,
        t: i128,
    ) -> bool {
        let empty_unconfirmed = if steam.is_empty() {
            t - *self.empty_since.get_or_insert(t) < EMPTY_CONFIRM_NS
        } else {
            self.empty_since = None;
            false
        };
        match self.prev.take() {
            None => self.prev = Some(steam.clone()),
            Some(prev) if prev == *steam || empty_unconfirmed => self.prev = Some(prev),
            Some(prev) => {
                self.pending
                    .get_or_insert_with(Changed::default)
                    .merge(&prev, steam);
                self.prev = Some(steam.clone());
            }
        }
        if hold || too_soon(self.last_write, t) {
            return false;
        }
        let (Some(pending), Some(game)) = (&self.pending, game) else {
            return false;
        };
        let due = pending.missed_by(game);
        let served = self.pending.take();
        let retries = std::mem::take(&mut self.retries);
        if due {
            self.last_write = Some(t);
        }
        self.serving = served.filter(|_| due).map(|c| (c, retries));
        due
    }

    /// The write [`RefreshTrigger::step`] asked for failed (or could not be
    /// tried): its change is pending again, served after the spacing, unless
    /// it was put back [`MAX_RETRIES`] times already. A write that was made,
    /// or that the fresh read judged unnecessary, needs nothing here.
    fn failed(&mut self) {
        let Some((change, retries)) = self.serving.take() else {
            return;
        };
        if retries >= MAX_RETRIES {
            return;
        }
        match &mut self.pending {
            Some(newer) => newer.take_back(change),
            None => self.pending = Some(change),
        }
        self.retries = retries + 1;
    }

    /// Steam's list read anew as the baseline (when the automatic refresh
    /// is switched on mid-run: a change made while it was off is not
    /// served). The spacing since the last write stays; a failed write is
    /// not served again.
    fn rebase(&mut self) {
        *self = Self {
            last_write: self.last_write,
            ..Self::default()
        };
    }
}

/// Whether a write at `t` would come within [`MIN_SPACING_NS`] of the last
/// (`last_write`), automatic or by hand.
fn too_soon(last_write: Option<i128>, t: i128) -> bool {
    last_write.is_some_and(|w| t - w < MIN_SPACING_NS)
}

/// What a refresh by hand says while a player blocked on Steam during the
/// session is still connected: the write would make the game drop them.
const HELD: &str = "skipped: a player you blocked during this session is still connected; \
                    the game's list is refreshed once they have left";

/// What a refresh by hand too soon after the last write says.
fn too_soon_text() -> String {
    format!(
        "skipped: a refresh was tried less than {} s ago",
        MIN_SPACING_NS / S
    )
}

/// The outcome of one `write_once` (or of not reaching it), for the run
/// event, the action log and the snapshot. No IDs or addresses: the outer
/// error context only.
fn written_text(r: Option<Result<block_refresh::Written>>) -> String {
    match r {
        // The game reader is needed for the write.
        None => "skipped: game reader not attached".into(),
        Some(Ok(block_refresh::Written::Done { .. })) => "written".into(),
        Some(Ok(block_refresh::Written::Skip(why))) => format!("skipped: {why}"),
        // The outer context only: inner errors can carry an address.
        Some(Err(e)) => format!("failed: {e}"),
    }
}

/// How a leave attempt ended, as the action log and the snapshot say it.
#[derive(Debug, PartialEq, Eq)]
enum LeaveOutcome {
    /// The game's leave function was called (`ret`: how the call ended).
    Called { role: String, ret: Called },
    /// The game's process ended during the call: neither followed as a
    /// leave nor handed to the firewall leave.
    GameExited { role: String },
    /// Handed to the firewall leave.
    Firewall(String),
    /// Neither way could leave.
    NotLeft(String),
    /// Steam's sessions gone `ms` after the call.
    Gone { ms: u64 },
    /// A session still there at the cap.
    TimedOut,
}

impl LeaveOutcome {
    /// The action log's outcome, as before this view existed.
    fn log_text(&self) -> String {
        match self {
            LeaveOutcome::Called { role, ret } => {
                format!("monitor: called, role {role}, returned {}", ret.ret_text())
            }
            LeaveOutcome::GameExited { role } => {
                format!("monitor: called, role {role}, the game exited during the call")
            }
            LeaveOutcome::Firewall(why) => format!("monitor: firewall leave: {why}"),
            LeaveOutcome::NotLeft(why) => format!("monitor: not left: {why}"),
            LeaveOutcome::Gone { ms } => format!("monitor: sessions gone {ms} ms after the call"),
            LeaveOutcome::TimedOut => format!(
                "monitor: a session still there {} s after the call",
                fw_leave::CAP_NS / S
            ),
        }
    }

    /// The snapshot's text, to show as it is.
    fn view_text(&self) -> String {
        match self {
            LeaveOutcome::Called { role, ret } => format!(
                "through the game (role {role}, returned {})",
                ret.ret_text()
            ),
            LeaveOutcome::GameExited { .. } => {
                "not left: the game exited during the call (it may have been caused by the call)"
                    .into()
            }
            LeaveOutcome::Firewall(why) => format!("by the firewall: {why}"),
            LeaveOutcome::NotLeft(why) => format!("not left: {why}"),
            LeaveOutcome::Gone { ms } => {
                format!("left through the game: sessions gone {ms} ms after the call")
            }
            LeaveOutcome::TimedOut => format!(
                "through the game, but a session was still there {} s after the call",
                fw_leave::CAP_NS / S
            ),
        }
    }
}

/// What the start line and `actions_reloaded` say is on.
fn what_is_on(s: Switches) -> String {
    match on_text(s) {
        t if t.is_empty() => "nothing".into(),
        t => t,
    }
}

/// The switches after a reload that read `new` (from `old`), and the
/// `actions_reloaded` text when there is something to say: a change, or an
/// unreadable file (the old switches are kept, the reason recorded).
fn reloaded(
    old: &Result<Switches, String>,
    new: Result<Switches, String>,
) -> (Result<Switches, String>, Option<String>) {
    match (old, new) {
        (Ok(o), Ok(n)) if *o == n => (Ok(n), None),
        (_, Ok(n)) => (Ok(n), Some(what_is_on(n))),
        (Ok(o), Err(why)) => (Ok(*o), Some(format!("{} (kept; {why})", what_is_on(*o)))),
        (Err(o), Err(why)) if *o == why => (Err(why), None),
        (Err(_), Err(why)) => (Err(why.clone()), Some(format!("off: {why}"))),
    }
}

/// Whether the cached leave readiness, read at `at`, is to be read again at
/// `t`: once a second (also when the wall clock was set back).
fn readiness_due(at: Option<i128>, t: i128) -> bool {
    at.is_none_or(|at| t - at >= S || t < at)
}

/// What the game's own leave can do at a `Command::Leave`.
enum InGame<R> {
    /// Ready to call (`R`: what the call needs).
    Ready(R),
    /// `may_leave` refused (not host or client).
    Refused(String),
    /// Reader off or detached, function not found, manager unreadable.
    Unavailable(String),
}

/// A leave the game did not make (`why`: refused, unavailable, the call
/// failed or had no effect): the firewall leave when it can run
/// (`can_cut`: Steam has a live session and the firewall leave is
/// available), else nothing is left. Whatever is said here is what the
/// monitor then does (`Command::Leave`), so a failed call is never reported
/// as a firewall leave that does not run.
fn fallback(why: String, can_cut: bool) -> LeaveOutcome {
    if can_cut {
        LeaveOutcome::Firewall(why)
    } else {
        LeaveOutcome::NotLeft(why)
    }
}

/// How the call ended, judged: `Err(why)` when the function returned 0,
/// which it does only for a session state it leaves alone (none or
/// failed): the game did not start
/// leaving, so the leave falls back ([`fallback`]) instead of being
/// followed for 45 s. The same for a code the function never returns: the
/// call is not taken as done. `Ok` for 1 and for a thread still running
/// (the monitor's polling follows that outcome). A call during which the
/// game exited never reaches this ([`LeaveOutcome::GameExited`]).
fn took_effect(ret: Called) -> Result<(), String> {
    match ret {
        Called::Returned(0) => Err("the game's leave function had no effect (returned 0)".into()),
        Called::Unexpected(code) => Err(format!(
            "the game's leave function ended with {code:#x}, not a value it returns"
        )),
        Called::Returned(_) | Called::StillRunning | Called::ProcessExited => Ok(()),
    }
}

/// The start line's reason when the file switches both actions off.
const BOTH_OFF: &str = "auto_refresh and game_leave are both false in ds3sm-actions.toml";
/// Why the game's leave isn't ready while the actions are off.
const ACTIONS_OFF: &str = "actions are off";
/// Why the actions are off when the game reader is (`read_game = false` or
/// `--no-game`): with no reader nothing can act on the game.
const READER_OFF: &str = "game reader off";

/// The actions of the full build's monitor.
pub struct ActionsHook {
    /// The token of the name check at start; `Err`: why it refused. Never
    /// made again during the run.
    guard: Result<Guarded, String>,
    /// The switches as last read; `Err`: why the file couldn't be used
    /// (then nothing runs on its own).
    switches: Result<Switches, String>,
    /// The game reader runs in this monitor. Without it the actions are off
    /// for the whole run, whatever the switches say.
    reader_on: bool,
    /// The last call ended with the game's process gone (`leave_tag`).
    exited: bool,
    trigger: RefreshTrigger,
    /// The game's leave in progress, followed as the firewall's is.
    leave: Option<Leave>,
    /// Why the game's leave is not ready (`None`: ready), and when that was
    /// read; read again at most once a second.
    readiness: Option<(i128, Option<String>)>,
    last_refresh: Option<ActionResult>,
    last_leave: Option<ActionResult>,
}

/// The start line's list of what is on.
fn on_text(s: Switches) -> String {
    [
        (s.auto_refresh, "automatic block refresh"),
        (s.game_leave, "in-game leave"),
    ]
    .into_iter()
    .filter_map(|(on, what)| on.then_some(what))
    .collect::<Vec<_>>()
    .join(", ")
}

/// Log a leave's outcome and keep it for the snapshot.
fn note_leave(last: &mut Option<ActionResult>, o: &LeaveOutcome, t: i128) {
    actions::log(LOG_LEAVE, &o.log_text());
    *last = Some(ActionResult {
        at_ns: t,
        text: o.view_text(),
    });
}

impl ActionsHook {
    fn new(
        guard: Result<Guarded, String>,
        switches: Result<Switches, String>,
        reader_on: bool,
    ) -> Self {
        Self {
            guard,
            switches,
            reader_on,
            exited: false,
            trigger: RefreshTrigger::default(),
            leave: None,
            readiness: None,
            last_refresh: None,
            last_leave: None,
        }
    }

    /// The switches in force: none after the name check refused, without
    /// the game reader, or while the file can't be used.
    fn switches_on(&self) -> Option<Switches> {
        self.guard.as_ref().ok()?;
        if !self.reader_on {
            return None;
        }
        self.switches.as_ref().ok().copied()
    }

    /// The name check passed and at least one switch is on.
    fn is_on(&self) -> bool {
        self.switches_on()
            .is_some_and(|s| s.auto_refresh || s.game_leave)
    }

    /// Why the actions are off, for the start line; `None` when on. The
    /// name check first, then the game reader, then the switches.
    fn off_reason(&self) -> Option<String> {
        match (&self.guard, &self.switches) {
            (Err(why), _) => Some(why.clone()),
            (Ok(_), _) if !self.reader_on => Some(READER_OFF.into()),
            (Ok(_), Err(why)) => Some(why.clone()),
            (Ok(_), Ok(_)) if !self.is_on() => Some(BOTH_OFF.into()),
            _ => None,
        }
    }

    /// The check of `act` (the executable's name), once, then the game
    /// reader (`reader_on`: it runs in this monitor) and the switches;
    /// prints `actions: on (...)` or `actions: off: <why>` and records
    /// `actions` in the run (`on`: the name check passed, the reader is on
    /// and a switch is on). The hook keeps the token when only the switches
    /// are off, so a settings reload can switch them on.
    pub fn start(store: &Store, reader_on: bool) -> Result<Self> {
        let guard = actions::for_monitor();
        let switches = match &guard {
            Ok(g) => actions::monitor_switches(g),
            Err(why) => Err(why.clone()),
        };
        let hook = Self::new(guard, switches, reader_on);
        match (hook.off_reason(), hook.switches_on()) {
            (None, Some(s)) => println!("actions: on ({})", on_text(s)),
            (why, _) => println!("actions: off: {}", why.unwrap_or_default()),
        }
        store.set_meta("actions", if hook.is_on() { "on" } else { "off" })?;
        Ok(hook)
    }

    /// Read `ds3sm-actions.toml` again (at `Command::ReloadSettings`) and
    /// take its switches; the name check is not made again. Logs
    /// `actions_reloaded <what is on>` when they changed; an unreadable file
    /// keeps the old switches, and the event says why. Nothing after the
    /// name check refused.
    pub fn reload(&mut self, store: &Store, t: i128) -> Result<()> {
        let Ok(guard) = &self.guard else {
            return Ok(());
        };
        let new = actions::monitor_switches(guard);
        let was_auto = self.switches.as_ref().is_ok_and(|s| s.auto_refresh);
        let (now, said) = reloaded(&self.switches, new);
        self.switches = now;
        if !was_auto && self.switches.as_ref().is_ok_and(|s| s.auto_refresh) {
            self.trigger.rebase();
        }
        self.readiness = None;
        if let Some(said) = said {
            store.event(t, "actions_reloaded", &said)?;
        }
        Ok(())
    }

    /// Automatic block-list refresh: feed the trigger with Steam's list (as
    /// the monitor last read it) and the game's; write when it fires. Logs
    /// `block_refresh_auto written|skipped: <why>|failed: <why>` (no IDs or
    /// addresses) and the same in the action log.
    pub fn poll(
        &mut self,
        steam_blocked: &HashSet<SteamId>,
        game: &GameHook,
        hold: bool,
        store: &Store,
        t: i128,
    ) -> Result<()> {
        let (Ok(guard), Some(sw)) = (&self.guard, self.switches_on()) else {
            return Ok(());
        };
        if !sw.auto_refresh
            || !self
                .trigger
                .step(steam_blocked, game.game_blocked(), hold, t)
        {
            return Ok(());
        }
        // The trigger fires only with the game's list readable, which needs
        // the reader attached.
        let r = game.game().map(|g| block_refresh::write_once(guard, g));
        if matches!(r, None | Some(Err(_))) {
            self.trigger.failed();
        }
        let text = written_text(r);
        store.event(t, "block_refresh_auto", &text)?;
        actions::log(LOG_REFRESH, &format!("auto: {text}"));
        self.last_refresh = Some(ActionResult { at_ns: t, text });
        Ok(())
    }

    /// `Command::RefreshBlockList`: the same single write as the automatic
    /// refresh (`write_once`), also with `auto_refresh` off (a hand press is
    /// the user's own request), never after the name check refused, never
    /// without the game reader and never with `hold` (as
    /// [`RefreshTrigger::step`]). Within
    /// [`MIN_SPACING_NS`] of the last write, automatic or by hand, nothing
    /// is written; a write by hand also holds off the automatic one. Logs
    /// `block_refresh_manual <outcome>` and, in the action log, `manual:
    /// <outcome>`.
    pub fn refresh_now(
        &mut self,
        game: &GameHook,
        hold: bool,
        store: &Store,
        t: i128,
    ) -> Result<()> {
        let text = match &self.guard {
            Err(why) => format!("not done: {ACTIONS_OFF}: {why}"),
            Ok(_) if !self.reader_on => format!("not done: {READER_OFF}"),
            Ok(_) if hold => HELD.into(),
            Ok(_) if too_soon(self.trigger.last_write, t) => too_soon_text(),
            Ok(guard) => {
                let r = game.game().map(|g| block_refresh::write_once(guard, g));
                if r.is_some() {
                    self.trigger.last_write = Some(t);
                }
                written_text(r)
            }
        };
        store.event(t, "block_refresh_manual", &text)?;
        if self.guard.is_ok() && self.reader_on {
            actions::log(LOG_REFRESH, &format!("manual: {text}"));
        }
        self.last_refresh = Some(ActionResult { at_ns: t, text });
        Ok(())
    }

    /// `Command::Leave`: call the game's leave function when it is ready.
    /// True when called and it took effect (the monitor then follows the
    /// leave as its own), and also when the game's process ended during the
    /// call (logged as `leave_game_exited`; nothing is followed, and no
    /// firewall leave runs as if the call had not been made); false hands
    /// the leave back to the monitor, which runs the firewall leave only
    /// when `can_cut` (Steam has a live session and the firewall leave is
    /// available): [`fallback`] says the same. Without the game reader or
    /// with `game_leave` off it is false at once. A fallback is logged as
    /// `leave_game_unused <why>`; every attempt goes in the action log. `t`
    /// stamps the events (wall time); `tm` is the monitor's steady clock,
    /// which times the leave.
    pub fn try_leave(
        &mut self,
        game: &GameHook,
        can_cut: bool,
        store: &Store,
        t: i128,
        tm: i128,
    ) -> Result<bool> {
        self.exited = false;
        let (Ok(guard), Some(sw)) = (&self.guard, self.switches_on()) else {
            return Ok(false);
        };
        if !sw.game_leave {
            return Ok(false);
        }
        let found = match game.game() {
            None => InGame::Unavailable("game reader off or not attached".into()),
            Some(g) => match game_leave::check(g).and_then(|c| c.ready(g)) {
                Ok(Ok(ready)) => InGame::Ready((g, ready)),
                Ok(Err(why)) => InGame::Refused(why),
                // "leave function not found: <check>", "session manager
                // not readable": no address.
                Err(e) => InGame::Unavailable(e.to_string()),
            },
        };
        // Read again at the next snapshot.
        self.readiness = None;
        let why = match found {
            InGame::Ready((g, ready)) => match game_leave::call(guard, g, &ready, CALL_WAIT) {
                Ok(Called::ProcessExited) => {
                    let role = ready.role.label();
                    note_leave(
                        &mut self.last_leave,
                        &LeaveOutcome::GameExited { role: role.clone() },
                        t,
                    );
                    store.event(t, "leave_game_exited", &format!("role {role}"))?;
                    self.exited = true;
                    return Ok(true);
                }
                Ok(ret) => {
                    let o = LeaveOutcome::Called {
                        role: ready.role.label(),
                        ret,
                    };
                    // Every call is in the action log, also one that then
                    // falls back.
                    note_leave(&mut self.last_leave, &o, t);
                    match took_effect(ret) {
                        Ok(()) => {
                            self.leave = Some(Leave::start(tm));
                            return Ok(true);
                        }
                        Err(why) => why,
                    }
                }
                // "call failed": the outer context only.
                Err(e) => e.to_string(),
            },
            InGame::Refused(why) | InGame::Unavailable(why) => why,
        };
        note_leave(&mut self.last_leave, &fallback(why.clone(), can_cut), t);
        store.event(t, "leave_game_unused", &why)?;
        Ok(false)
    }

    /// Appended to `leave_start`, so the run says which way a leave went:
    /// ` game` or ` firewall`, ` game exited` when the game's process ended
    /// during the call (nothing is followed then); nothing while the hook
    /// is off (as a build without the actions).
    pub fn leave_tag(&self, own: bool) -> &'static str {
        match (self.is_on(), own) {
            (false, _) => "",
            (true, true) if self.exited => " game exited",
            (true, true) => " game",
            (true, false) => " firewall",
        }
    }

    /// One poll of the game's leave in progress (`any_session`: Steam still
    /// has a session with one of its players), the same steps as the
    /// firewall's, on the steady clock `tm`; `t` (wall time) stamps the
    /// outcome. `None` when there is none.
    pub fn poll_leave(&mut self, any_session: bool, tm: i128, t: i128) -> Option<LeaveStep> {
        let step = self.leave.as_mut()?.step(any_session, tm);
        let end = match step {
            LeaveStep::Holding => return Some(step),
            LeaveStep::Done { ms } => LeaveOutcome::Gone { ms },
            LeaveStep::TimedOut => LeaveOutcome::TimedOut,
        };
        self.leave = None;
        note_leave(&mut self.last_leave, &end, t);
        Some(step)
    }

    /// The game's leave in progress.
    pub fn leaving(&self) -> Option<&Leave> {
        self.leave.as_ref()
    }

    /// The status line while the game's leave runs.
    pub fn leave_status(&self, l: &LeaveView, t: i128) -> Option<String> {
        self.leaving()?;
        Some(fw_leave::status_line(l, t, true))
    }

    /// Why a `Command::Leave` would not go through the game now (`None`:
    /// ready). The game is read (`leave::check`, `Checked::ready`: the
    /// session role, the manager pointer; the function
    /// itself was resolved at attach) at most once a second, and only with
    /// `game_leave` on and the reader attached.
    fn leave_readiness(&mut self, game: &GameHook, t: i128) -> Option<String> {
        if self.guard.is_ok() && !self.reader_on {
            return Some(READER_OFF.into());
        }
        match self.switches_on() {
            None => return Some(ACTIONS_OFF.into()),
            Some(s) if !s.game_leave => return Some("in-game leave is switched off".into()),
            Some(_) => {}
        }
        let Some(g) = game.game() else {
            self.readiness = None;
            return Some("game reader off or not attached".into());
        };
        if let Some((at, why)) = &self.readiness
            && !readiness_due(Some(*at), t)
        {
            return why.clone();
        }
        let why = match game_leave::check(g).and_then(|c| c.ready(g)) {
            Ok(Ok(_)) => None,
            Ok(Err(why)) => Some(why),
            // The outer context only, as in `try_leave`.
            Err(e) => Some(e.to_string()),
        };
        self.readiness = Some((t, why.clone()));
        why
    }

    /// What the actions are doing, for front ends (`actions_on`, `actions`).
    /// `t`: the poll's wall time.
    pub fn annotate(&mut self, game: &GameHook, snap: &mut Snapshot, t: i128, front: bool) {
        snap.actions_on = self.is_on();
        // The readiness costs reads of the game: only for a front end,
        // which shows it.
        let leave_not_ready = if front {
            self.leave_readiness(game, t)
        } else {
            None
        };
        snap.actions = ActionsView {
            state: match &self.guard {
                Err(why) => Err(why.clone()),
                Ok(_) => self.switches.clone(),
            },
            leave_not_ready,
            reader_off: !self.reader_on,
            leaving_by_game: self.leave.is_some(),
            last_refresh: self.last_refresh.clone(),
            last_leave: self.last_leave.clone(),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: SteamId = SteamId(76561198000000001);
    const B: SteamId = SteamId(76561198000000002);
    const C: SteamId = SteamId(76561198000000003);

    fn set(ids: &[SteamId]) -> HashSet<SteamId> {
        ids.iter().copied().collect()
    }

    #[test]
    fn a_held_change_is_served_when_the_hold_ends() {
        let mut tr = RefreshTrigger::default();
        tr.step(&set(&[A]), Some(&set(&[A])), false, 0);
        // B blocked on Steam while connected: nothing is written.
        for i in 1..=30 {
            assert!(
                !tr.step(&set(&[A, B]), Some(&set(&[A])), true, i * S),
                "{i}"
            );
        }
        // B has left: one write.
        assert!(tr.step(&set(&[A, B]), Some(&set(&[A])), false, 31 * S));
        assert!(!tr.step(&set(&[A, B]), Some(&set(&[A])), false, 60 * S));
        // The game followed on its own during a hold: nothing to write.
        let mut tr = RefreshTrigger::default();
        tr.step(&set(&[A]), Some(&set(&[A])), false, 0);
        assert!(!tr.step(&set(&[A, B]), Some(&set(&[A])), true, S));
        assert!(!tr.step(&set(&[A, B]), Some(&set(&[A, B])), false, 2 * S));
    }

    #[test]
    fn the_first_read_is_a_baseline() {
        let mut tr = RefreshTrigger::default();
        // The game lacks A, but nothing changed yet.
        assert!(!tr.step(&set(&[A]), Some(&set(&[])), false, 0));
        assert!(!tr.step(&set(&[A]), Some(&set(&[])), false, S));
    }

    #[test]
    fn a_new_steam_block_the_game_lacks_fires_once() {
        let mut tr = RefreshTrigger::default();
        tr.step(&set(&[A]), Some(&set(&[A])), false, 0);
        assert!(tr.step(&set(&[A, B]), Some(&set(&[A])), false, S));
        // Not level-triggered: the game still lacks B (it may filter it),
        // and nothing changed on Steam.
        for i in 2..60 {
            assert!(
                !tr.step(&set(&[A, B]), Some(&set(&[A])), false, i * S),
                "{i}"
            );
        }
    }

    #[test]
    fn an_unblock_the_game_still_holds_fires() {
        let mut tr = RefreshTrigger::default();
        tr.step(&set(&[A, B]), Some(&set(&[A, B])), false, 0);
        assert!(tr.step(&set(&[A]), Some(&set(&[A, B])), false, S));
    }

    #[test]
    fn a_change_the_game_already_has_does_nothing() {
        let mut tr = RefreshTrigger::default();
        tr.step(&set(&[A]), Some(&set(&[A])), false, 0);
        assert!(!tr.step(&set(&[A, B]), Some(&set(&[A, B])), false, S));
        assert!(!tr.step(&set(&[A]), Some(&set(&[A])), false, 2 * S));
    }

    #[test]
    fn a_change_inside_the_spacing_is_served_once_when_it_ends() {
        let mut tr = RefreshTrigger::default();
        tr.step(&set(&[A]), Some(&set(&[A])), false, 0);
        assert!(tr.step(&set(&[A, B]), Some(&set(&[A])), false, S));
        // C blocked 3 s after the write: held until 10 s after it.
        assert!(!tr.step(&set(&[A, B, C]), Some(&set(&[A, B])), false, 4 * S));
        assert!(!tr.step(&set(&[A, B, C]), Some(&set(&[A, B])), false, 10 * S));
        assert!(tr.step(&set(&[A, B, C]), Some(&set(&[A, B])), false, 11 * S));
        assert!(!tr.step(&set(&[A, B, C]), Some(&set(&[A, B])), false, 30 * S));
    }

    #[test]
    fn a_held_change_the_game_followed_meanwhile_is_dropped() {
        let mut tr = RefreshTrigger::default();
        tr.step(&set(&[A]), Some(&set(&[A])), false, 0);
        assert!(tr.step(&set(&[A, B]), Some(&set(&[A])), false, S));
        assert!(!tr.step(&set(&[A, B, C]), Some(&set(&[A, B])), false, 2 * S));
        // The game's own refresh took C before the spacing ended.
        assert!(!tr.step(&set(&[A, B, C]), Some(&set(&[A, B, C])), false, 11 * S));
        assert!(!tr.step(&set(&[A, B, C]), Some(&set(&[A, B])), false, 12 * S));
    }

    #[test]
    fn blocked_then_unblocked_within_the_spacing_cancels() {
        let mut tr = RefreshTrigger::default();
        tr.step(&set(&[A]), Some(&set(&[A])), false, 0);
        assert!(tr.step(&set(&[A, B]), Some(&set(&[A])), false, S));
        // C blocked and unblocked again while held; the game never had it.
        assert!(!tr.step(&set(&[A, B, C]), Some(&set(&[A, B])), false, 2 * S));
        assert!(!tr.step(&set(&[A, B]), Some(&set(&[A, B])), false, 3 * S));
        assert!(!tr.step(&set(&[A, B]), Some(&set(&[A, B])), false, 12 * S));
    }

    #[test]
    fn an_unreadable_game_list_holds_the_change() {
        let mut tr = RefreshTrigger::default();
        tr.step(&set(&[A]), Some(&set(&[A])), false, 0);
        assert!(!tr.step(&set(&[A, B]), None, false, S));
        assert!(!tr.step(&set(&[A, B]), None, false, 2 * S));
        assert!(tr.step(&set(&[A, B]), Some(&set(&[A])), false, 3 * S));
    }

    #[test]
    fn a_short_empty_read_is_not_a_change() {
        let mut tr = RefreshTrigger::default();
        tr.step(&set(&[A, B]), Some(&set(&[A, B])), false, 0);
        // Steam offline or starting reads the same as no blocks at all.
        assert!(!tr.step(&set(&[]), Some(&set(&[A, B])), false, S));
        assert!(!tr.step(&set(&[]), Some(&set(&[A, B])), false, 90 * S));
        // Back with one fewer: the change counts from the last real read.
        assert!(tr.step(&set(&[A]), Some(&set(&[A, B])), false, 91 * S));
    }

    #[test]
    fn a_list_empty_for_90_s_is_a_real_unblock_of_the_last_account() {
        let mut tr = RefreshTrigger::default();
        tr.step(&set(&[A]), Some(&set(&[A])), false, 0);
        assert!(!tr.step(&set(&[]), Some(&set(&[A])), false, S));
        assert!(!tr.step(&set(&[]), Some(&set(&[A])), false, 90 * S));
        assert!(tr.step(&set(&[]), Some(&set(&[A])), false, 91 * S));
        // Once: the game's list emptied, Steam's stays empty.
        assert!(!tr.step(&set(&[]), Some(&set(&[])), false, 120 * S));
    }

    #[test]
    fn a_real_read_ends_the_empty_spell() {
        let mut tr = RefreshTrigger::default();
        tr.step(&set(&[A]), Some(&set(&[A])), false, 0);
        assert!(!tr.step(&set(&[]), Some(&set(&[A])), false, S));
        assert!(!tr.step(&set(&[A]), Some(&set(&[A])), false, 60 * S));
        // Empty again: the 90 s count from here, not from the first spell.
        assert!(!tr.step(&set(&[]), Some(&set(&[A])), false, 100 * S));
        assert!(!tr.step(&set(&[]), Some(&set(&[A])), false, 189 * S));
        assert!(tr.step(&set(&[]), Some(&set(&[A])), false, 190 * S));
    }

    #[test]
    fn a_leave_the_game_did_not_make_goes_by_the_firewall_only_when_it_runs() {
        // Refused, unavailable, a failed call and a call with no effect
        // alike.
        for why in [
            "session manager not readable",
            "game reader off or not attached",
            "call failed",
            "the game's leave function had no effect (returned 0)",
        ] {
            assert_eq!(
                fallback(why.into(), true),
                LeaveOutcome::Firewall(why.into())
            );
            // No live session or no firewall leave: never "by the firewall".
            assert_eq!(
                fallback(why.into(), false),
                LeaveOutcome::NotLeft(why.into())
            );
        }
    }

    #[test]
    fn a_call_that_returned_0_is_not_followed() {
        assert!(took_effect(Called::Returned(1)).is_ok());
        // The thread still ran: followed by polling.
        assert!(took_effect(Called::StillRunning).is_ok());
        assert_eq!(
            took_effect(Called::Returned(0)).unwrap_err(),
            "the game's leave function had no effect (returned 0)"
        );
    }

    #[test]
    fn an_unexpected_exit_code_is_not_taken_as_a_leave() {
        // An access violation's code: once taken as "returned 5".
        assert_eq!(
            took_effect(Called::Unexpected(0xC000_0005)).unwrap_err(),
            "the game's leave function ended with 0xc0000005, not a value it returns"
        );
        let o = LeaveOutcome::Called {
            role: "host".into(),
            ret: Called::Unexpected(0xC000_0005),
        };
        assert_eq!(
            o.log_text(),
            "monitor: called, role host, returned 0xc0000005 (unexpected)"
        );
    }

    #[test]
    fn a_call_the_game_exited_during_is_said_so() {
        let o = LeaveOutcome::GameExited {
            role: "client".into(),
        };
        assert_eq!(
            o.log_text(),
            "monitor: called, role client, the game exited during the call"
        );
        assert!(
            o.view_text()
                .starts_with("not left: the game exited during the call")
        );
        // The run's leave_start says so too.
        let mut h = guarded(Ok(sw(false, true)));
        h.exited = true;
        assert_eq!(h.leave_tag(true), " game exited");
        assert_eq!(h.leave_tag(false), " firewall");
    }

    #[test]
    fn the_start_line_lists_what_is_on() {
        let s = |auto_refresh, game_leave| Switches {
            auto_refresh,
            game_leave,
        };
        assert_eq!(
            on_text(s(true, true)),
            "automatic block refresh, in-game leave"
        );
        assert_eq!(on_text(s(false, true)), "in-game leave");
        assert_eq!(on_text(s(true, false)), "automatic block refresh");
    }

    fn sw(auto_refresh: bool, game_leave: bool) -> Switches {
        Switches {
            auto_refresh,
            game_leave,
        }
    }

    fn refused() -> ActionsHook {
        ActionsHook::new(Err("refused".into()), Err("refused".into()), true)
    }

    fn guarded(s: Result<Switches, String>) -> ActionsHook {
        ActionsHook::new(Ok(actions::test_token()), s, true)
    }

    fn reader_off(s: Result<Switches, String>) -> ActionsHook {
        ActionsHook::new(Ok(actions::test_token()), s, false)
    }

    #[test]
    fn the_game_reader_off_means_the_actions_off() {
        let h = reader_off(Ok(sw(true, true)));
        assert!(!h.is_on());
        assert_eq!(h.switches_on(), None);
        assert_eq!(h.off_reason().as_deref(), Some(READER_OFF));
        assert_eq!(h.leave_tag(true), "");
        assert_eq!(h.leave_tag(false), "");
        // The name check's refusal is said first.
        let h = ActionsHook::new(Err("refused".into()), Err("refused".into()), false);
        assert_eq!(h.off_reason().as_deref(), Some("refused"));
        // Before an unreadable switches file.
        let h = reader_off(Err("bad file".into()));
        assert_eq!(h.off_reason().as_deref(), Some(READER_OFF));
    }

    #[test]
    fn with_the_game_reader_off_the_view_says_so() {
        let game = GameHook::for_tests(None);
        let mut snap = Snapshot::default();
        reader_off(Ok(sw(true, true))).annotate(&game, &mut snap, 0, true);
        assert!(!snap.actions_on);
        assert!(snap.actions.reader_off);
        // The switches are still shown as the file has them.
        assert_eq!(snap.actions.state, Ok(sw(true, true)));
        assert_eq!(snap.actions.leave_not_ready.as_deref(), Some(READER_OFF));
        guarded(Ok(sw(true, true))).annotate(&game, &mut snap, 0, true);
        assert!(!snap.actions.reader_off);
    }

    #[test]
    fn the_leave_tag_says_the_way_only_when_on() {
        assert_eq!(refused().leave_tag(true), "");
        assert_eq!(refused().leave_tag(false), "");
        // Both switches off: off, as before.
        assert_eq!(guarded(Ok(sw(false, false))).leave_tag(true), "");
        assert_eq!(guarded(Ok(sw(true, false))).leave_tag(false), " firewall");
        assert_eq!(guarded(Ok(sw(false, true))).leave_tag(true), " game");
    }

    #[test]
    fn both_switches_off_keeps_the_token_but_is_off() {
        let h = guarded(Ok(sw(false, false)));
        assert!(h.guard.is_ok());
        assert!(!h.is_on());
        assert_eq!(h.off_reason().as_deref(), Some(BOTH_OFF));
        assert_eq!(h.switches_on(), Some(sw(false, false)));
        // An unreadable file: off, for that reason.
        let h = guarded(Err("bad file".into()));
        assert!(!h.is_on());
        assert_eq!(h.off_reason().as_deref(), Some("bad file"));
        assert_eq!(h.switches_on(), None);
        // The name check refused: off, for that reason.
        let h = refused();
        assert!(!h.is_on());
        assert_eq!(h.off_reason().as_deref(), Some("refused"));
        // On.
        let h = guarded(Ok(sw(true, false)));
        assert!(h.is_on());
        assert_eq!(h.off_reason(), None);
    }

    #[test]
    fn the_view_says_why_off_and_why_the_leave_is_not_ready() {
        let game = GameHook::for_tests(None);
        let mut snap = Snapshot::default();
        refused().annotate(&game, &mut snap, 0, true);
        assert!(!snap.actions_on);
        assert_eq!(snap.actions.state, Err("refused".into()));
        assert_eq!(snap.actions.leave_not_ready.as_deref(), Some(ACTIONS_OFF));

        guarded(Ok(sw(true, false))).annotate(&game, &mut snap, 0, true);
        assert!(snap.actions_on);
        assert_eq!(snap.actions.state, Ok(sw(true, false)));
        assert_eq!(
            snap.actions.leave_not_ready.as_deref(),
            Some("in-game leave is switched off")
        );

        guarded(Ok(sw(false, true))).annotate(&game, &mut snap, 0, true);
        assert_eq!(
            snap.actions.leave_not_ready.as_deref(),
            Some("game reader off or not attached")
        );
        assert!(!snap.actions.leaving_by_game);
        assert_eq!(snap.actions.last_refresh, None);
    }

    #[test]
    fn a_manual_refresh_waits_out_the_spacing() {
        assert!(!too_soon(None, 0));
        assert!(too_soon(Some(0), 0));
        assert!(too_soon(Some(0), MIN_SPACING_NS - 1));
        assert!(!too_soon(Some(0), MIN_SPACING_NS));
        // The clock set back: held until it has passed the write again.
        assert!(too_soon(Some(100 * S), 50 * S));
        assert_eq!(
            too_soon_text(),
            "skipped: a refresh was tried less than 10 s ago"
        );
    }

    #[test]
    fn a_failed_write_is_served_again_after_the_spacing() {
        let mut tr = RefreshTrigger::default();
        tr.step(&set(&[A]), Some(&set(&[A])), false, 0);
        assert!(tr.step(&set(&[A, B]), Some(&set(&[A])), false, S));
        tr.failed();
        // Not before the spacing has passed.
        assert!(!tr.step(&set(&[A, B]), Some(&set(&[A])), false, 5 * S));
        assert!(tr.step(&set(&[A, B]), Some(&set(&[A])), false, 11 * S));
        // That write went through: nothing more.
        assert!(!tr.step(&set(&[A, B]), Some(&set(&[A])), false, 30 * S));
        // A newer change meanwhile is merged with the one put back.
        let mut tr = RefreshTrigger::default();
        tr.step(&set(&[A]), Some(&set(&[A])), false, 0);
        assert!(tr.step(&set(&[A, B]), Some(&set(&[A])), false, S));
        tr.failed();
        assert!(!tr.step(&set(&[A, B, C]), Some(&set(&[A])), false, 2 * S));
        assert!(tr.step(&set(&[A, B, C]), Some(&set(&[A])), false, 11 * S));
        let mut served = tr
            .serving
            .clone()
            .unwrap()
            .0
            .added
            .into_iter()
            .collect::<Vec<_>>();
        served.sort_by_key(|id| id.0);
        assert_eq!(served, [B, C]);
        // The game's list followed on its own: dropped, nothing written.
        let mut tr = RefreshTrigger::default();
        tr.step(&set(&[A]), Some(&set(&[A])), false, 0);
        assert!(tr.step(&set(&[A, B]), Some(&set(&[A])), false, S));
        tr.failed();
        assert!(!tr.step(&set(&[A, B]), Some(&set(&[A, B])), false, 11 * S));
        assert!(!tr.step(&set(&[A, B]), Some(&set(&[A])), false, 30 * S));
    }

    #[test]
    fn a_lasting_failure_is_retried_a_few_times_only() {
        let mut tr = RefreshTrigger::default();
        tr.step(&set(&[A]), Some(&set(&[A])), false, 0);
        let mut writes = 0;
        for i in 1..200 {
            if tr.step(&set(&[A, B]), Some(&set(&[A])), false, i * S) {
                writes += 1;
                tr.failed();
            }
        }
        assert_eq!(writes, 1 + usize::from(MAX_RETRIES));
    }

    #[test]
    fn a_manual_write_holds_off_the_automatic_one() {
        let mut tr = RefreshTrigger::default();
        tr.step(&set(&[A]), Some(&set(&[A])), false, 0);
        // A write by hand at 1 s, as `refresh_now` records it.
        tr.last_write = Some(S);
        assert!(!tr.step(&set(&[A, B]), Some(&set(&[A])), false, 2 * S));
        assert!(tr.step(&set(&[A, B]), Some(&set(&[A])), false, 11 * S));
    }

    #[test]
    fn switching_the_automatic_refresh_on_starts_a_new_baseline() {
        let mut tr = RefreshTrigger::default();
        tr.step(&set(&[A]), Some(&set(&[A])), false, 0);
        assert!(tr.step(&set(&[A, B]), Some(&set(&[A])), false, S));
        tr.rebase();
        // C was blocked while the refresh was off: not served.
        assert!(!tr.step(&set(&[A, B, C]), Some(&set(&[A, B])), false, 20 * S));
        assert!(!tr.step(&set(&[A, B, C]), Some(&set(&[A, B])), false, 21 * S));
        // The spacing since the last write is kept.
        let mut tr = RefreshTrigger::default();
        tr.step(&set(&[A]), Some(&set(&[A])), false, 0);
        assert!(tr.step(&set(&[A, B]), Some(&set(&[A])), false, S));
        tr.rebase();
        tr.step(&set(&[A, B]), Some(&set(&[A, B])), false, 2 * S);
        assert!(!tr.step(&set(&[A, B, C]), Some(&set(&[A, B])), false, 3 * S));
        assert!(tr.step(&set(&[A, B, C]), Some(&set(&[A, B])), false, 11 * S));
    }

    #[test]
    fn refresh_texts() {
        assert_eq!(written_text(None), "skipped: game reader not attached");
        assert_eq!(
            written_text(Some(Ok(block_refresh::Written::Done {
                before: 10.0,
                value: 299.0
            }))),
            "written"
        );
        assert_eq!(
            written_text(Some(Ok(block_refresh::Written::Skip(
                "refresh already due in 0.5 s".into()
            )))),
            "skipped: refresh already due in 0.5 s"
        );
        // Only the outer context.
        let e = anyhow::anyhow!("inner detail").context("timer write failed");
        assert_eq!(written_text(Some(Err(e))), "failed: timer write failed");
    }

    #[test]
    fn leave_texts() {
        let called = LeaveOutcome::Called {
            role: "host".into(),
            ret: Called::Returned(1),
        };
        assert_eq!(called.log_text(), "monitor: called, role host, returned 1");
        assert_eq!(
            called.view_text(),
            "through the game (role host, returned 1)"
        );
        let running = LeaveOutcome::Called {
            role: "client".into(),
            ret: Called::StillRunning,
        };
        assert_eq!(
            running.log_text(),
            "monitor: called, role client, returned ?"
        );
        let fw = LeaveOutcome::Firewall("still joining".into());
        assert_eq!(fw.log_text(), "monitor: firewall leave: still joining");
        assert_eq!(fw.view_text(), "by the firewall: still joining");
        let no = LeaveOutcome::NotLeft("not in a session".into());
        assert_eq!(no.log_text(), "monitor: not left: not in a session");
        assert_eq!(no.view_text(), "not left: not in a session");
        let gone = LeaveOutcome::Gone { ms: 1200 };
        assert_eq!(
            gone.log_text(),
            "monitor: sessions gone 1200 ms after the call"
        );
        assert_eq!(
            gone.view_text(),
            "left through the game: sessions gone 1200 ms after the call"
        );
        assert_eq!(
            LeaveOutcome::TimedOut.log_text(),
            "monitor: a session still there 45 s after the call"
        );
        assert_eq!(
            LeaveOutcome::TimedOut.view_text(),
            "through the game, but a session was still there 45 s after the call"
        );
    }

    #[test]
    fn a_reload_says_what_changed() {
        let on = sw(true, true);
        let off = sw(false, false);
        // Nothing changed: nothing said.
        assert_eq!(reloaded(&Ok(on), Ok(on)), (Ok(on), None));
        assert_eq!(
            reloaded(&Err("bad".into()), Err("bad".into())),
            (Err("bad".into()), None)
        );
        // A change.
        assert_eq!(
            reloaded(&Ok(on), Ok(sw(false, true))),
            (Ok(sw(false, true)), Some("in-game leave".into()))
        );
        assert_eq!(
            reloaded(&Ok(on), Ok(off)),
            (Ok(off), Some("nothing".into()))
        );
        // A fixed file.
        assert_eq!(
            reloaded(&Err("bad".into()), Ok(on)),
            (
                Ok(on),
                Some("automatic block refresh, in-game leave".into())
            )
        );
        // An unreadable file keeps the old switches, and says why.
        assert_eq!(
            reloaded(&Ok(sw(true, false)), Err("bad".into())),
            (
                Ok(sw(true, false)),
                Some("automatic block refresh (kept; bad)".into())
            )
        );
        assert_eq!(
            reloaded(&Err("bad".into()), Err("worse".into())),
            (Err("worse".into()), Some("off: worse".into()))
        );
    }

    #[test]
    fn the_leave_readiness_is_read_at_most_once_a_second() {
        assert!(readiness_due(None, 0));
        assert!(!readiness_due(Some(0), S - 1));
        assert!(readiness_due(Some(0), S));
        // The clock set back.
        assert!(readiness_due(Some(10 * S), 9 * S));
    }
}
