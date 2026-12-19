//! "Leave session": cut Steam's peer-to-peer traffic for a few seconds, so
//! the game drops the session, then lift the cut.
//!
//! # Why
//!
//! A firewall rule on the path carrying a session ends it: the game freezes
//! for 5–10 s, shows its normal connection error, and Steam reports no
//! session about 21 s after the rule (E7). But Steam moves a session to
//! another path within 8–11 s when one is cut (direct, then a relay), so
//! rules on the paths known at one moment miss the next path. The first
//! live attempt showed it: the standalone command cut the one
//! address Steam reported per player, a direct player was never cut, and
//! others came back on new paths.
//!
//! # Rule
//!
//! - DS3's peer-to-peer packets are sent and received by `steam.exe`
//!   ([`win::STEAM_EXE`]), not by the game. Four rules block that
//!   program's peer-to-peer traffic ([`firewall::block_program_p2p`]): all
//!   its UDP (every path of every player, known or not, relays included),
//!   and its TCP except to Steam's own service ports, so the session can't
//!   move to a direct TCP connection. The game's own connection to its
//!   server belongs to the game process and is not touched, and Steam
//!   stays signed in.
//! - Side effect while the rules are held: other peer-to-peer traffic of
//!   Steam (voice chat, Remote Play) stops too.
//! - The rules stay until Steam has reported no session, active or
//!   connecting, with any of the players for [`QUIET_NS`] (2 s), and at
//!   most [`CAP_NS`] (45 s); then they go with one delete by name.
//!   "Connecting" counts as a session so a reconnect attempt is not let
//!   through early.
//! - Leave rules have their own names ([`firewall::LEAVE_RULE_NAME`] in the
//!   monitor, [`firewall::LEAVE_CMD_RULE_NAME`] for `ds3sm-cli leave`), so
//!   removing them never lifts a block, and a monitor and the standalone
//!   command never remove each other's rules.
//! - Leftover rules of the name are removed when a [`Leaver`] is created,
//!   when it is finished and when it is dropped (an error exit), as for the
//!   enforcement rules.
//!
//! A UDP-only cut is not enough (seen live): a leave pressed
//! while the game was on a loading screen cut every UDP path, Steam moved
//! the session to a direct TCP connection about 10 s later (`tcp.rs`), and
//! the session was still there at [`CAP_NS`]. In the world the game drops
//! a frozen session before Steam gets that far, which is why the earlier
//! leaves never showed it.
//!
//! [`Leave`] is the pure state machine (times in nanoseconds, no clock);
//! [`Leaver`] puts it together with a [`Cut`], so tests use a fake.

use crate::firewall;
use crate::model::SteamId;
use crate::steam::Steam;
use crate::win;
use anyhow::{Context, Result, bail};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const MS: i128 = 1_000_000;
/// How long Steam must report no session with any of the players before
/// the rules go: a session that blinks out for one poll may come back.
pub const QUIET_NS: i128 = 2_000 * MS;
/// Longest a leave holds its rules, whatever Steam says (E7: Steam lets go
/// about 21 s after the rule).
pub const CAP_NS: i128 = 45_000 * MS;

/// One leave in progress.
///
/// Its waits count only forward time between steps: a time earlier than the
/// last step (a wall clock set back) is no progress, and the next steps count
/// from there, so [`CAP_NS`] still ends the leave and its rules never outlive
/// it. A clock set forward only ends it early. Callers should still pass a
/// monotonic value (the monitor's nanoseconds since its start).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Leave {
    started_ns: i128,
    /// The time passed to the last step (or the start).
    last_ns: i128,
    /// Forward time counted since the start.
    elapsed_ns: i128,
    /// Since when (in counted time) no session with any of the players has
    /// been seen.
    quiet_since: Option<i128>,
}

/// What one [`Leave::step`] decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaveStep {
    /// Keep the rules.
    Holding,
    /// Steam let go of every player; `ms` from the start until the last
    /// session was gone (the confirmation wait is not included).
    Done { ms: u64 },
    /// [`CAP_NS`] passed with a session still there.
    TimedOut,
}

impl Leave {
    pub fn start(t: i128) -> Self {
        Leave {
            started_ns: t,
            last_ns: t,
            elapsed_ns: 0,
            quiet_since: None,
        }
    }

    pub fn started_ns(&self) -> i128 {
        self.started_ns
    }

    /// One poll: `any_session_active` = Steam still has a session (active
    /// or connecting) with any of the players.
    pub fn step(&mut self, any_session_active: bool, t: i128) -> LeaveStep {
        self.elapsed_ns += (t - self.last_ns).max(0);
        self.last_ns = t;
        let now = self.elapsed_ns;
        if any_session_active {
            self.quiet_since = None;
        } else {
            self.quiet_since.get_or_insert(now);
        }
        if let Some(q) = self.quiet_since
            && now - q >= QUIET_NS
        {
            let ms = (q.max(0) / MS) as u64;
            return LeaveStep::Done { ms };
        }
        if now >= CAP_NS {
            LeaveStep::TimedOut
        } else {
            LeaveStep::Holding
        }
    }
}

/// What cuts the traffic: the Windows Firewall, or a fake in tests.
pub trait Cut {
    /// Start the cut (all or nothing).
    fn cut(&mut self) -> Result<()>;
    /// Lift it: remove every rule of this cut's name; false if there were
    /// none.
    fn clear(&mut self) -> bool;
}

/// The real cut: the peer-to-peer traffic of the running `steam.exe` (UDP,
/// and TCP except to Steam's own service ports), under one rule name.
pub struct SteamP2p(pub &'static str);

impl Cut for SteamP2p {
    fn cut(&mut self) -> Result<()> {
        let pid = win::find_process(win::STEAM_EXE).context("Steam isn't running")?;
        let program = win::process_path(pid).context("reading the path of steam.exe")?;
        firewall::block_program_p2p(self.0, &program)
    }
    fn clear(&mut self) -> bool {
        firewall::remove_all_named(self.0)
    }
}

/// A [`Leave`] and the cut it holds.
pub struct Leaver<C: Cut = SteamP2p> {
    fw: C,
    run: Option<Leave>,
    /// A rule may be in force: `finish` then deletes by name.
    touched: bool,
}

impl<C: Cut> Leaver<C> {
    /// Ready to leave; removes rules of this name an earlier run left
    /// behind. Returns whether there were leftovers.
    pub fn new(mut fw: C) -> (Self, bool) {
        let leftovers = fw.clear();
        (
            Leaver {
                fw,
                run: None,
                touched: false,
            },
            leftovers,
        )
    }

    /// The leave in progress, if any.
    pub fn running(&self) -> Option<&Leave> {
        self.run.as_ref()
    }

    /// Start a leave. `None` (nothing done) while one is running; otherwise
    /// whether the cut went in. When it did not, no leave starts and
    /// nothing is left behind.
    pub fn begin(&mut self, t: i128) -> Option<Result<(), String>> {
        if self.run.is_some() {
            return None;
        }
        self.touched = true;
        match self.fw.cut() {
            Ok(()) => {
                self.run = Some(Leave::start(t));
                Some(Ok(()))
            }
            Err(e) => {
                self.finish();
                Some(Err(format!("{e:#}")))
            }
        }
    }

    /// One poll of the leave in progress (`None` when there is none). When
    /// it ends, the rules go.
    pub fn poll(&mut self, any_session_active: bool, t: i128) -> Option<LeaveStep> {
        let step = self.run.as_mut()?.step(any_session_active, t);
        if step != LeaveStep::Holding {
            self.finish();
        }
        Some(step)
    }

    /// Lift the cut (the leave ended, or the program is stopping). Safe to
    /// call twice.
    pub fn finish(&mut self) {
        self.run = None;
        if self.touched {
            self.fw.clear();
            self.touched = false;
        }
    }
}

impl<C: Cut> Drop for Leaver<C> {
    /// An error exit skips the normal `finish`; this keeps the promise that
    /// no leave rule outlives the program.
    fn drop(&mut self) {
        self.finish();
    }
}

/// How often the standalone command asks Steam about the sessions.
const POLL: Duration = Duration::from_millis(100);

/// `ds3sm-cli leave`: leave the current session without the monitor. Needs an
/// elevated terminal. Prints player names and counts, never an address.
pub fn run() -> Result<()> {
    if !win::is_admin() {
        bail!(
            "`ds3sm-cli leave` adds Windows Firewall rules for a few seconds, so it needs an elevated (administrator) terminal"
        );
    }
    // Declared first, so it is dropped last: once the rules are gone, on
    // every exit path, a console close may end the process.
    let _cleanup = win::CleanupGuard;
    let stop = Arc::new(AtomicBool::new(false));
    {
        let stop = Arc::clone(&stop);
        ctrlc::set_handler(move || stop.store(true, Ordering::SeqCst))
            .context("installing Ctrl+C handler")?;
    }
    win::stop_on_console_close(Arc::clone(&stop))
        .context("installing the console close handler")?;
    let (mut leaver, leftovers) = Leaver::new(SteamP2p(firewall::LEAVE_CMD_RULE_NAME));
    if leftovers {
        println!(
            "removed leftover {} rules from an earlier run",
            firewall::LEAVE_CMD_RULE_NAME
        );
    }

    let mut steam = Steam::init()?;
    steam.run_callbacks();
    let (peers, _) = steam.active_peers_with(&steam.blocked_list());
    if peers.is_empty() {
        println!("no active session: nothing to leave");
        return Ok(());
    }
    let ids: Vec<SteamId> = peers.iter().map(|(id, _)| *id).collect();
    let names: Vec<String> = ids
        .iter()
        .map(|id| steam.persona(*id).unwrap_or_else(|| id.to_string()))
        .collect();
    println!(
        "leaving: cutting Steam's peer-to-peer traffic for {} player(s) ({})",
        ids.len(),
        names.join(", ")
    );

    let t0 = Instant::now();
    let ns = || t0.elapsed().as_nanos() as i128;
    if let Some(Err(e)) = leaver.begin(ns()) {
        bail!("the firewall rules could not be added: {e}");
    }
    let outcome = loop {
        if stop.load(Ordering::SeqCst) {
            break None;
        }
        steam.run_callbacks();
        let any = ids.iter().any(|id| {
            steam
                .p2p_state(*id)
                .is_some_and(|s| s.active || s.connecting)
        });
        match leaver.poll(any, ns()) {
            Some(LeaveStep::Holding) => std::thread::sleep(POLL),
            other => break other,
        }
    };
    leaver.finish();
    let held = t0.elapsed().as_secs_f64();
    match outcome {
        Some(LeaveStep::Done { ms }) => println!(
            "left: Steam dropped every player after {:.1} s; rules removed after {held:.1} s",
            ms as f64 / 1e3
        ),
        Some(LeaveStep::TimedOut) => println!(
            "Steam still had a session after {} s: rules removed anyway",
            CAP_NS / 1_000_000_000
        ),
        _ => println!("stopped after {held:.1} s; rules removed"),
    }
    Ok(())
}

/// The status line while a leave runs: through the game's own leave
/// function (`by_game`, builds with the actions) or by cutting Steam's
/// traffic. One shape for both, `t` and `l.since_ns` on the same clock.
pub fn status_line(l: &crate::view::LeaveView, t: i128, by_game: bool) -> String {
    let (secs, n, cap) = (
        (t - l.since_ns) / 1_000_000_000,
        l.peers.len(),
        CAP_NS / 1_000_000_000,
    );
    if by_game {
        format!(
            "leaving session... the game's leave function was called {secs} s ago; waiting for Steam to drop {n} player(s) (at most {cap} s)"
        )
    } else {
        format!(
            "leaving session... Steam's peer-to-peer traffic cut ({n} player(s)) for {secs} s; it comes back once Steam drops them (at most {cap} s)"
        )
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    const S: i128 = 1_000_000_000;

    /// A cut that only records what was asked of it.
    #[derive(Clone, Default)]
    pub struct FakeCut {
        pub log: Rc<RefCell<Vec<&'static str>>>,
        pub fail: Rc<RefCell<bool>>,
    }

    impl Cut for FakeCut {
        fn cut(&mut self) -> Result<()> {
            self.log.borrow_mut().push("cut");
            if *self.fail.borrow() {
                bail!("refused");
            }
            Ok(())
        }
        fn clear(&mut self) -> bool {
            self.log.borrow_mut().push("clear");
            false
        }
    }

    #[test]
    fn done_after_two_quiet_seconds() {
        let mut l = Leave::start(0);
        assert_eq!(l.step(true, S), LeaveStep::Holding);
        // Gone at 21 s; confirmed 2 s later; the time reported is 21 s.
        assert_eq!(l.step(false, 21 * S), LeaveStep::Holding);
        assert_eq!(l.step(false, 22 * S), LeaveStep::Holding);
        assert_eq!(l.step(false, 23 * S), LeaveStep::Done { ms: 21_000 });
    }

    #[test]
    fn a_session_coming_back_restarts_the_wait() {
        let mut l = Leave::start(0);
        assert_eq!(l.step(false, S), LeaveStep::Holding);
        assert_eq!(l.step(true, 2 * S), LeaveStep::Holding);
        assert_eq!(l.step(false, 3 * S), LeaveStep::Holding);
        assert_eq!(l.step(false, 5 * S), LeaveStep::Done { ms: 3_000 });
    }

    #[test]
    fn times_out_at_the_cap() {
        let mut l = Leave::start(10 * S);
        assert_eq!(l.step(true, 54 * S), LeaveStep::Holding);
        assert_eq!(l.step(true, 55 * S), LeaveStep::TimedOut);
    }

    /// A clock set back mid-leave is no progress, but the cap still comes
    /// after 45 s of forward time; a quiet wait is not cut short by it.
    #[test]
    fn a_clock_set_back_still_times_out() {
        let hour = 3_600 * S;
        let mut l = Leave::start(hour);
        assert_eq!(l.step(true, hour + 10 * S), LeaveStep::Holding);
        // Set back by an hour: 10 s counted so far.
        assert_eq!(l.step(true, 11 * S), LeaveStep::Holding);
        assert_eq!(l.step(true, 45 * S), LeaveStep::Holding); // 44 s
        assert_eq!(l.step(true, 46 * S), LeaveStep::TimedOut); // 45 s
        let mut l = Leave::start(hour);
        assert_eq!(l.step(false, hour + S), LeaveStep::Holding);
        assert_eq!(l.step(false, 0), LeaveStep::Holding);
        assert_eq!(l.step(false, S), LeaveStep::Holding);
        assert_eq!(l.step(false, 2 * S), LeaveStep::Done { ms: 1_000 });
    }

    #[test]
    fn the_cut_goes_in_once_and_out_by_name() {
        let fake = FakeCut::default();
        let (mut lv, _) = Leaver::new(fake.clone());
        assert_eq!(lv.begin(0), Some(Ok(())));
        assert!(lv.running().is_some());
        // A second request while one runs does nothing.
        assert!(lv.begin(S).is_none());
        assert_eq!(lv.poll(false, S), Some(LeaveStep::Holding));
        assert_eq!(lv.poll(false, 3 * S), Some(LeaveStep::Done { ms: 1_000 }));
        assert!(lv.running().is_none());
        assert_eq!(lv.poll(false, 4 * S), None);
        assert_eq!(*fake.log.borrow(), vec!["clear", "cut", "clear"]);
    }

    #[test]
    fn a_timeout_and_a_drop_lift_the_cut() {
        let fake = FakeCut::default();
        {
            let (mut lv, _) = Leaver::new(fake.clone());
            lv.begin(0);
            assert_eq!(lv.poll(true, 45 * S), Some(LeaveStep::TimedOut));
            lv.begin(46 * S);
            // Dropped mid-leave (an error exit).
        }
        let log = fake.log.borrow();
        assert_eq!(log.iter().filter(|l| **l == "clear").count(), 3);
        assert_eq!(log.last().copied(), Some("clear"));
    }

    #[test]
    fn the_status_line_says_which_way_the_leave_goes() {
        let l = crate::view::LeaveView {
            since_ns: 2 * S,
            peers: Vec::new(),
        };
        assert_eq!(
            status_line(&l, 12 * S, true),
            "leaving session... the game's leave function was called 10 s ago; waiting for Steam to drop 0 player(s) (at most 45 s)"
        );
        assert_eq!(
            status_line(&l, 12 * S, false),
            "leaving session... Steam's peer-to-peer traffic cut (0 player(s)) for 10 s; it comes back once Steam drops them (at most 45 s)"
        );
    }

    #[test]
    fn a_failed_cut_starts_no_leave_and_leaves_nothing() {
        let fake = FakeCut::default();
        *fake.fail.borrow_mut() = true;
        let (mut lv, _) = Leaver::new(fake.clone());
        assert!(matches!(lv.begin(0), Some(Err(_))));
        assert!(lv.running().is_none());
        assert_eq!(*fake.log.borrow(), vec!["clear", "cut", "clear"]);
    }
}
