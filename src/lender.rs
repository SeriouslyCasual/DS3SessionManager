//! Who owns each player's copy of the game: the Family Sharing lender of a
//! shared copy. Pure: no Steam call; the monitor feeds it
//! (`monitor/shared_copies.rs`).
//!
//! # Where the answer comes from
//!
//! When a player joins, the game asks Steam to check the player's ticket,
//! and Steam answers with callback 143 (`ValidateAuthTicketResponse_t`: the
//! player's SteamID64, an i32 result with 0 = OK, and the SteamID64 of the
//! copy's owner, the lender for a shared copy). ds3sm runs under the game's
//! AppID, and Steam delivers the same answers to ds3sm's own connection
//! (`steam::Steam::validations`). A player already in the session when
//! ds3sm starts was checked before, so stays unknown.
//!
//! # Answers ([`Owner::of`], [`Tracker`])
//!
//! - Result 0 with the player as owner: the player owns the game. Result 0
//!   with another owner: a copy shared by that owner (the lender).
//! - Results 1 to 5 and 7 to 9: a failed ticket check (the code). A later
//!   OK answer replaces it; it never replaces an OK answer.
//! - Result 6 (auth ticket canceled) is the normal end of an auth session
//!   (a player leaving): it changes nothing, never an answer.
//! - A result outside 0 to 9, or a player or owner that is not an
//!   individual Steam account, is ignored.
//! - A later OK answer naming another owner replaces an earlier one: each
//!   is Steam's own word, the newest counts.
//!
//! Answers last for the run (not per game process): an account's owner
//! does not change with a game restart.
//!
//! # The one guard
//!
//! Accuracy matters more than speed: a wrong lender links an innocent
//! account to a blocked one in the player history. So an answer is used
//! (shown, stored in the player history, given to block decisions) only
//! for a player Steam lists in the session (active or connecting). A
//! validation arrives before its player is listed, so it waits for the
//! listing, at most [`WAIT_NS`], and is then dropped silently; a later
//! validation of the same player replaces a waiting one (a failed check
//! never a waiting OK). There is no
//! confirmation delay or layout rule: the callback is Steam's own answer.
//!
//! # Unknown
//!
//! A listed player with no answer after [`GIVE_UP_NS`] is
//! [`Owner::Unknown`] for that listing (`owner_unknown <player>`); a player
//! who leaves the list after waiting at least [`LEFT_REPORT_NS`] gets
//! `owner_unknown <player> left <s>`. A later validation still counts.

use crate::model::SteamId;
use std::collections::{HashMap, HashSet};

/// `EAuthSessionResponse` OK: the only result that answers who owns the
/// copy.
pub const RESULT_OK: i32 = 0;
/// `EAuthSessionResponse` 6, auth ticket canceled: Steam sends it when an
/// auth session ends (the player left), not when a ticket check fails.
pub const RESULT_CANCELED: i32 = 6;
/// Highest `EAuthSessionResponse` in the Steamworks SDK of the game's time
/// (0 OK to 9 publisher-issued ban); anything else is no answer.
const MAX_RESULT: i32 = 9;
/// Upper 32 bits of every individual account's SteamID64 in the public
/// universe (universe 1, account type 1, instance 1).
const ACCOUNT_HIGH: u32 = 0x0110_0001;

const SEC: i128 = 1_000_000_000;
/// After this long in the session list without an answer, the player's
/// owner is recorded as unknown for this listing (`owner_unknown`).
pub const GIVE_UP_NS: i128 = 45 * SEC;
/// A waiting player who leaves the session list is reported
/// (`owner_unknown ... left <s>`) only after waiting this long: shorter
/// sessions are mostly failed connection attempts, with no validation due.
pub const LEFT_REPORT_NS: i128 = 10 * SEC;
/// How long a validation waits for its player to be listed before it is
/// dropped silently (generous: a validation comes before its player is
/// listed).
pub const WAIT_NS: i128 = 10 * 60 * SEC;
/// The source word that ends the detail of an answer's event.
const SOURCE: &str = "steam";

/// Whether a SteamID64 is an individual account in the public universe.
fn individual(v: u64) -> bool {
    (v >> 32) as u32 == ACCOUNT_HIGH && v as u32 != 0
}

/// What is known about a player's copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Owner {
    /// Steam said OK with the player as owner.
    Own,
    /// Steam said OK with another account as owner: a lent copy.
    SharedBy(SteamId),
    /// Steam's result was not OK (the code; never 6).
    Failed(i32),
    /// No answer within [`GIVE_UP_NS`] of this listing.
    Unknown,
}

impl Owner {
    /// What one ticket validation says about the player's copy: `None` for
    /// result 6 (the end of an auth session), a result outside 0 to 9, a
    /// player that is not an individual account, or an OK result whose
    /// owner is not one.
    pub fn of(player: u64, result: i32, owner: u64) -> Option<(SteamId, Owner)> {
        if !individual(player) || !(0..=MAX_RESULT).contains(&result) {
            return None;
        }
        let said = match result {
            RESULT_CANCELED => return None,
            RESULT_OK if !individual(owner) => return None,
            RESULT_OK if owner == player => Owner::Own,
            RESULT_OK => Owner::SharedBy(SteamId(owner)),
            n => Owner::Failed(n),
        };
        Some((SteamId(player), said))
    }

    /// An OK answer: a failed ticket check never replaces it.
    fn is_ok(self) -> bool {
        matches!(self, Owner::Own | Owner::SharedBy(_))
    }
}

/// Something the tracker found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Found {
    /// A listed player's answer, new or changed (never `Unknown`).
    Owner { player: SteamId, owner: Owner },
    /// Listed for [`GIVE_UP_NS`] without an answer (once per listing).
    GaveUp { player: SteamId },
    /// Left the session list without an answer, after waiting at least
    /// [`LEFT_REPORT_NS`] (and before the give-up).
    LeftWaiting { player: SteamId, waited_ns: i128 },
}

/// The run-store event for `f`: kind and detail, with `steam` as the
/// source of an answer: `lender <player> <lender> steam`, `owner_self
/// <player> steam`, `ticket_result <player> <code> steam`, `owner_unknown
/// <player>[ left <s>]`.
pub fn event(f: &Found) -> (&'static str, String) {
    match *f {
        Found::Owner {
            player,
            owner: Owner::SharedBy(l),
        } => ("lender", format!("{player} {l} {SOURCE}")),
        Found::Owner {
            player,
            owner: Owner::Own,
        } => ("owner_self", format!("{player} {SOURCE}")),
        Found::Owner {
            player,
            owner: Owner::Failed(n),
        } => ("ticket_result", format!("{player} {n} {SOURCE}")),
        Found::Owner {
            player,
            owner: Owner::Unknown,
        }
        | Found::GaveUp { player } => ("owner_unknown", player.to_string()),
        Found::LeftWaiting { player, waited_ns } => (
            "owner_unknown",
            format!("{player} left {:.1}s", waited_ns as f64 / 1e9),
        ),
    }
}

/// One listing of a player in the session list.
#[derive(Clone, Copy, Debug)]
struct Listing {
    /// When the player was first listed this time.
    since: i128,
    /// Whether the give-up was reported for this listing.
    gave_up: bool,
}

/// The answers of one run (pure, on the caller's clock): Steam's
/// validations in ([`Tracker::observe`]), the session list each poll
/// ([`Tracker::session`]), the answers out.
#[derive(Debug, Default)]
pub struct Tracker {
    /// The answers in use, for the run (never `Unknown`).
    answers: HashMap<SteamId, Owner>,
    /// Validations waiting for their player to be listed: the answer and
    /// when it arrived.
    waiting: HashMap<SteamId, (Owner, i128)>,
    /// The players listed at the latest [`Tracker::session`].
    listed: HashMap<SteamId, Listing>,
}

impl Tracker {
    /// One validation from Steam at `t`: used at once for a listed player,
    /// else kept waiting for the listing (replacing one that waits). What
    /// changed goes to `out`.
    pub fn observe(&mut self, player: u64, result: i32, owner: u64, t: i128, out: &mut Vec<Found>) {
        let Some((player, said)) = Owner::of(player, result, owner) else {
            return;
        };
        if self.listed.contains_key(&player) {
            self.answer(player, said, out);
        } else if said.is_ok() || !self.waiting.get(&player).is_some_and(|w| w.0.is_ok()) {
            // As for an answer in use: a failed check never replaces an OK
            // one that waits.
            self.waiting.insert(player, (said, t));
        }
    }

    /// Use `said` for a listed player, unless it changes nothing or is a
    /// failed ticket check after an OK answer.
    fn answer(&mut self, player: SteamId, said: Owner, out: &mut Vec<Found>) {
        let now = self.answers.get(&player).copied();
        if now == Some(said) || (now.is_some_and(Owner::is_ok) && !said.is_ok()) {
            return;
        }
        self.answers.insert(player, said);
        out.push(Found::Owner {
            player,
            owner: said,
        });
    }

    /// The session list at `t` (Steam's live sessions, active or
    /// connecting): newly listed players take their waiting validation,
    /// players gone are reported if they waited long enough, stale waiting
    /// validations are dropped, and players listed too long without an
    /// answer are given up. What changed goes to `out`, in Steam ID order.
    pub fn session(&mut self, players: &[SteamId], t: i128, out: &mut Vec<Found>) {
        let now: HashSet<SteamId> = players.iter().copied().collect();
        let mut gone: Vec<SteamId> = self
            .listed
            .keys()
            .filter(|p| !now.contains(p))
            .copied()
            .collect();
        gone.sort();
        for p in gone {
            let Some(l) = self.listed.remove(&p) else {
                continue;
            };
            let waited_ns = t - l.since;
            if !self.answers.contains_key(&p) && !l.gave_up && waited_ns >= LEFT_REPORT_NS {
                out.push(Found::LeftWaiting {
                    player: p,
                    waited_ns,
                });
            }
        }
        let mut new: Vec<SteamId> = now
            .iter()
            .filter(|p| !self.listed.contains_key(p))
            .copied()
            .collect();
        new.sort();
        for p in new {
            self.listed.insert(
                p,
                Listing {
                    since: t,
                    gave_up: false,
                },
            );
            if let Some((said, at)) = self.waiting.remove(&p)
                && t - at <= WAIT_NS
            {
                self.answer(p, said, out);
            }
        }
        self.waiting.retain(|_, (_, at)| t - *at <= WAIT_NS);
        let mut due: Vec<SteamId> = self
            .listed
            .iter()
            .filter(|(p, l)| {
                !l.gave_up && t - l.since >= GIVE_UP_NS && !self.answers.contains_key(p)
            })
            .map(|(p, _)| *p)
            .collect();
        due.sort();
        for p in due {
            if let Some(l) = self.listed.get_mut(&p) {
                l.gave_up = true;
            }
            out.push(Found::GaveUp { player: p });
        }
    }

    /// What is known about `id`'s copy: the answer of the run, else
    /// `Unknown` once given up in this listing; `None` while it waits.
    pub fn owner(&self, id: SteamId) -> Option<Owner> {
        self.answers.get(&id).copied().or_else(|| {
            self.listed
                .get(&id)
                .filter(|l| l.gave_up)
                .map(|_| Owner::Unknown)
        })
    }

    /// Forget the listings and the waiting validations (the search was
    /// switched off); the answers stay for the run.
    fn forget_listings(&mut self) {
        self.listed.clear();
        self.waiting.clear();
    }
}

/// Shared copies in one monitor run: the [`Tracker`] (while "Find shared
/// copies" is on, `owner_reader` in the settings file), and the lenders
/// the player history recorded in earlier runs. Kept by the monitor
/// (`monitor/shared_copies.rs`); the answers are keyed by Steam ID.
#[derive(Debug)]
pub struct Owners {
    /// Whether validations are taken (`owner_reader`).
    on: bool,
    tracker: Tracker,
    /// Players with a lender recorded in the player history by an earlier
    /// run, and that lender ([`Owners::remember_lender`]): noted as
    /// remembered until an answer this run.
    remembered: HashMap<SteamId, SteamId>,
    /// Remembered players already reported as owning the game now
    /// ([`Owners::lender_changes`]).
    owns_now: HashSet<SteamId>,
    /// Players already looked up in the player history this run.
    history_asked: HashSet<SteamId>,
    /// (player, lender) pairs found and not yet written to the player
    /// history ([`Owners::take_lenders`]).
    lenders: Vec<(SteamId, SteamId)>,
    /// Lenders' last known Steam names, from the player history.
    lender_names: HashMap<SteamId, String>,
}

impl Owners {
    /// A run's state, taking validations if `on`.
    pub fn new(on: bool) -> Self {
        Self {
            on,
            tracker: Tracker::default(),
            remembered: HashMap::new(),
            owns_now: HashSet::new(),
            history_asked: HashSet::new(),
            lenders: Vec::new(),
            lender_names: HashMap::new(),
        }
    }

    /// Whether validations are taken (for tests: the monitor records the
    /// setting itself).
    #[cfg(test)]
    pub fn on(&self) -> bool {
        self.on
    }

    /// Switch taking validations on or off (the settings file reloaded).
    /// Switched off, the listings and waiting validations are forgotten;
    /// the answers found stay for the run. Returns whether it changed.
    pub fn set_on(&mut self, on: bool) -> bool {
        if self.on == on {
            return false;
        }
        self.on = on;
        if !on {
            self.tracker.forget_listings();
        }
        true
    }

    /// One validation from Steam (ignored while off): what changed.
    pub fn observe(&mut self, player: u64, result: i32, owner: u64, t: i128) -> Vec<Found> {
        let mut out = Vec::new();
        if self.on {
            self.tracker.observe(player, result, owner, t, &mut out);
            self.note_lenders(&out);
        }
        out
    }

    /// The session list at `t` (nothing while off): what changed.
    pub fn session(&mut self, players: &[SteamId], t: i128) -> Vec<Found> {
        let mut out = Vec::new();
        if self.on {
            self.tracker.session(players, t, &mut out);
            self.note_lenders(&out);
        }
        out
    }

    /// Keep each lender found for the player history.
    fn note_lenders(&mut self, found: &[Found]) {
        for f in found {
            if let Found::Owner {
                player,
                owner: Owner::SharedBy(l),
            } = *f
            {
                self.lenders.push((player, l));
            }
        }
    }

    /// What is known about `id`'s copy this run ([`Tracker::owner`]).
    pub fn owner(&self, id: SteamId) -> Option<Owner> {
        self.tracker.owner(id)
    }

    /// `id` has `lender` recorded in the player history by an earlier run:
    /// until an answer this run the note shows that lender as remembered.
    pub fn remember_lender(&mut self, id: SteamId, lender: SteamId) {
        self.remembered.insert(id, lender);
    }

    /// The lender remembered for `id` from an earlier run, if any.
    pub fn remembered_lender(&self, id: SteamId) -> Option<SteamId> {
        self.remembered.get(&id).copied()
    }

    /// Remembered players that an answer this run shows owning the game
    /// (bought since), each once per run. The stored link stays: the user
    /// removes it with `ds3sm-cli player unlink`.
    pub fn lender_changes(&mut self) -> Vec<SteamId> {
        let mut v: Vec<SteamId> = self
            .remembered
            .keys()
            .copied()
            .filter(|p| self.owner(*p) == Some(Owner::Own) && !self.owns_now.contains(p))
            .collect();
        v.sort();
        self.owns_now.extend(&v);
        v
    }

    /// The players of `current` whose recorded lender has not been looked
    /// up in the player history yet this run (each is asked once).
    pub fn lender_lookups(&mut self, current: &[SteamId]) -> Vec<SteamId> {
        current
            .iter()
            .copied()
            .filter(|id| self.history_asked.insert(*id))
            .collect()
    }

    /// (player, lender) pairs found since the last call, for the player
    /// history.
    pub fn take_lenders(&mut self) -> Vec<(SteamId, SteamId)> {
        std::mem::take(&mut self.lenders)
    }

    /// The lender's last known Steam name (from the player history).
    pub fn lender_name(&self, id: SteamId) -> Option<&str> {
        self.lender_names.get(&id).map(String::as_str)
    }

    /// Keep `name` as the lender's last known Steam name.
    pub fn set_lender_name(&mut self, id: SteamId, name: String) {
        self.lender_names.insert(id, name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: SteamId = SteamId(76561198000000001);
    const B: SteamId = SteamId(76561198000000002);
    const C: SteamId = SteamId(76561198000000003);
    /// The lender in the tests.
    const L: SteamId = SteamId(76561197960287930);

    /// The tracker's findings for one validation at `t`.
    fn see(tr: &mut Tracker, p: SteamId, result: i32, owner: SteamId, t: i128) -> Vec<Found> {
        let mut out = Vec::new();
        tr.observe(p.0, result, owner.0, t, &mut out);
        out
    }

    /// The tracker's findings for the session list `players` at `t`.
    fn list(tr: &mut Tracker, players: &[SteamId], t: i128) -> Vec<Found> {
        let mut out = Vec::new();
        tr.session(players, t, &mut out);
        out
    }

    #[test]
    fn each_result_class_gives_its_answer() {
        let mut tr = Tracker::default();
        list(&mut tr, &[A, B, C], 0);
        assert_eq!(
            see(&mut tr, A, 0, A, SEC),
            [Found::Owner {
                player: A,
                owner: Owner::Own
            }]
        );
        assert_eq!(
            see(&mut tr, B, 0, L, SEC),
            [Found::Owner {
                player: B,
                owner: Owner::SharedBy(L)
            }]
        );
        assert_eq!(
            see(&mut tr, C, 2, C, SEC),
            [Found::Owner {
                player: C,
                owner: Owner::Failed(2)
            }]
        );
        assert_eq!(tr.owner(A), Some(Owner::Own));
        assert_eq!(tr.owner(B), Some(Owner::SharedBy(L)));
        assert_eq!(tr.owner(C), Some(Owner::Failed(2)));
        // Every failed code but 6.
        for n in [1, 3, 4, 5, 7, 8, 9] {
            assert_eq!(Owner::of(A.0, n, A.0), Some((A, Owner::Failed(n))));
        }
        // The same answer again changes nothing.
        assert!(see(&mut tr, B, 0, L, 2 * SEC).is_empty());
    }

    #[test]
    fn result_six_changes_nothing() {
        let mut tr = Tracker::default();
        list(&mut tr, &[A], 0);
        // Never an answer on its own...
        assert!(see(&mut tr, A, 6, A, SEC).is_empty());
        assert_eq!(tr.owner(A), None);
        // ...never replaces one, and never waits.
        see(&mut tr, A, 0, L, SEC);
        assert!(see(&mut tr, A, 6, A, 2 * SEC).is_empty());
        assert_eq!(tr.owner(A), Some(Owner::SharedBy(L)));
        assert!(see(&mut tr, B, 6, B, 3 * SEC).is_empty());
        assert!(list(&mut tr, &[A, B], 4 * SEC).is_empty());
        assert_eq!(tr.owner(B), None);
        assert_eq!(Owner::of(A.0, 6, A.0), None);
    }

    #[test]
    fn a_failed_ticket_gives_way_to_a_later_ok() {
        let mut tr = Tracker::default();
        list(&mut tr, &[A], 0);
        see(&mut tr, A, 1, A, SEC);
        assert_eq!(tr.owner(A), Some(Owner::Failed(1)));
        // Another failed code replaces it.
        assert_eq!(see(&mut tr, A, 5, A, 2 * SEC).len(), 1);
        assert_eq!(
            see(&mut tr, A, 0, L, 3 * SEC),
            [Found::Owner {
                player: A,
                owner: Owner::SharedBy(L)
            }]
        );
        // A failed ticket never replaces an OK answer.
        assert!(see(&mut tr, A, 8, A, 4 * SEC).is_empty());
        assert_eq!(tr.owner(A), Some(Owner::SharedBy(L)));
        // A newer OK answer naming another owner replaces it.
        assert_eq!(
            see(&mut tr, A, 0, A, 5 * SEC),
            [Found::Owner {
                player: A,
                owner: Owner::Own
            }]
        );
    }

    #[test]
    fn a_validation_before_the_listing_is_used_at_the_listing() {
        let mut tr = Tracker::default();
        // Steam answers 15 s before the player is listed: nothing yet.
        assert!(see(&mut tr, A, 0, L, 0).is_empty());
        assert_eq!(tr.owner(A), None);
        assert!(list(&mut tr, &[B], 10 * SEC).is_empty());
        assert_eq!(
            list(&mut tr, &[A, B], 15 * SEC),
            [Found::Owner {
                player: A,
                owner: Owner::SharedBy(L)
            }]
        );
        assert_eq!(tr.owner(A), Some(Owner::SharedBy(L)));
        // Taken once: the next listing changes nothing.
        assert!(list(&mut tr, &[A, B], 16 * SEC).is_empty());
    }

    #[test]
    fn a_waiting_validation_is_dropped_after_the_wait() {
        let mut tr = Tracker::default();
        see(&mut tr, A, 0, L, 0);
        // Listed after the wait: dropped silently, nothing used.
        assert!(list(&mut tr, &[], WAIT_NS).is_empty());
        assert!(list(&mut tr, &[A], WAIT_NS + 1).is_empty());
        assert_eq!(tr.owner(A), None);
        // Dropped even when the player is listed exactly too late.
        let mut tr = Tracker::default();
        see(&mut tr, B, 0, B, 0);
        assert!(list(&mut tr, &[B], WAIT_NS + 1).is_empty());
        assert_eq!(tr.owner(B), None);
        // At the edge it still counts.
        let mut tr = Tracker::default();
        see(&mut tr, C, 0, C, 0);
        assert_eq!(list(&mut tr, &[C], WAIT_NS).len(), 1);
    }

    #[test]
    fn a_later_validation_replaces_a_waiting_one() {
        let mut tr = Tracker::default();
        see(&mut tr, A, 0, L, 0);
        see(&mut tr, A, 0, A, SEC);
        assert_eq!(
            list(&mut tr, &[A], 2 * SEC),
            [Found::Owner {
                player: A,
                owner: Owner::Own
            }]
        );
        // A failed ticket waiting gives way to a later OK, and a later
        // failed ticket does not replace a waiting OK.
        let mut tr = Tracker::default();
        see(&mut tr, B, 2, B, 0);
        see(&mut tr, B, 0, B, SEC);
        assert_eq!(tr.owner(B), None);
        list(&mut tr, &[B], 2 * SEC);
        assert_eq!(tr.owner(B), Some(Owner::Own));
        let mut tr = Tracker::default();
        see(&mut tr, C, 0, L, 0);
        see(&mut tr, C, 3, C, SEC);
        list(&mut tr, &[C], 2 * SEC);
        assert_eq!(tr.owner(C), Some(Owner::SharedBy(L)));
    }

    #[test]
    fn invalid_ids_and_results_are_ignored() {
        let mut tr = Tracker::default();
        list(&mut tr, &[A], 0);
        let group = 0x0170_0000_0000_0001;
        let other_instance = 0x0110_0002_0000_0001;
        for (p, r, o) in [
            (0, 0, L.0),
            (group, 0, group),
            (other_instance, 0, L.0),
            (0x0110_0001_0000_0000, 0, L.0),
            (A.0, 0, 0),
            (A.0, 0, group),
            (A.0, -1, L.0),
            (A.0, 10, L.0),
        ] {
            assert!(see(&mut tr, SteamId(p), r, SteamId(o), SEC).is_empty());
            assert_eq!(Owner::of(p, r, o), None, "{p:#x} {r} {o:#x}");
        }
        assert_eq!(tr.owner(A), None);
        // A failed ticket needs no valid owner field.
        assert_eq!(Owner::of(A.0, 2, 0), Some((A, Owner::Failed(2))));
    }

    #[test]
    fn a_listed_player_without_an_answer_is_unknown_after_the_give_up() {
        let mut tr = Tracker::default();
        assert!(list(&mut tr, &[A, B], 0).is_empty());
        see(&mut tr, B, 0, B, SEC);
        assert!(list(&mut tr, &[A, B], GIVE_UP_NS - 1).is_empty());
        assert_eq!(tr.owner(A), None);
        assert_eq!(
            list(&mut tr, &[A, B], GIVE_UP_NS),
            [Found::GaveUp { player: A }]
        );
        assert_eq!(tr.owner(A), Some(Owner::Unknown));
        // Once per listing.
        assert!(list(&mut tr, &[A, B], GIVE_UP_NS + SEC).is_empty());
        // A later validation still counts.
        assert_eq!(see(&mut tr, A, 0, A, GIVE_UP_NS + 2 * SEC).len(), 1);
        assert_eq!(tr.owner(A), Some(Owner::Own));
        // Unknown ends with the listing; a new listing waits again.
        let mut tr = Tracker::default();
        list(&mut tr, &[C], 0);
        list(&mut tr, &[C], GIVE_UP_NS);
        assert_eq!(tr.owner(C), Some(Owner::Unknown));
        assert!(list(&mut tr, &[], GIVE_UP_NS + SEC).is_empty());
        assert_eq!(tr.owner(C), None);
        list(&mut tr, &[C], GIVE_UP_NS + 2 * SEC);
        assert_eq!(tr.owner(C), None);
    }

    #[test]
    fn a_player_who_leaves_waiting_is_reported_after_ten_seconds() {
        let mut tr = Tracker::default();
        list(&mut tr, &[A, B], 0);
        // A short session: nothing.
        assert!(list(&mut tr, &[B], LEFT_REPORT_NS - 1).is_empty());
        assert_eq!(
            list(&mut tr, &[], LEFT_REPORT_NS + SEC),
            [Found::LeftWaiting {
                player: B,
                waited_ns: LEFT_REPORT_NS + SEC
            }]
        );
        // Answered or already given up: no line when leaving.
        let mut tr = Tracker::default();
        list(&mut tr, &[A, C], 0);
        see(&mut tr, A, 0, A, SEC);
        list(&mut tr, &[A, C], GIVE_UP_NS);
        assert!(list(&mut tr, &[], GIVE_UP_NS + SEC).is_empty());
    }

    #[test]
    fn events_keep_their_names_and_details() {
        let ev = |f: Found| event(&f);
        assert_eq!(
            ev(Found::Owner {
                player: A,
                owner: Owner::SharedBy(L)
            }),
            ("lender", "76561198000000001 76561197960287930 steam".into())
        );
        assert_eq!(
            ev(Found::Owner {
                player: A,
                owner: Owner::Own
            }),
            ("owner_self", "76561198000000001 steam".into())
        );
        assert_eq!(
            ev(Found::Owner {
                player: A,
                owner: Owner::Failed(2)
            }),
            ("ticket_result", "76561198000000001 2 steam".into())
        );
        assert_eq!(
            ev(Found::GaveUp { player: A }),
            ("owner_unknown", "76561198000000001".into())
        );
        assert_eq!(
            ev(Found::LeftWaiting {
                player: A,
                waited_ns: 12_340_000_000
            }),
            ("owner_unknown", "76561198000000001 left 12.3s".into())
        );
    }

    #[test]
    fn the_run_state_notes_lenders_and_follows_its_switch() {
        let mut o = Owners::new(true);
        assert!(o.observe(B.0, 0, L.0, 0).is_empty());
        assert_eq!(o.session(&[B], SEC).len(), 1);
        assert_eq!(o.take_lenders(), [(B, L)]);
        assert!(o.take_lenders().is_empty());
        // Remembered from an earlier run, owning the game now: reported
        // once.
        o.remember_lender(A, L);
        o.observe(A.0, 0, A.0, 2 * SEC);
        o.session(&[A, B], 3 * SEC);
        assert_eq!(o.lender_changes(), [A]);
        assert!(o.lender_changes().is_empty());
        assert_eq!(o.remembered_lender(A), Some(L));
        // Each player is looked up in the history once.
        assert_eq!(o.lender_lookups(&[A, C]), [A, C]);
        assert!(o.lender_lookups(&[A, C]).is_empty());
        // Off: nothing taken, nothing given up; the answers stay.
        assert!(o.set_on(false));
        assert!(!o.set_on(false));
        assert!(o.observe(C.0, 0, L.0, 4 * SEC).is_empty());
        assert!(o.session(&[A, B, C], GIVE_UP_NS * 2).is_empty());
        assert_eq!(o.owner(C), None);
        assert_eq!(o.owner(B), Some(Owner::SharedBy(L)));
        // On again: a new listing.
        assert!(o.set_on(true));
        assert!(o.on());
        assert!(o.session(&[C], GIVE_UP_NS * 3).is_empty());
        o.set_lender_name(L, "Lender".into());
        assert_eq!(o.lender_name(L), Some("Lender"));
    }
}
