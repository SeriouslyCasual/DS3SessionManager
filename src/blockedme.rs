//! "Probably blocked you": players whose sessions with this account keep
//! failing at once.
//!
//! # Why
//!
//! Steam never says who has blocked this account. When the player invades
//! (or is summoned by) someone who blocked them, the host's game closes the
//! P2P session 2–3 s after it forms (E7), and matchmaking may keep
//! retrying the same host, wasting time. Repeated short failed sessions with
//! one player are the visible trace of that block. Once a player is
//! **marked**, the caller can block them back for the rest of the run.
//!
//! In a live test on one LAN (so no firewall rule could be added), the rule
//! marked the blocking host 14 s after the first attempt; attempts came
//! every 10–15 s, each 3–4 s connecting and under 1 s active. They only
//! stopped once the host was blocked back on Steam and the game noticed,
//! about 4 min later; after that no session was opened at all. Whether a
//! firewall block-back shortens an attempt is not measured yet.
//!
//! Later attempts may also be refused before any P2P session forms (E7);
//! those never reach this module, so a mark rests on the attempts that did
//! open a session.
//!
//! # Rule
//!
//! A session is a **failed attempt** when, at its end, all three hold:
//! - it lasted at most [`Rules::short_ns`];
//! - no game-rate traffic was seen on it;
//! - the optional hook did not see the player in the game (`Some(true)`
//!   counts against failure; `None`, nothing to say, falls back to traffic
//!   only).
//!
//! Anything else is a **success**, which clears the player's attempts and
//! mark. [`Rules::attempts`] failed attempts, each at most
//! [`Rules::window_ns`] after the previous one, mark the player. A session
//! the monitor itself cut ([`Outcome::CutByUs`]) is neither: it says nothing
//! about the other side.
//!
//! The module is pure: no clock, no I/O. The caller passes times in
//! nanoseconds (`i128`, as elsewhere in the crate). Memory stays bounded by
//! pruning inside the calls: an unmarked record is dropped once its last
//! attempt is older than the window. Marks stay until cleared.
//!
//! The monitor feeds it (`monitor/blocked_me.rs`): when a session starts
//! and ends, and with what outcome, is decided there.

use crate::model::SteamId;
use std::collections::HashMap;

const SEC: i128 = 1_000_000_000;

/// Thresholds. First guesses, to be tuned after a live test.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rules {
    /// A session at most this long can be a failed attempt (5 s; the game's
    /// block check closes it after 2–3 s).
    pub short_ns: i128,
    /// Failed attempts needed for a mark (2).
    pub attempts: u32,
    /// Attempts further apart than this do not add up (10 min).
    pub window_ns: i128,
}

impl Default for Rules {
    fn default() -> Self {
        Rules {
            short_ns: 5 * SEC,
            attempts: 2,
            window_ns: 600 * SEC,
        }
    }
}

/// How a session ended, as the caller observed it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The session ended on its own (or on the other side).
    Seen {
        /// Game-rate traffic was seen at any point of the session.
        saw_game_traffic: bool,
        /// The optional hook saw the player in the game at any point; `None`
        /// when it has nothing to say.
        held_game_slot: Option<bool>,
    },
    /// The monitor cut it because the player is already marked or blocked.
    /// Counts as nothing and leaves the record untouched.
    CutByUs,
}

/// A kept mark: for display, for saving, and for [`Tracker::restore`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mark {
    /// Failed attempts counted so far (keeps rising after the mark).
    pub attempts: u32,
    /// End time of the first counted attempt.
    pub first_ns: i128,
    /// End time of the latest counted attempt.
    pub last_ns: i128,
}

/// What a [`Tracker::session_ended`] call changed, for the event log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    /// One more failed attempt; the player is not newly marked. Also
    /// reported for attempts on an already marked player
    /// ([`Tracker::marked`] tells them apart).
    Attempt { count: u32 },
    /// The count reached the threshold. Emitted once per mark.
    Marked {
        attempts: u32,
        first_ns: i128,
        last_ns: i128,
    },
    /// A success after attempts or a mark: both are gone.
    Cleared,
}

impl Change {
    /// The event kind, as the monitor logs it.
    pub fn kind(&self) -> &'static str {
        match self {
            Change::Attempt { .. } => "blocked_me_attempt",
            Change::Marked { .. } => "blocked_me_marked",
            Change::Cleared => "blocked_me_cleared",
        }
    }

    /// Short `key value` detail: the Steam ID and counts, nothing else.
    pub fn log_detail(&self, id: SteamId) -> String {
        match self {
            Change::Attempt { count } => format!("id {id} attempts {count}"),
            Change::Marked { attempts, .. } => format!("id {id} attempts {attempts} marked"),
            Change::Cleared => format!("id {id} cleared"),
        }
    }
}

/// One player's record.
#[derive(Clone, Copy, Debug, Default)]
struct Entry {
    /// Start of the session still open, if any. Never judged while open.
    open_ns: Option<i128>,
    /// Failed attempts in the current chain (0 = none).
    attempts: u32,
    first_ns: i128,
    last_ns: i128,
    marked: bool,
}

impl Entry {
    /// Nothing left worth keeping.
    fn is_empty(&self) -> bool {
        self.open_ns.is_none() && self.attempts == 0 && !self.marked
    }
}

/// Failed-attempt counts and marks per player, for one run.
#[derive(Debug, Default)]
pub struct Tracker {
    rules: Rules,
    players: HashMap<SteamId, Entry>,
}

impl Tracker {
    pub fn new(rules: Rules) -> Self {
        Tracker {
            rules,
            players: HashMap::new(),
        }
    }

    /// A P2P session with `id` is open at `t`. Repeated calls while it stays
    /// open keep the first start, so the caller may report it every poll.
    pub fn session_started(&mut self, id: SteamId, t: i128) {
        self.prune(t);
        let e = self.players.entry(id).or_default();
        e.open_ns.get_or_insert(t);
    }

    /// The session with `id` ended at `t`. An end without a known start
    /// (never reported, or already ended) can't be judged and changes
    /// nothing.
    pub fn session_ended(&mut self, id: SteamId, t: i128, outcome: Outcome) -> Option<Change> {
        self.prune(t);
        let rules = self.rules;
        let e = self.players.get_mut(&id)?;
        let start = e.open_ns.take()?;

        let change = match outcome {
            Outcome::CutByUs => None,
            Outcome::Seen {
                saw_game_traffic,
                held_game_slot,
            } => {
                let short = t - start <= rules.short_ns;
                if short && !saw_game_traffic && held_game_slot != Some(true) {
                    Some(record_attempt(e, t, rules))
                } else if e.attempts > 0 || e.marked {
                    *e = Entry::default();
                    Some(Change::Cleared)
                } else {
                    None
                }
            }
        };
        if e.is_empty() {
            self.players.remove(&id);
        }
        change
    }

    /// Is `id` marked as probably having blocked this account?
    pub fn marked(&self, id: SteamId) -> bool {
        self.players.get(&id).is_some_and(|e| e.marked)
    }

    /// Every mark, in no particular order.
    pub fn marks(&self) -> impl Iterator<Item = (SteamId, Mark)> + '_ {
        self.players
            .iter()
            .filter(|(_, e)| e.marked)
            .map(|(id, e)| {
                let m = Mark {
                    attempts: e.attempts,
                    first_ns: e.first_ns,
                    last_ns: e.last_ns,
                };
                (*id, m)
            })
    }

    /// Load a kept mark (at start). An open session record is kept.
    pub fn restore(&mut self, id: SteamId, m: Mark) {
        let e = self.players.entry(id).or_default();
        e.attempts = m.attempts;
        e.first_ns = m.first_ns;
        e.last_ns = m.last_ns;
        e.marked = true;
    }

    /// Forget `id`'s attempts and mark (the user's "clear"). An open session
    /// is still judged when it ends. True if there was something to clear.
    // Only the tests clear one player; the monitor clears all.
    #[cfg(test)]
    pub fn clear(&mut self, id: SteamId) -> bool {
        let Some(e) = self.players.get_mut(&id) else {
            return false;
        };
        let had = e.attempts > 0 || e.marked;
        *e = Entry {
            open_ns: e.open_ns,
            ..Entry::default()
        };
        if e.is_empty() {
            self.players.remove(&id);
        }
        had
    }

    /// Forget every player's attempts and mark (the user's "clear all");
    /// open sessions are still judged when they end.
    pub fn clear_all(&mut self) {
        self.players.retain(|_, e| {
            *e = Entry {
                open_ns: e.open_ns,
                ..Entry::default()
            };
            !e.is_empty()
        });
    }

    /// Drop unmarked attempt records whose last attempt is older than the
    /// window: they can no longer add up. Open sessions and marks stay. A
    /// linear pass; the map holds only recent and live players.
    fn prune(&mut self, t: i128) {
        let window = self.rules.window_ns;
        self.players.retain(|_, e| {
            if !e.marked && e.attempts > 0 && t - e.last_ns > window {
                e.attempts = 0;
            }
            !e.is_empty()
        });
    }
}

/// Count one failed attempt ending at `t`.
fn record_attempt(e: &mut Entry, t: i128, rules: Rules) -> Change {
    // A chain too old to add up starts over (a mark keeps its chain).
    if !e.marked && e.attempts > 0 && t - e.last_ns > rules.window_ns {
        e.attempts = 0;
    }
    if e.attempts == 0 {
        e.first_ns = t;
    }
    e.attempts = e.attempts.saturating_add(1);
    e.last_ns = t;
    if !e.marked && e.attempts >= rules.attempts {
        e.marked = true;
        return Change::Marked {
            attempts: e.attempts,
            first_ns: e.first_ns,
            last_ns: e.last_ns,
        };
    }
    Change::Attempt { count: e.attempts }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: SteamId = SteamId(76_561_190_000_000_001);
    const B: SteamId = SteamId(76_561_190_000_000_002);

    const FAIL: Outcome = Outcome::Seen {
        saw_game_traffic: false,
        held_game_slot: Some(false),
    };

    fn s(x: i128) -> i128 {
        x * SEC
    }

    /// One session of `len` seconds starting at `at` seconds.
    fn session(tr: &mut Tracker, id: SteamId, at: i128, len: i128, o: Outcome) -> Option<Change> {
        tr.session_started(id, s(at));
        tr.session_ended(id, s(at + len), o)
    }

    #[test]
    fn one_attempt_does_not_mark() {
        let mut tr = Tracker::default();
        assert_eq!(
            session(&mut tr, A, 0, 3, FAIL),
            Some(Change::Attempt { count: 1 })
        );
        assert!(!tr.marked(A));
        assert_eq!(tr.marks().count(), 0);
    }

    #[test]
    fn two_attempts_mark_once_and_a_third_keeps_it() {
        let mut tr = Tracker::default();
        session(&mut tr, A, 0, 3, FAIL);
        assert_eq!(
            session(&mut tr, A, 30, 2, FAIL),
            Some(Change::Marked {
                attempts: 2,
                first_ns: s(3),
                last_ns: s(32)
            })
        );
        assert!(tr.marked(A));
        // The third attempt counts but does not re-fire the mark.
        assert_eq!(
            session(&mut tr, A, 60, 2, FAIL),
            Some(Change::Attempt { count: 3 })
        );
        assert!(tr.marked(A));
        let marks: Vec<_> = tr.marks().collect();
        assert_eq!(
            marks,
            vec![(
                A,
                Mark {
                    attempts: 3,
                    first_ns: s(3),
                    last_ns: s(62)
                }
            )]
        );
    }

    #[test]
    fn attempts_outside_the_window_do_not_add_up() {
        let mut tr = Tracker::default();
        session(&mut tr, A, 0, 3, FAIL);
        // 10 min + 1 s after the first attempt ended.
        let r = session(&mut tr, A, 603, 1, FAIL);
        assert_eq!(r, Some(Change::Attempt { count: 1 }));
        assert!(!tr.marked(A));
        // Inside the window of the new chain: marks.
        let r = session(&mut tr, A, 700, 1, FAIL);
        assert!(matches!(r, Some(Change::Marked { attempts: 2, .. })));
    }

    #[test]
    fn long_session_clears() {
        let mut tr = Tracker::default();
        session(&mut tr, A, 0, 3, FAIL);
        session(&mut tr, A, 10, 3, FAIL);
        assert!(tr.marked(A));
        assert_eq!(session(&mut tr, A, 20, 6, FAIL), Some(Change::Cleared));
        assert!(!tr.marked(A));
        // A success with nothing to clear reports nothing.
        assert_eq!(session(&mut tr, A, 40, 60, FAIL), None);
        // The count starts over.
        assert_eq!(
            session(&mut tr, A, 200, 1, FAIL),
            Some(Change::Attempt { count: 1 })
        );
    }

    #[test]
    fn exactly_short_is_still_a_failure() {
        let mut tr = Tracker::default();
        assert_eq!(
            session(&mut tr, A, 0, 5, FAIL),
            Some(Change::Attempt { count: 1 })
        );
    }

    #[test]
    fn short_with_traffic_or_slot_is_a_success() {
        let mut tr = Tracker::default();
        session(&mut tr, A, 0, 2, FAIL);
        let traffic = Outcome::Seen {
            saw_game_traffic: true,
            held_game_slot: Some(false),
        };
        assert_eq!(session(&mut tr, A, 10, 2, traffic), Some(Change::Cleared));

        session(&mut tr, B, 0, 2, FAIL);
        let slot = Outcome::Seen {
            saw_game_traffic: false,
            held_game_slot: Some(true),
        };
        assert_eq!(session(&mut tr, B, 10, 2, slot), Some(Change::Cleared));
    }

    #[test]
    fn no_game_reader_falls_back_to_traffic() {
        let mut tr = Tracker::default();
        let quiet = Outcome::Seen {
            saw_game_traffic: false,
            held_game_slot: None,
        };
        let busy = Outcome::Seen {
            saw_game_traffic: true,
            held_game_slot: None,
        };
        assert_eq!(
            session(&mut tr, A, 0, 2, quiet),
            Some(Change::Attempt { count: 1 })
        );
        assert_eq!(session(&mut tr, A, 10, 2, busy), Some(Change::Cleared));
    }

    #[test]
    fn cut_by_us_changes_nothing() {
        let mut tr = Tracker::default();
        session(&mut tr, A, 0, 2, FAIL);
        session(&mut tr, A, 10, 2, FAIL);
        let before: Vec<_> = tr.marks().collect();
        // Short or long, a cut neither counts nor clears.
        assert_eq!(session(&mut tr, A, 20, 1, Outcome::CutByUs), None);
        assert_eq!(session(&mut tr, A, 30, 60, Outcome::CutByUs), None);
        assert_eq!(tr.marks().collect::<Vec<_>>(), before);
        // Unmarked: a cut does not add an attempt either.
        session(&mut tr, B, 0, 2, FAIL);
        assert_eq!(session(&mut tr, B, 10, 1, Outcome::CutByUs), None);
        assert_eq!(
            session(&mut tr, B, 20, 1, FAIL),
            Some(Change::Marked {
                attempts: 2,
                first_ns: s(2),
                last_ns: s(21)
            })
        );
    }

    #[test]
    fn open_session_is_not_judged_and_keeps_its_first_start() {
        let mut tr = Tracker::default();
        tr.session_started(A, s(0));
        tr.session_started(A, s(4)); // reported again next poll
        // 6 s from the first start: long, so a success with nothing to clear.
        assert_eq!(tr.session_ended(A, s(6), FAIL), None);
        // An end without a start changes nothing.
        assert_eq!(tr.session_ended(A, s(7), FAIL), None);
        assert_eq!(tr.session_ended(B, s(7), FAIL), None);
        assert!(tr.players.is_empty());
    }

    #[test]
    fn clear_clear_all_and_restore() {
        let mut tr = Tracker::default();
        session(&mut tr, A, 0, 2, FAIL);
        session(&mut tr, A, 10, 2, FAIL);
        assert!(tr.clear(A));
        assert!(!tr.marked(A));
        assert!(!tr.clear(A));

        let m = Mark {
            attempts: 4,
            first_ns: s(1),
            last_ns: s(2),
        };
        tr.restore(A, m);
        tr.restore(B, m);
        assert!(tr.marked(A) && tr.marked(B));
        // A restored mark survives the window.
        tr.session_started(A, s(10_000));
        assert!(tr.marked(A));
        // clear_all keeps the open session, which is then judged afresh.
        tr.clear_all();
        assert_eq!(tr.marks().count(), 0);
        assert_eq!(
            tr.session_ended(A, s(10_002), FAIL),
            Some(Change::Attempt { count: 1 })
        );
    }

    #[test]
    fn pruning_bounds_the_map() {
        let mut tr = Tracker::default();
        for i in 0..1000 {
            session(&mut tr, SteamId(76_561_190_000_100_000 + i), 0, 2, FAIL);
        }
        assert_eq!(tr.players.len(), 1000);
        // One call after the window drops every unmarked record.
        session(&mut tr, A, 700, 2, FAIL);
        assert_eq!(tr.players.len(), 1);
        // Marks are never pruned.
        session(&mut tr, A, 710, 2, FAIL);
        session(&mut tr, B, 2000, 2, FAIL);
        assert!(tr.marked(A));
        assert_eq!(tr.players.len(), 2);
    }

    #[test]
    fn log_detail_has_only_id_and_counts() {
        assert_eq!(
            Change::Attempt { count: 1 }.log_detail(A),
            "id 76561190000000001 attempts 1"
        );
        let m = Change::Marked {
            attempts: 2,
            first_ns: 1,
            last_ns: 2,
        };
        assert_eq!(m.log_detail(A), "id 76561190000000001 attempts 2 marked");
        assert_eq!(m.kind(), "blocked_me_marked");
        assert_eq!(
            Change::Cleared.log_detail(A),
            "id 76561190000000001 cleared"
        );
    }
}
