//! Temporary blocks: a Steam block that ds3sm keeps track of, so the user
//! remembers to remove it later.
//!
//! # Why
//!
//! Steam offers programs no way to block or unblock an account; they can
//! only read the block list. Dark Souls III sets its own list to Steam's
//! block list at each refresh, every 5 minutes. So a block reaches the game
//! up to 5 minutes after it is set on Steam, and stops up to 5 minutes after
//! it is removed there: the Steam block must stay for as long as the block
//! is wanted. ds3sm opens the player's Steam profile, the user blocks there,
//! and ds3sm follows the block and reminds the user that it is still on
//! Steam until it is removed (or kept for good).
//!
//! # States
//!
//! - [`State::Requested`]: the user asked and the profile was opened; waiting
//!   for the account to appear in Steam's block list. Dropped without a
//!   message after [`REQUEST_TIMEOUT_NS`] (10 min) if it never does.
//! - [`State::OnSteam`]: in Steam's block list; waiting for the game.
//! - [`State::Active`]: in force in the game. Known directly when the caller
//!   knows the game's own list (`Some(set)` in [`Tracker::step`]); otherwise
//!   assumed active one refresh period after it was first seen on Steam
//!   ([`GAME_PICKUP_NS`], 5 min 10 s). Entering it emits one
//!   [`Change::Active`].
//!
//! An `OnSteam` or `Active` account that is no longer in Steam's block list
//! is done ([`Change::Done`]) and dropped. An account already in Steam's
//! list when requested starts as `OnSteam`. An account on ds3sm's own
//! (permanent) block list can still be requested: the two lists are
//! independent.
//!
//! The module is pure: no clock, no I/O. Times are nanoseconds (`i128`, as
//! elsewhere in the crate) passed in by the caller. The monitor drives it
//! (`monitor/temp_block.rs`); the player history keeps it across runs.

use crate::model::SteamId;
use std::collections::{BTreeMap, HashSet};

const SEC: i128 = 1_000_000_000;

/// A request that never shows up in Steam's block list is dropped after
/// this long.
pub const REQUEST_TIMEOUT_NS: i128 = 600 * SEC;
/// When the game's list is unknown: how long after a block is first
/// seen on Steam it is assumed active in the game (one refresh period,
/// 5 min, plus 10 s).
pub const GAME_PICKUP_NS: i128 = 310 * SEC;
/// How long Steam's block list must read empty before the monitor believes
/// it (Steam starting or offline reads the same): before every temporary
/// block is taken as removed (`monitor/temp_block.rs`), and before an empty
/// list counts as a change of the block list elsewhere in the monitor.
pub const EMPTY_CONFIRM_NS: i128 = 90 * SEC;

/// The reminder while `n` temporary blocks are still on Steam (`None` for
/// none): printed when the monitor stops and by `ds3sm-cli block review`.
pub fn still_on_steam_line(n: usize) -> Option<String> {
    (n > 0).then(|| {
        format!(
            "{n} temporary block(s) still on Steam: Steam blocks you marked as temporary. \
             Remove them on Steam when you no longer want them \
             (`ds3sm-cli block review --open` opens Steam's blocked list; \
             `ds3sm-cli block keep <who>` makes one permanent)"
        )
    })
}

/// Where a temporary block is, with the time it got there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Asked for at `since`; not in Steam's block list yet.
    Requested { since: i128 },
    /// First seen in Steam's block list at `seen`.
    OnSteam { seen: i128 },
    /// In force in the game since `since`.
    Active { since: i128 },
}

/// [`State`] without its time, for display and storage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Requested,
    OnSteam,
    Active,
}

impl State {
    pub fn stage(&self) -> Stage {
        match self {
            State::Requested { .. } => Stage::Requested,
            State::OnSteam { .. } => Stage::OnSteam,
            State::Active { .. } => Stage::Active,
        }
    }

    /// The time the block reached this state.
    pub fn since_ns(&self) -> i128 {
        match *self {
            State::Requested { since }
            | State::OnSteam { seen: since }
            | State::Active { since } => since,
        }
    }

    /// Rebuild a state from its stage and time.
    pub fn from_stage(stage: Stage, at: i128) -> Self {
        match stage {
            Stage::Requested => State::Requested { since: at },
            Stage::OnSteam => State::OnSteam { seen: at },
            Stage::Active => State::Active { since: at },
        }
    }
}

impl Stage {
    /// The name stored in the player history.
    pub fn as_str(self) -> &'static str {
        match self {
            Stage::Requested => "requested",
            Stage::OnSteam => "on_steam",
            Stage::Active => "active",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "requested" => Some(Stage::Requested),
            "on_steam" => Some(Stage::OnSteam),
            "active" => Some(Stage::Active),
            _ => None,
        }
    }

    /// Plain words for the user.
    pub fn describe(self) -> &'static str {
        match self {
            Stage::Requested => "waiting for you to block on Steam",
            Stage::OnSteam => "blocked on Steam, waiting for the game",
            Stage::Active => "active in the game",
        }
    }
}

/// What a call changed, for the event log and the history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    /// Recorded, not yet in Steam's block list.
    Requested,
    /// Now in Steam's block list.
    OnSteam,
    /// In force in the game. `by_game`: seen in the game's own list (else
    /// assumed from the time).
    Active { by_game: bool },
    /// No longer in Steam's block list; dropped. `reached_game`: it was
    /// `Active` first (else it was removed before the game had it).
    Done { reached_game: bool },
    /// Never appeared in Steam's block list; dropped.
    Expired,
}

impl Change {
    /// The event kind, as the monitor logs it.
    pub fn kind(&self) -> &'static str {
        match self {
            Change::Requested => "temp_block_requested",
            Change::OnSteam => "temp_block_on_steam",
            Change::Active { .. } => "temp_block_active",
            Change::Done { .. } => "temp_block_done",
            Change::Expired => "temp_block_expired",
        }
    }

    /// The event detail: the Steam ID, and how for `Active` and `Done`.
    pub fn log_detail(&self, id: SteamId) -> String {
        match self {
            Change::Active { by_game: true } => format!("{id} game"),
            Change::Active { by_game: false } => format!("{id} timer"),
            Change::Done {
                reached_game: false,
            } => format!("{id} before_game"),
            _ => id.to_string(),
        }
    }

    /// Whether the account is gone from the tracker after this change.
    pub fn removes(&self) -> bool {
        matches!(self, Change::Done { .. } | Change::Expired)
    }
}

/// One temporary block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub state: State,
    /// The user's reason (may be empty).
    pub reason: String,
}

/// Every temporary block, by Steam ID (ordered, so output is stable).
#[derive(Debug, Default)]
pub struct Tracker {
    entries: BTreeMap<SteamId, Entry>,
}

impl Tracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// The user asks for a temporary block of `id` at `now`. `on_steam`: the
    /// account is already in Steam's block list. Returns the change, or
    /// `None` when the account is already on Steam or active here (only a
    /// non-empty reason is updated then). Asking again while `Requested`
    /// restarts the wait.
    pub fn request(
        &mut self,
        id: SteamId,
        now: i128,
        on_steam: bool,
        reason: &str,
    ) -> Option<Change> {
        let (state, change) = if on_steam {
            (State::OnSteam { seen: now }, Change::OnSteam)
        } else {
            (State::Requested { since: now }, Change::Requested)
        };
        match self.entries.get_mut(&id) {
            Some(e) if e.state.stage() != Stage::Requested => {
                if !reason.is_empty() {
                    e.reason = reason.to_string();
                }
                None
            }
            Some(e) => {
                e.state = state;
                if !reason.is_empty() {
                    e.reason = reason.to_string();
                }
                Some(change)
            }
            None => {
                self.entries.insert(
                    id,
                    Entry {
                        state,
                        reason: reason.to_string(),
                    },
                );
                Some(change)
            }
        }
    }

    /// Put back a block kept from an earlier run, as it was.
    pub fn restore(&mut self, id: SteamId, state: State, reason: &str) {
        self.entries.insert(
            id,
            Entry {
                state,
                reason: reason.to_string(),
            },
        );
    }

    /// Drop `id` without a change (its record was removed elsewhere, as by
    /// `ds3sm-cli block keep`). True if it was tracked.
    pub fn forget(&mut self, id: SteamId) -> bool {
        self.entries.remove(&id).is_some()
    }

    pub fn get(&self, id: SteamId) -> Option<&Entry> {
        self.entries.get(&id)
    }

    pub fn iter(&self) -> impl Iterator<Item = (SteamId, &Entry)> {
        self.entries.iter().map(|(id, e)| (*id, e))
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// How many blocks are still in Steam's block list (`OnSteam` or
    /// `Active`).
    pub fn on_steam(&self) -> usize {
        self.entries
            .values()
            .filter(|e| e.state.stage() != Stage::Requested)
            .count()
    }

    /// Advance every block at `now`. `steam_blocked`: Steam's block list.
    /// `game_blocked`: the accounts the game itself blocks, when the caller
    /// can tell (`None`: unknown, so the time rule decides). A block may
    /// pass several states in one call (`Requested` to `Active` when both
    /// lists already have it). Returns every change, in Steam ID order.
    pub fn step(
        &mut self,
        now: i128,
        steam_blocked: &HashSet<SteamId>,
        game_blocked: Option<&HashSet<SteamId>>,
    ) -> Vec<(SteamId, Change)> {
        let mut out = Vec::new();
        for (&id, e) in self.entries.iter_mut() {
            let on_steam = steam_blocked.contains(&id);
            if let State::Requested { since } = e.state {
                if on_steam {
                    e.state = State::OnSteam { seen: now };
                    out.push((id, Change::OnSteam));
                } else if now - since >= REQUEST_TIMEOUT_NS {
                    out.push((id, Change::Expired));
                    continue;
                }
            }
            match e.state {
                State::Requested { .. } => {}
                State::OnSteam { .. } | State::Active { .. } if !on_steam => {
                    let reached_game = matches!(e.state, State::Active { .. });
                    out.push((id, Change::Done { reached_game }));
                }
                State::OnSteam { seen } => {
                    let by_game = game_blocked.map(|g| g.contains(&id));
                    let active = by_game.unwrap_or(now - seen >= GAME_PICKUP_NS);
                    if active {
                        e.state = State::Active { since: now };
                        out.push((
                            id,
                            Change::Active {
                                by_game: by_game.is_some(),
                            },
                        ));
                    }
                }
                State::Active { .. } => {}
            }
        }
        for (id, c) in &out {
            if c.removes() {
                self.entries.remove(id);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: SteamId = SteamId(76561198000000001);
    const B: SteamId = SteamId(76561198000000002);

    fn set(ids: &[SteamId]) -> HashSet<SteamId> {
        ids.iter().copied().collect()
    }

    #[test]
    fn timer_path_requested_on_steam_active_done() {
        let mut t = Tracker::new();
        assert_eq!(t.request(A, 0, false, "griefer"), Some(Change::Requested));
        assert!(t.step(SEC, &set(&[]), None).is_empty());
        assert_eq!(
            t.step(60 * SEC, &set(&[A]), None),
            vec![(A, Change::OnSteam)]
        );
        assert_eq!(t.get(A).unwrap().state, State::OnSteam { seen: 60 * SEC });
        assert_eq!(t.on_steam(), 1);
        // Not yet: 5 min 10 s from when it was seen on Steam.
        let just_before = 60 * SEC + GAME_PICKUP_NS - 1;
        assert!(t.step(just_before, &set(&[A]), None).is_empty());
        let at = 60 * SEC + GAME_PICKUP_NS;
        assert_eq!(
            t.step(at, &set(&[A]), None),
            vec![(A, Change::Active { by_game: false })]
        );
        // Emitted once.
        assert!(t.step(at + SEC, &set(&[A]), None).is_empty());
        assert_eq!(t.get(A).unwrap().reason, "griefer");
        // Unblocked on Steam: done and gone.
        assert_eq!(
            t.step(at + 2 * SEC, &set(&[]), None),
            vec![(A, Change::Done { reached_game: true })]
        );
        assert!(t.is_empty());
    }

    #[test]
    fn game_list_decides_when_known() {
        let mut t = Tracker::new();
        t.request(A, 0, false, "");
        // On Steam, the game's list doesn't have it: waits even past the
        // timer.
        t.step(SEC, &set(&[A]), Some(&set(&[])));
        assert!(
            t.step(SEC + GAME_PICKUP_NS * 2, &set(&[A]), Some(&set(&[])))
                .is_empty()
        );
        assert_eq!(
            t.step(SEC * 400, &set(&[A]), Some(&set(&[A]))),
            vec![(A, Change::Active { by_game: true })]
        );
        assert_eq!(t.get(A).unwrap().state, State::Active { since: SEC * 400 });
        // Both lists already have it: requested to active in one call.
        t.request(B, 0, false, "");
        assert_eq!(
            t.step(SEC * 401, &set(&[A, B]), Some(&set(&[A, B]))),
            vec![(B, Change::OnSteam), (B, Change::Active { by_game: true })]
        );
    }

    #[test]
    fn a_request_never_seen_on_steam_expires() {
        let mut t = Tracker::new();
        t.request(A, 0, false, "");
        assert!(t.step(REQUEST_TIMEOUT_NS - 1, &set(&[]), None).is_empty());
        assert_eq!(
            t.step(REQUEST_TIMEOUT_NS, &set(&[]), None),
            vec![(A, Change::Expired)]
        );
        assert!(t.is_empty());
        // Asking again restarts the wait.
        t.request(B, 0, false, "");
        assert_eq!(t.request(B, 500 * SEC, false, ""), Some(Change::Requested));
        assert!(t.step(REQUEST_TIMEOUT_NS, &set(&[]), None).is_empty());
    }

    #[test]
    fn removed_from_steam_before_the_game_had_it() {
        let mut t = Tracker::new();
        t.request(A, 0, false, "");
        t.step(SEC, &set(&[A]), None);
        assert_eq!(
            t.step(2 * SEC, &set(&[]), None),
            vec![(
                A,
                Change::Done {
                    reached_game: false
                }
            )]
        );
        assert!(t.get(A).is_none());
        assert_eq!(
            Change::Done {
                reached_game: false
            }
            .log_detail(A),
            "76561198000000001 before_game"
        );
    }

    #[test]
    fn already_on_steam_starts_there_and_repeats_change_nothing() {
        let mut t = Tracker::new();
        assert_eq!(t.request(A, 5, true, ""), Some(Change::OnSteam));
        assert_eq!(t.get(A).unwrap().state, State::OnSteam { seen: 5 });
        assert_eq!(t.request(A, 9, false, "new reason"), None);
        assert_eq!(t.get(A).unwrap().state, State::OnSteam { seen: 5 });
        assert_eq!(t.get(A).unwrap().reason, "new reason");
    }

    #[test]
    fn restored_active_stays_active() {
        let mut t = Tracker::new();
        t.restore(A, State::Active { since: 7 }, "kept");
        assert!(t.step(10 * SEC, &set(&[A]), None).is_empty());
        assert_eq!(t.get(A).unwrap().state, State::Active { since: 7 });
    }

    #[test]
    fn stages_round_trip_as_text() {
        for s in [Stage::Requested, Stage::OnSteam, Stage::Active] {
            assert_eq!(Stage::parse(s.as_str()), Some(s));
            assert_eq!(State::from_stage(s, 3).stage(), s);
            assert_eq!(State::from_stage(s, 3).since_ns(), 3);
        }
        assert_eq!(Stage::parse("other"), None);
        assert_eq!(Stage::Active.describe(), "active in the game");
        assert_eq!(
            Change::Active { by_game: false }.kind(),
            "temp_block_active"
        );
    }
}
