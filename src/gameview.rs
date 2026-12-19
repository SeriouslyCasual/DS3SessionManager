//! Game data in the monitor (`game` feature): who is in each session slot,
//! matched to Steam's sessions.
//!
//! The monitor reads the game every poll (read-only, `game.rs`) so the live
//! table can show each player's character, but the run file only gets
//! **snapshots**, to keep it small:
//!
//! - `game_player`: one row when a player first appears in a slot, and
//!   again only if that slot's name or game-side Steam ID changes (a
//!   possible spoof), with the connection list's ID for the slot at that
//!   read when it gave a usable one (`conn_steam_id`; before or after
//!   `game_conn_ok`). Gear, HP and stat changes are never logged.
//! - `game_recent`: one row when an entry first appears in the game's
//!   Recently Played With list.
//! - Events: `game_join`, `game_leave` (after the slot has been empty for
//!   [`LEAVE_AFTER_NS`], so loading screens don't churn), `game_leaving`
//!   (the player's Steam session ended while their slot is still filled:
//!   the session normally ends up to 0.5 s before the slot clears, so this
//!   is a normal departure, not a spoof; also when the Steam session paired
//!   with the slot ends), `game_paired slot <n> <slot id> <steam id> <name>`
//!   (a slot whose ID is not a Steam session paired by timing with the one
//!   Steam session no slot names, [`Pairing`]; display only),
//!   `game_unpaired slot <n> <steam id> <why>` (a pairing proven wrong:
//!   `id_confirmed`, the slot's own ID got a Steam session; `id_elsewhere`,
//!   another slot carries the session's ID; `conn_id`, the connection list
//!   matches the slot to another session; the normal end of a pairing is
//!   the stay's `game_leave`), the connection list's ([`ConnMatch`]):
//!   `game_conn_ok <entries>` (once per game process: a slot's connection
//!   names the account the slot reports, so the offsets hold),
//!   `game_conn_unreadable <vector|entry|handles>` (once per game process:
//!   a read refused while slots were filled), `game_id_altered slot <n>
//!   <conn id> <own id> inst <hex>[ unproven] <standard|nonstandard|
//!   unreadable>` (once per stay: the slot's connection is with another
//!   live session than the ID it reports; `unproven` before `game_conn_ok`,
//!   when nothing is re-labelled; last, the kind of the reported ID,
//!   [`id_class`]) and `game_id_conflict slot <n>` (once per stay: the two
//!   IDs cannot both be right; nothing is re-labelled), `game_conn_entry
//!   <steam id>` / `game_conn_gone <steam id>` (an account appears in or
//!   leaves the proven list, slots or not; [`ConnEntries`]), `game_conn_read
//!   <ok|object|vector|entry|handles>` (once proven, each change of whether
//!   the list reads),
//!   `game_id_nonstandard slot <n> <own id> inst <hex>` (once per stay,
//!   with or without the connection list: the slot reports an individual ID
//!   with other instance bits than an ordinary account's), `game_slot_id
//!   slot <n> <steam id|-> <conn|own|timing|conflict|none>` (each slot's
//!   identity and its source, [`resolve_slot`]: once per stay when it is
//!   first known and at each change), `game_identity` (any other change of
//!   a slot's identity check) and `game_id_blocked` (a slot
//!   carries a Steam ID this account blocked, but Steam has no session with
//!   that ID: a spoofed identity; alert and log only), `game_block_list`
//!   (the size of the game's copy of the block list: first read after
//!   attach and each change, never the IDs; see `block_list_event`).
//! - The local session role ([`RoleLog`], [`RoleEmpty`]; bounded):
//!   `game_role <role>` (each change of the local session role, at most
//!   [`CHANGES_PER_RUN`] per run, then one `game_role capped`) and
//!   `role_empty <role> <s> then <player|next role>` (a session role held
//!   for 10 s or more with no Steam session, logged when it ends).
//!
//! Who owns each player's copy of the game (shared copies) needs no game
//! memory: it comes from Steam's own answer (`lender.rs`, fed by
//! `monitor/shared_copies.rs`, in every build).
//!
//! The tracking logic ([`SlotTracker`], [`RecentTracker`]) is pure and unit
//! tested; [`GameView`] adds attaching to the game and the database writes.
//! It also keeps the latest session role, Recently Played With list, join
//! method, invasion search and the game's copy of the block list as data
//! ([`GameView::session_role`], [`GameView::recent_players`],
//! [`GameView::join_method`], [`GameView::searching_invasion`],
//! [`GameView::game_blocked`]); the monitor copies them into the snapshot
//! (`hooks_game.rs`).

use crate::game::{
    ConnEntry, ConnFail, Game, Identity, JoinMethod, PlayerData, SessionPlayer, SessionRole,
    conn_ids, identities_into, team_name,
};
use crate::model::SteamId;
use crate::store::Store;
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

/// `game_role` lines per run (a role read that flickers cannot flood the
/// run).
const CHANGES_PER_RUN: usize = 2000;

/// The `game_role` events of one run (pure): each change of the local
/// session role, at most [`CHANGES_PER_RUN`], then one `game_role capped`
/// and nothing more.
#[derive(Default)]
struct RoleLog {
    /// The role last logged (`None`: log the next one).
    role: Option<Option<SessionRole>>,
    /// Lines written, and whether the cap was reached.
    written: usize,
    capped: bool,
}

impl RoleLog {
    /// The detail of `game_role` when the local session role changed.
    /// Compared as roles: [`role_token`] gives each role its own token.
    fn role(&mut self, role: Option<SessionRole>) -> Option<String> {
        if self.role == Some(role) {
            return None;
        }
        self.role = Some(role);
        if self.written < CHANGES_PER_RUN {
            self.written += 1;
            return Some(role_token(role));
        }
        (!std::mem::replace(&mut self.capped, true)).then(|| "capped".to_string())
    }

    /// Detached: the next role is logged whatever it is.
    fn detached(&mut self) {
        self.role = None;
    }
}

/// A session role held with no Steam session (active or connecting) for at
/// least this long is logged when it ends, as `role_empty`.
const ROLE_EMPTY_NS: i128 = 10_000_000_000;
/// `role_empty` lines per run; past it one `role_empty capped`.
const ROLE_EMPTY_PER_RUN: usize = 200;

/// Stretches in which the game holds a session role (anything but `none`
/// or `unreadable`) while Steam lists no session: the game waiting for a
/// player who never arrives or has already gone (pure, given each poll).
/// The game can stay host for tens of seconds after a join attempt that
/// closed within seconds.
#[derive(Default)]
struct RoleEmpty {
    /// The role and start of the current stretch.
    since: Option<(SessionRole, i128)>,
    logged: usize,
}

impl RoleEmpty {
    /// One poll: the session role (`None`: unreadable) and whether Steam
    /// lists nobody. Returns the detail of `role_empty` when a long enough
    /// stretch has just ended: `<role> <seconds> then <player|next role>`,
    /// roles as [`role_token`] writes them.
    fn poll(&mut self, role: Option<SessionRole>, nobody: bool, t: i128) -> Option<String> {
        let held = role.filter(|&r| nobody && r != SessionRole::None);
        if let (Some((r, _)), Some(h)) = (self.since, held)
            && r == h
        {
            return None;
        }
        let ended = self.since.take();
        if let Some(h) = held {
            self.since = Some((h, t));
        }
        let (was, from) = ended?;
        if t - from < ROLE_EMPTY_NS || self.logged > ROLE_EMPTY_PER_RUN {
            return None;
        }
        self.logged += 1;
        if self.logged > ROLE_EMPTY_PER_RUN {
            return Some("capped".to_string());
        }
        let then = if nobody {
            role_token(role)
        } else {
            "player".to_string()
        };
        Some(format!(
            "{} {:.1} then {then}",
            role_token(Some(was)),
            (t - from) as f64 / 1e9
        ))
    }

    /// Detached: an open stretch is dropped (its end was not seen).
    fn detached(&mut self) {
        self.since = None;
    }
}

/// The local session role as one token for `game_role`: `none`,
/// `creating`, `host`, `joining`, `client`, `leaving`, `failed_<n>`,
/// `unknown_<n>`, or `unreadable`.
fn role_token(r: Option<SessionRole>) -> String {
    match r {
        None => "unreadable".into(),
        Some(SessionRole::Failed(v)) => format!("failed_{v}"),
        Some(SessionRole::Unknown(v)) => format!("unknown_{v}"),
        Some(r) => r.label(),
    }
}

/// A slot counts as left only after it has been empty (or held by someone
/// else) this long. The game's player array empties during loading screens.
pub const LEAVE_AFTER_NS: i128 = 3_000_000_000;
/// How often a failed attach is retried (the game may still be loading),
/// and how often bases whose pattern did not resolve at attach are looked
/// for again in the same game process, at most [`BASE_RETRIES`] times
/// (one more copy of the module each).
const ATTACH_RETRY: Duration = Duration::from_secs(5);
/// Re-resolves of missing bases per game process (a minute at
/// [`ATTACH_RETRY`]); after them a base stays missing until the next game
/// start.
const BASE_RETRIES: u32 = 12;

/// Whether the bases are looked for again after `retries` re-resolves,
/// with `missing` of `total` not found: only while none has been found
/// (the game's code is still being unpacked at its start). Once some are
/// found the code is readable, and a pattern missing then (a game patch)
/// will not match later: each retry would copy and scan the whole module
/// on the poll for nothing.
fn retry_bases(missing: usize, total: usize, retries: u32) -> bool {
    missing > 0 && missing == total && retries < BASE_RETRIES
}
/// How often the Recently Played With list is read.
const RECENT_EVERY: Duration = Duration::from_secs(5);
/// How often the game's block list is read (the game changes it at most
/// every few minutes), and after a read that found no valid object (title
/// screen, loading: every candidate was walked) the wait before the next.
const BLOCK_LIST_EVERY: Duration = Duration::from_secs(1);
const BLOCK_LIST_MISS_EVERY: Duration = Duration::from_secs(10);
/// How often the invasion search (a walk of the special-effect list) is
/// read; the last value is kept in between.
const SEARCHING_EVERY: Duration = Duration::from_secs(1);

/// Who holds a slot: what a spoof would have to change.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SlotKey {
    pub name: String,
    pub steam_id_text: String,
}

impl SlotKey {
    fn of(d: &PlayerData) -> Self {
        Self {
            name: d.name.clone(),
            steam_id_text: d.steam_id_text.clone(),
        }
    }
}

/// What one read changed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SlotChanges {
    /// Indexes into the read's players: new in their slot (snapshot these).
    pub joined: Vec<usize>,
    /// (slot, who) whose stay ended.
    pub left: Vec<(u64, SlotKey)>,
}

/// Follows slot occupancy across reads, with the leave delay.
#[derive(Default)]
pub struct SlotTracker {
    /// slot → (who, last time seen there).
    held: HashMap<u64, (SlotKey, i128)>,
}

impl SlotTracker {
    pub fn update(&mut self, players: &[SessionPlayer], t: i128) -> SlotChanges {
        let mut ch = SlotChanges::default();
        for (i, p) in players.iter().enumerate() {
            // Compared in place: a key is built (two strings) only for a change.
            let same =
                |k: &SlotKey| k.name == p.data.name && k.steam_id_text == p.data.steam_id_text;
            match self.held.get_mut(&p.slot) {
                Some((k, seen)) if same(k) => *seen = t,
                Some((k, _)) => {
                    let key = SlotKey::of(&p.data);
                    // Someone else in the slot (or the same slot's identity
                    // changed): the old stay ends now, a new one starts.
                    ch.left.push((p.slot, k.clone()));
                    self.held.insert(p.slot, (key, t));
                    ch.joined.push(i);
                }
                None => {
                    self.held.insert(p.slot, (SlotKey::of(&p.data), t));
                    ch.joined.push(i);
                }
            }
        }
        let present: HashSet<u64> = players.iter().map(|p| p.slot).collect();
        let gone: Vec<u64> = self
            .held
            .iter()
            .filter(|(s, (_, seen))| !present.contains(s) && t - seen >= LEAVE_AFTER_NS)
            .map(|(s, _)| *s)
            .collect();
        for s in gone {
            if let Some((k, _)) = self.held.remove(&s) {
                ch.left.push((s, k));
            }
        }
        ch.left.sort_by_key(|(s, _)| *s);
        ch
    }

    /// Everyone still held (for a final leave at the end of a run).
    pub fn drain(&mut self) -> Vec<(u64, SlotKey)> {
        let mut v: Vec<(u64, SlotKey)> = self.held.drain().map(|(s, (k, _))| (s, k)).collect();
        v.sort_by_key(|(s, _)| *s);
        v
    }
}

/// Remembers which Recently Played With entries were already logged.
#[derive(Default)]
pub struct RecentTracker {
    seen: HashSet<SlotKey>,
}

impl RecentTracker {
    /// Indexes of entries not logged before.
    pub fn new_entries(&mut self, recent: &[PlayerData]) -> Vec<usize> {
        recent
            .iter()
            .enumerate()
            .filter(|(_, d)| self.seen.insert(SlotKey::of(d)))
            .map(|(i, _)| i)
            .collect()
    }
}

/// Short text for an identity check, as logged and shown.
pub fn identity_text(i: &Identity) -> &'static str {
    match i {
        Identity::Confirmed => "ok",
        Identity::NoSteamSession => "no_session",
        Identity::Unreadable => "unreadable",
    }
}

/// The table's `char` column for a matched player: character name, soul
/// level and team, e.g. `Knight SL120 host`.
pub fn char_label(p: &SessionPlayer) -> String {
    format!(
        "{} SL{} {}",
        p.data.name,
        p.data.soul_level,
        team_name(p.team_type)
    )
}

/// The `char` column for a Steam session no slot claims: before the player
/// has been in the world this session, `Connecting...`; after, while Steam
/// winds the session down, `Disconnecting...`. (A refused join stays
/// slotless for its whole ~35 s session, so there is no time-based
/// label.)
pub fn unmatched_label(was_in_world: bool) -> &'static str {
    if was_in_world {
        "Disconnecting..."
    } else {
        "Connecting..."
    }
}

/// Keep `in_world` = the Steam IDs that have held a slot during their
/// current Steam session: add every slot whose ID Steam has a session
/// with, drop IDs whose Steam session ended.
pub fn track_in_world(
    in_world: &mut HashSet<SteamId>,
    players: &[SessionPlayer],
    steam_peers: &HashSet<SteamId>,
) {
    in_world.retain(|id| steam_peers.contains(id));
    in_world.extend(
        players
            .iter()
            .filter_map(|p| p.data.steam_id)
            .filter(|id| steam_peers.contains(id)),
    );
}

/// How long one slot and one Steam session must have been the only
/// candidates of [`Pairing`] before they are paired.
pub const PAIR_HOLD_NS: i128 = 10_000_000_000;

/// The `char` column's mark for a session paired with a slot by timing
/// ([`Pairing`]), and its legend line.
pub const PAIRED_MARK: &str = "~";
pub const PAIRED_LEGEND: &str =
    "char ~ = paired by timing: the game lists this player under another ID\n";

/// The `char` column for a Steam session paired with a slot by timing.
pub fn paired_label(p: &SessionPlayer) -> String {
    format!("{PAIRED_MARK}{}", char_label(p))
}

/// What one poll of [`Pairing`] changed.
#[derive(Debug, PartialEq, Eq)]
pub enum PairChange {
    /// A new pairing: slot, Steam session.
    Paired(u64, SteamId),
    /// A pairing proven wrong: slot, Steam session, why (`id_confirmed`:
    /// the slot's own ID has a Steam session; `id_elsewhere`: another slot
    /// carries the session's ID).
    Unpaired(u64, SteamId, &'static str),
    /// The paired Steam session ended: the slot is a departure for the rest
    /// of its stay (the normal end, nothing logged for it).
    SessionEnded(u64, SteamId),
}

/// Slots whose game-side ID is not a Steam session, paired with the one
/// Steam session no slot names (pure, given each poll). Some clients put
/// another ID in their slot than the account Steam has the session with;
/// matched by ID only, that player's session stays `Connecting...` for the
/// whole stay and the slot shows as a `G` row.
///
/// A pairing is an inference by timing, always marked as such, and only for
/// the display: blocks, enforcement, the history
/// and the blocked-ID alert keep to the exact IDs. It is made only when one
/// slot and one session are the only candidates, have been for
/// [`PAIR_HOLD_NS`], and the session was first seen before the slot
/// appeared. Uniqueness alone is not enough: every joiner is slotless for
/// 20 s or so, a refused join stays slotless for its whole ~35 s session,
/// and an ordinary slot can read `no_session` briefly before Steam lists its
/// session. A pairing lasts for the slot's stay; later candidates do not
/// disturb it.
#[derive(Default)]
pub struct Pairing {
    /// slot → the Steam session paired with it for the slot's current stay.
    paired: HashMap<u64, SteamId>,
    /// The lone candidate pair and since when it has been the only one.
    lone: Option<(u64, SteamId, i128)>,
    /// When each live Steam session was first seen.
    session_since: HashMap<SteamId, i128>,
    /// When each slot's current stay began.
    slot_since: HashMap<u64, i128>,
    /// Slots whose pairing was proven wrong this stay, and sessions likewise
    /// this Steam session: not paired again.
    dissolved: HashSet<u64>,
    dissolved_sessions: HashSet<SteamId>,
    /// Slots whose paired session ended, with that session: departures
    /// until the stay ends.
    departed: HashMap<u64, SteamId>,
    /// Steam sessions paired with a slot during their current Steam session
    /// (the display's counterpart of `in_world`).
    world: HashSet<SteamId>,
}

impl Pairing {
    /// A slot's stay began at `t`.
    pub fn stay_started(&mut self, slot: u64, t: i128) {
        self.slot_since.insert(slot, t);
    }

    /// A slot's stay ended (left, replaced, detach or end of run): its
    /// pairing ends with it, with no event.
    pub fn stay_ended(&mut self, slot: u64) {
        self.paired.remove(&slot);
        self.slot_since.remove(&slot);
        self.dissolved.remove(&slot);
        self.departed.remove(&slot);
        if self.lone.is_some_and(|(s, _, _)| s == slot) {
            self.lone = None;
        }
    }

    /// The reader detached: every stay ended, and sessions are first seen
    /// again at the next attach (so nothing that existed before it pairs).
    pub fn detached(&mut self) {
        let slots: Vec<u64> = self.slot_since.keys().copied().collect();
        for s in slots {
            self.stay_ended(s);
        }
        self.paired.clear();
        self.session_since.clear();
        self.lone = None;
    }

    /// The Steam session paired with `slot`, if any.
    pub fn session_of(&self, slot: u64) -> Option<SteamId> {
        self.paired.get(&slot).copied()
    }

    /// The slot paired with Steam session `id`, if any.
    pub fn slot_of(&self, id: SteamId) -> Option<u64> {
        self.paired
            .iter()
            .find(|(_, s)| **s == id)
            .map(|(slot, _)| *slot)
    }

    /// Whether `slot`'s paired session ended during this stay.
    pub fn departed(&self, slot: u64) -> bool {
        self.departed.contains_key(&slot)
    }

    /// The session paired with `slot` this stay: the current pairing, or
    /// the one whose session ended (a pairing proven wrong is neither).
    pub fn stay_session(&self, slot: u64) -> Option<SteamId> {
        self.session_of(slot)
            .or_else(|| self.departed.get(&slot).copied())
    }

    /// Whether `id` was paired with a slot during its current Steam session.
    pub fn was_paired(&self, id: SteamId) -> bool {
        self.world.contains(&id)
    }

    /// One poll, after the stays' starts and ends: end pairings proven wrong
    /// or whose session ended, then pair a lone candidate pair held long
    /// enough. `confirmed`: slots whose identity was `ok` during their stay
    /// (and slots the connection list matched, [`ConnMatch::held`]);
    /// `in_world`: sessions that held a slot by their own ID this session
    /// (and sessions the connection list matched with a slot).
    pub fn poll(
        &mut self,
        players: &[SessionPlayer],
        identities: &[Identity],
        confirmed: &HashSet<u64>,
        in_world: &HashSet<SteamId>,
        steam_peers: &HashSet<SteamId>,
        t: i128,
    ) -> Vec<PairChange> {
        self.session_since.retain(|id, _| steam_peers.contains(id));
        for id in steam_peers {
            self.session_since.entry(*id).or_insert(t);
        }
        self.world.retain(|id| steam_peers.contains(id));
        self.dissolved_sessions
            .retain(|id| steam_peers.contains(id));
        let mut out = Vec::new();
        let mut pairs: Vec<(u64, SteamId)> = self.paired.iter().map(|(s, i)| (*s, *i)).collect();
        pairs.sort();
        for (slot, sid) in pairs {
            let own = players
                .iter()
                .zip(identities)
                .find(|(p, _)| p.slot == slot)
                .map(|(_, i)| i);
            let elsewhere = players
                .iter()
                .any(|p| p.slot != slot && p.data.steam_id == Some(sid));
            let change = if own == Some(&Identity::Confirmed) {
                PairChange::Unpaired(slot, sid, "id_confirmed")
            } else if elsewhere {
                PairChange::Unpaired(slot, sid, "id_elsewhere")
            } else if !steam_peers.contains(&sid) {
                PairChange::SessionEnded(slot, sid)
            } else {
                continue;
            };
            self.paired.remove(&slot);
            match change {
                PairChange::Unpaired(..) => {
                    self.dissolved.insert(slot);
                    self.dissolved_sessions.insert(sid);
                    self.world.remove(&sid);
                }
                _ => {
                    self.departed.insert(slot, sid);
                }
            }
            out.push(change);
        }
        // The candidates: slots never `ok` this stay and not paired (or
        // proven wrong, or departing), and live sessions no slot names that
        // have held no slot this Steam session.
        let slots: Vec<&SessionPlayer> = players
            .iter()
            .zip(identities)
            .filter(|(p, i)| {
                **i != Identity::Confirmed
                    && !confirmed.contains(&p.slot)
                    && !self.paired.contains_key(&p.slot)
                    && !self.dissolved.contains(&p.slot)
                    && !self.departed.contains_key(&p.slot)
            })
            .map(|(p, _)| p)
            .collect();
        let named: HashSet<SteamId> = players.iter().filter_map(|p| p.data.steam_id).collect();
        let sessions: Vec<SteamId> = steam_peers
            .iter()
            .copied()
            .filter(|id| {
                !named.contains(id)
                    && !in_world.contains(id)
                    && !self.world.contains(id)
                    && !self.dissolved_sessions.contains(id)
            })
            .collect();
        // A slot still in its stay but missing from this read (a loading
        // screen, or leaving) could be a candidate: no lone pair now.
        let unseen = self.slot_since.keys().any(|s| {
            !players.iter().any(|p| p.slot == *s)
                && !confirmed.contains(s)
                && !self.paired.contains_key(s)
                && !self.dissolved.contains(s)
                && !self.departed.contains_key(s)
        });
        let (&[slot], &[sid], false) = (&slots[..], &sessions[..], unseen) else {
            self.lone = None;
            return out;
        };
        let slot = slot.slot;
        let since = match self.lone {
            Some((s, i, since)) if s == slot && i == sid => since,
            _ => {
                self.lone = Some((slot, sid, t));
                t
            }
        };
        let session_first = self.session_since.get(&sid);
        let slot_first = self.slot_since.get(&slot);
        let earlier = matches!((session_first, slot_first), (Some(a), Some(b)) if a < b);
        if t - since >= PAIR_HOLD_NS && earlier {
            self.lone = None;
            self.paired.insert(slot, sid);
            self.world.insert(sid);
            out.push(PairChange::Paired(slot, sid));
        }
        out
    }

    /// `slot` is matched exactly to Steam session `id` through the game's
    /// connection list ([`ConnMatch`]): a pairing of the slot ends (the
    /// exact match replaces it) and the slot is not paired again this
    /// stay. Returns the paired session if it was another one than `id`
    /// (that pairing was wrong; the caller logs it); a pairing with `id`
    /// itself ends quietly.
    pub fn release(&mut self, slot: u64, id: SteamId) -> Option<SteamId> {
        self.dissolved.insert(slot);
        if self.lone.is_some_and(|(s, _, _)| s == slot) {
            self.lone = None;
        }
        let sid = self.paired.remove(&slot)?;
        self.world.remove(&sid);
        if sid == id {
            return None;
        }
        self.dissolved_sessions.insert(sid);
        Some(sid)
    }
}

/// The `char` column's mark for a session matched to a slot through the
/// game's connection list while the slot reports another ID ([`ConnMatch`];
/// exact, not an inference), and its legend line.
pub const ALTERED_MARK: &str = "!";
pub const ALTERED_LEGEND: &str = "char ! = the game lists this player under another ID; matched exactly by the game's connection list\n";

/// How a Steam session's row was given its slot ([`GameView::shown_slot`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shown {
    /// The slot reports the session's ID.
    Own,
    /// The game's connection list matches the slot to the session; the
    /// slot reports another ID ([`ConnMatch`], marked [`ALTERED_MARK`]).
    Altered,
    /// Paired by timing ([`Pairing`], marked [`PAIRED_MARK`]).
    Paired,
}

/// The `char` column for a Steam session matched to a slot that reports
/// another ID.
pub fn altered_label(p: &SessionPlayer) -> String {
    format!("{ALTERED_MARK}{}", char_label(p))
}

/// How a slot's connection relates to the ID the slot reports (pure,
/// [`classify_conn`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotConn {
    /// No usable connection ID (list unreadable, no entry, an entry that
    /// proves nothing): today's matching by the slot's own ID applies.
    Unknown,
    /// The connection is with the account the slot reports.
    Same(SteamId),
    /// The connection is with a live Steam session other than the ID the
    /// slot reports, which no other slot reports either.
    Altered(SteamId),
    /// The two cannot both be right: the slot reports another live
    /// session, or the local account is named, or another slot reports
    /// the connection's account. A sign of wrong offsets; never re-labels.
    Conflict,
}

/// Each slot's [`SlotConn`] (parallel to `players`), from the validated
/// connection IDs ([`crate::game::conn_ids`], parallel too).
pub fn classify_conn(
    players: &[SessionPlayer],
    conn: &[Option<SteamId>],
    steam_peers: &HashSet<SteamId>,
    local: Option<SteamId>,
) -> Vec<SlotConn> {
    players
        .iter()
        .zip(conn)
        .map(|(p, c)| {
            let Some(c) = *c else {
                return SlotConn::Unknown;
            };
            let own = p.data.steam_id;
            if own == Some(c) {
                return SlotConn::Same(c);
            }
            let own_live = own.is_some_and(|s| steam_peers.contains(&s));
            let elsewhere = players
                .iter()
                .any(|q| q.slot != p.slot && q.data.steam_id == Some(c));
            if Some(c) == local || own_live || elsewhere {
                SlotConn::Conflict
            } else if steam_peers.contains(&c) {
                SlotConn::Altered(c)
            } else {
                SlotConn::Unknown
            }
        })
        .collect()
}

/// The `game_id_altered` detail: slot, the connection's account, the ID the
/// slot reports and that ID's 20-bit instance field (`-` when it does not
/// read), plus ` unproven` before the offsets were confirmed in this game
/// process, and last the kind of the reported ID ([`id_class`]).
pub fn altered_detail(p: &SessionPlayer, conn: SteamId, proven: bool) -> String {
    let (own, inst) = own_id_text(p);
    let tail = if proven { "" } else { " unproven" };
    let class = id_class(p.data.steam_id);
    format!("slot {} {conn} {own} inst {inst}{tail} {class}", p.slot)
}

/// The ID a slot reports, in decimal, and its 20-bit instance field in hex
/// (`-` for both when it does not read).
fn own_id_text(p: &SessionPlayer) -> (String, String) {
    match p.data.steam_id {
        Some(s) => (
            s.to_string(),
            format!("{:x}", crate::game::steam_instance(s)),
        ),
        None => ("-".to_string(), "-".to_string()),
    }
}

/// The `game_id_nonstandard` detail for a slot whose reported ID is an
/// individual ID with other instance bits than an ordinary account's
/// (`None` otherwise): slot, the ID, its instance field.
pub fn nonstandard_detail(p: &SessionPlayer) -> Option<String> {
    let s = p.data.steam_id?;
    if crate::game::standard_id(s.0) {
        return None;
    }
    let (own, inst) = own_id_text(p);
    Some(format!("slot {} {own} inst {inst}", p.slot))
}

/// What one poll of [`ConnMatch`] logs, in order.
#[derive(Debug, PartialEq, Eq)]
pub enum ConnEvent {
    /// `game_conn_ok <entries>`: the first agreeing slot of this game
    /// process; the offsets hold.
    Ok(usize),
    /// `game_conn_unreadable <why>`: the first refused read while slots
    /// were filled, this game process.
    Unreadable(&'static str),
    /// `game_id_altered <detail>` ([`altered_detail`]).
    Altered(String),
    /// `game_id_conflict slot <n>`.
    Conflict(u64),
    /// `game_unpaired slot <n> <steam id> conn_id`: a pairing by timing
    /// replaced by an exact match with another session.
    Unpaired(u64, SteamId),
}

/// Slots matched to Steam sessions through the game's connection list
/// (pure, given each poll's read): the first source of a slot's identity
/// ([`resolve_slot`]). A match of a slot that reports another ID is shown
/// like a [`Pairing`] but exact, so it takes precedence over a pairing of
/// the same slot and is never marked as an inference.
///
/// Nothing is re-labelled until the offsets have proven themselves in this
/// game process: one slot whose connection names the account the slot
/// reports, a live Steam session (`game_conn_ok`). Before that a mismatch
/// is only logged, with `unproven`, and the timing pairing decides.
///
/// A match lasts for the slot's stay while later reads say nothing new (an
/// unreadable list, a missing entry): it was exact when made, and a change
/// of the slot's name or ID starts a new stay. A read that shows the slot's
/// own ID again (`Same`) or a [`SlotConn::Conflict`] ends it. When the
/// matched session ends, the slot is a departure for the rest of its stay.
/// A slot whose connection names the ID it reports (`Same`, a live
/// session) is remembered the same way, so that once proven its identity
/// reads as the connection list's.
#[derive(Default)]
pub struct ConnMatch {
    /// slot → the Steam session matched with it for the slot's stay.
    matched: HashMap<u64, SteamId>,
    /// Slots whose matched session ended, with that session: departures
    /// until the stay ends.
    departed: HashMap<u64, SteamId>,
    /// slot → the live session its connection named when it equalled the
    /// ID the slot reports (`Same`), for the slot's stay.
    same: HashMap<u64, SteamId>,
    /// Slots whose latest telling read was a [`SlotConn::Conflict`] this
    /// stay (a later `Same` or `Altered` read clears it).
    conflicted: HashSet<u64>,
    /// Sessions matched with a slot during their current Steam session
    /// (the display's counterpart of `in_world`).
    world: HashSet<SteamId>,
    /// (slot, session, proven) already logged as `game_id_altered`, and
    /// slots logged as `game_id_conflict`, this stay.
    altered_logged: HashSet<(u64, SteamId, bool)>,
    conflict_logged: HashSet<u64>,
    /// This game process: the offsets proved themselves (`game_conn_ok`
    /// logged); a refused read was logged.
    proven: bool,
    unreadable_logged: bool,
}

impl ConnMatch {
    /// A slot's stay ended: its match ends with it, with no event.
    pub fn stay_ended(&mut self, slot: u64) {
        self.matched.remove(&slot);
        self.departed.remove(&slot);
        self.same.remove(&slot);
        self.conflicted.remove(&slot);
        self.altered_logged.retain(|(s, _, _)| *s != slot);
        self.conflict_logged.remove(&slot);
    }

    /// Every stay ended (detach or end of run).
    pub fn stays_ended(&mut self) {
        self.matched.clear();
        self.departed.clear();
        self.same.clear();
        self.conflicted.clear();
        self.world.clear();
        self.altered_logged.clear();
        self.conflict_logged.clear();
    }

    /// The game process went: the offsets must prove themselves again.
    pub fn detached(&mut self) {
        self.stays_ended();
        self.proven = false;
        self.unreadable_logged = false;
    }

    /// The Steam session matched with `slot`, if any.
    pub fn session_of(&self, slot: u64) -> Option<SteamId> {
        self.matched.get(&slot).copied()
    }

    /// The slot matched with Steam session `id`, if any.
    pub fn slot_of(&self, id: SteamId) -> Option<u64> {
        self.matched
            .iter()
            .find(|(_, s)| **s == id)
            .map(|(slot, _)| *slot)
    }

    /// Whether `slot`'s matched session ended during this stay.
    pub fn departed(&self, slot: u64) -> bool {
        self.departed.contains_key(&slot)
    }

    /// Whether `id` was matched with a slot during its current session.
    pub fn was_matched(&self, id: SteamId) -> bool {
        self.world.contains(&id)
    }

    /// Whether the offsets proved themselves in this game process
    /// (`game_conn_ok`).
    pub fn proven(&self) -> bool {
        self.proven
    }

    /// Whether `slot`'s latest telling read this stay was a conflict.
    pub fn conflicted(&self, slot: u64) -> bool {
        self.conflicted.contains(&slot)
    }

    /// The account the connection list gave `slot` this stay: the session
    /// matched with it, else the one its connection named when equal to
    /// the slot's own ID, else a matched session that has ended. Meaningful
    /// only once [`ConnMatch::proven`].
    pub fn stay_account(&self, slot: u64) -> Option<SteamId> {
        self.matched
            .get(&slot)
            .or_else(|| self.same.get(&slot))
            .or_else(|| self.departed.get(&slot))
            .copied()
    }

    /// Slots matched now or departed after a match (kept out of the timing
    /// pairing), and the sessions matched this Steam session.
    pub fn held(&self) -> (HashSet<u64>, &HashSet<SteamId>) {
        let slots = self
            .matched
            .keys()
            .chain(self.departed.keys())
            .copied()
            .collect();
        (slots, &self.world)
    }

    /// One poll, after the stays' starts and ends. `read`: the connection
    /// list's read when slots were filled (`None` otherwise), as the entry
    /// count or why it was refused; `kinds`: each slot's [`SlotConn`]
    /// (all `Unknown` for a refused read). Matches made here are handed to
    /// `pairs` ([`Pairing::release`]).
    pub fn poll(
        &mut self,
        players: &[SessionPlayer],
        read: Option<Result<usize, &'static str>>,
        kinds: &[SlotConn],
        steam_peers: &HashSet<SteamId>,
        pairs: &mut Pairing,
    ) -> Vec<ConnEvent> {
        let mut out = Vec::new();
        self.world.retain(|id| steam_peers.contains(id));
        match read {
            Some(Err(why)) if !self.unreadable_logged && !players.is_empty() => {
                self.unreadable_logged = true;
                out.push(ConnEvent::Unreadable(why));
            }
            Some(Ok(entries)) if !self.proven && proves(kinds, steam_peers) => {
                self.proven = true;
                out.push(ConnEvent::Ok(entries));
            }
            _ => {}
        }
        for (p, k) in players.iter().zip(kinds) {
            match *k {
                SlotConn::Unknown => {}
                SlotConn::Same(_) | SlotConn::Conflict => {
                    // A match this read does not bear out ends, and its
                    // session no longer counts as having been in the world.
                    if let Some(prev) = self.matched.remove(&p.slot)
                        && *k != SlotConn::Same(prev)
                    {
                        self.world.remove(&prev);
                    }
                    match *k {
                        SlotConn::Same(c) => {
                            self.conflicted.remove(&p.slot);
                            if steam_peers.contains(&c) {
                                self.same.insert(p.slot, c);
                            }
                        }
                        _ => {
                            self.same.remove(&p.slot);
                            self.conflicted.insert(p.slot);
                            if self.conflict_logged.insert(p.slot) {
                                out.push(ConnEvent::Conflict(p.slot));
                            }
                        }
                    }
                }
                SlotConn::Altered(c) => {
                    self.same.remove(&p.slot);
                    self.conflicted.remove(&p.slot);
                    if self.altered_logged.insert((p.slot, c, self.proven)) {
                        out.push(ConnEvent::Altered(altered_detail(p, c, self.proven)));
                    }
                    if self.proven {
                        if let Some(prev) = self.matched.insert(p.slot, c)
                            && prev != c
                        {
                            self.world.remove(&prev);
                        }
                        self.departed.remove(&p.slot);
                        self.world.insert(c);
                        if let Some(other) = pairs.release(p.slot, c) {
                            out.push(ConnEvent::Unpaired(p.slot, other));
                        }
                    }
                }
            }
        }
        // A matched session that ended: the slot is leaving the world.
        let ended: Vec<(u64, SteamId)> = self
            .matched
            .iter()
            .filter(|(_, id)| !steam_peers.contains(id))
            .map(|(s, id)| (*s, *id))
            .collect();
        for (s, id) in ended {
            self.matched.remove(&s);
            self.departed.insert(s, id);
        }
        out
    }
}

/// Whether one validated read proves the connection list's offsets: a slot
/// whose connection names the ID the slot reports, a live Steam session.
pub fn proves(kinds: &[SlotConn], steam_peers: &HashSet<SteamId>) -> bool {
    kinds
        .iter()
        .any(|k| matches!(k, SlotConn::Same(id) if steam_peers.contains(id)))
}

/// Where a slot's Steam account comes from ([`resolve_slot`]). The sources
/// are tried in this order; `Conn` and `Own` are exact and may feed
/// anything, `Timing` only the display and the summary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdSource {
    /// The game's connection list: the account at the other end of the
    /// slot's network connection (the remote client cannot set it), once
    /// the offsets proved themselves in this game process.
    Conn,
    /// The ID the slot reports about itself, naming a live Steam session
    /// this stay (a modified client can write any ID; Steam's session
    /// confirms it), when the connection list gives nothing.
    Own,
    /// Paired by timing with the one Steam session no slot names
    /// ([`Pairing`]): an inference.
    Timing,
    /// The connection list and the reported ID name two different live
    /// sessions, or the local account (`game_id_conflict`), after the
    /// offsets proved themselves: neither is used for anything that acts.
    Conflict,
    /// None of them (a `G` row, or a slot still loading).
    None,
}

impl IdSource {
    /// The word logged in `game_slot_id`.
    pub fn token(self) -> &'static str {
        match self {
            Self::Conn => "conn",
            Self::Own => "own",
            Self::Timing => "timing",
            Self::Conflict => "conflict",
            Self::None => "none",
        }
    }
}

/// One slot's Steam account as the monitor uses it, with its source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotId {
    /// `None` for [`IdSource::Conflict`] and [`IdSource::None`].
    pub id: Option<SteamId>,
    pub source: IdSource,
}

impl SlotId {
    pub const NONE: Self = Self {
        id: None,
        source: IdSource::None,
    };

    /// The account when its source is exact (`Conn` or `Own`): the only
    /// identity that may act on a player or be stored about one.
    pub fn exact(&self) -> Option<SteamId> {
        self.id
            .filter(|_| matches!(self.source, IdSource::Conn | IdSource::Own))
    }
}

/// A slot's identity from its sources (pure), in order: the connection
/// list's account `conn` (used only once `proven`, and never when the
/// slot's reads `conflict`), the slot's own ID `own` when it named a live
/// session, the session paired by `timing`. Before the proof this is
/// exactly the matching by the slot's own ID, then the timing pairing.
pub fn resolve_slot(
    proven: bool,
    conflict: bool,
    conn: Option<SteamId>,
    own: Option<SteamId>,
    timing: Option<SteamId>,
) -> SlotId {
    let at = |id, source| SlotId {
        id: Some(id),
        source,
    };
    if proven && conflict {
        return SlotId {
            id: None,
            source: IdSource::Conflict,
        };
    }
    match (conn.filter(|_| proven), own, timing) {
        (Some(c), _, _) => at(c, IdSource::Conn),
        (None, Some(o), _) => at(o, IdSource::Own),
        (None, None, Some(t)) => at(t, IdSource::Timing),
        (None, None, None) => SlotId::NONE,
    }
}

/// The kind of ID a slot reports, as logged: `standard` (an ordinary
/// individual account's, high 32 bits `0x01100001`: possibly another real
/// account), `nonstandard` (an individual ID with other instance bits, as
/// no ordinary account has) or `unreadable` (not a SteamID64).
pub fn id_class(id: Option<SteamId>) -> &'static str {
    match id {
        None => "unreadable",
        Some(s) if crate::game::standard_id(s.0) => "standard",
        Some(_) => "nonstandard",
    }
}

/// The accounts in the game's connection list (pure, given each poll's
/// read): who the game has a connection with, often before the player has a
/// slot and sometimes before Steam reports a P2P session. Fed only
/// validated reads taken once the list is proven for the game process
/// ([`ConnMatch::proven`]); a refused read, or a poll without a read, keeps
/// the previous state, so an unreadable moment gives no burst of events.
///
/// Tracked by Steam ID, not by entry: an entry the game destroys and
/// recreates for the same account between two reads, or two entries for
/// one account while one is torn down, is one presence. Entries whose ID is
/// not an ordinary individual account's ([`crate::game::standard_id`]) or
/// is the local account's are left out.
///
/// Debounced both ways: an account counts as present once two consecutive
/// validated reads hold it, and as gone once two consecutive validated
/// reads lack it, so one torn read (an entry read mid-update) logs no
/// entry/gone pair.
#[derive(Default)]
pub struct ConnEntries {
    /// Each present account and the handles of its entries at the latest
    /// read that held it (to recognise its slot).
    present: HashMap<SteamId, Vec<u64>>,
    /// The accounts of the latest validated read, with their handles.
    last: HashMap<SteamId, Vec<u64>>,
    /// When the latest validated read was taken.
    read_at: Option<i128>,
    /// Steam persona names of present accounts, once Steam gave them.
    names: HashMap<SteamId, String>,
    /// Accounts in the list (present, or in the latest read) that have had
    /// a live Steam session since their entry appeared
    /// ([`ConnEntries::saw_sessions`]). Live run: the game kept a departed
    /// player's entry until its next session was made (139–161 s after the
    /// Steam session ended), which is no "Connecting..." player.
    had_session: HashSet<SteamId>,
}

/// How long after the latest validated read of the connection list its
/// accounts still show as `N` rows. Once proven, a refused read keeps the
/// state (no burst of events), but on the title screen or a loading screen
/// the list can stay unreadable after everyone left: the rows go rather
/// than show players who may be gone.
pub const CONN_ROWS_STALE_NS: i128 = 3_000_000_000;

impl ConnEntries {
    /// One proven, validated read at `t`: the accounts that appeared and
    /// those that went, each sorted (`game_conn_entry` / `game_conn_gone`).
    pub fn update(
        &mut self,
        entries: &[ConnEntry],
        local: Option<SteamId>,
        t: i128,
    ) -> (Vec<SteamId>, Vec<SteamId>) {
        let mut now: HashMap<SteamId, Vec<u64>> = HashMap::new();
        for e in entries {
            let id = SteamId(e.steam_id);
            if crate::game::standard_id(e.steam_id) && Some(id) != local {
                now.entry(id).or_default().push(e.handle);
            }
        }
        let mut came: Vec<SteamId> = now
            .keys()
            .filter(|id| self.last.contains_key(id) && !self.present.contains_key(id))
            .copied()
            .collect();
        let mut went: Vec<SteamId> = self
            .present
            .keys()
            .filter(|id| !now.contains_key(id) && !self.last.contains_key(id))
            .copied()
            .collect();
        came.sort();
        went.sort();
        for id in &went {
            self.present.remove(id);
        }
        for id in &came {
            self.present.insert(*id, Vec::new());
        }
        for (id, handles) in self.present.iter_mut() {
            if let Some(h) = now.get(id) {
                handles.clone_from(h);
            }
        }
        self.names.retain(|id, _| self.present.contains_key(id));
        self.had_session
            .retain(|id| self.present.contains_key(id) || now.contains_key(id));
        self.last = now;
        self.read_at = Some(t);
        (came, went)
    }

    /// Note the live Steam sessions (`sessions`) of accounts in the list:
    /// such an account shows no `N` row again until its entry has gone.
    pub fn saw_sessions(&mut self, sessions: &HashSet<SteamId>) {
        let listed = self.present.keys().chain(self.last.keys());
        let seen: Vec<SteamId> = listed.filter(|id| sessions.contains(id)).copied().collect();
        self.had_session.extend(seen);
    }

    /// The list is gone with its game process, or the run ends: every
    /// present account, sorted (each a `game_conn_gone`).
    pub fn end(&mut self) -> Vec<SteamId> {
        let mut went: Vec<SteamId> = self.present.drain().map(|(id, _)| id).collect();
        went.sort();
        self.last.clear();
        self.read_at = None;
        self.names.clear();
        self.had_session.clear();
        went
    }

    /// The display's `N` rows at `t`, sorted: present accounts with no
    /// Steam session in `sessions`, none since their entry appeared
    /// ([`ConnEntries::saw_sessions`]), and no filled slot (by the slot's handle,
    /// its matched connection ID in `conn_ids`, parallel to `players`, or
    /// the ID it reports: that slot's player already has a row). None at
    /// all while the latest read is older than [`CONN_ROWS_STALE_NS`], or
    /// while a filled slot has no matched entry (no connection ID, and
    /// neither its handle nor its reported ID is a present account's): its
    /// player may be one of the accounts, and would then show twice.
    pub fn early(
        &self,
        sessions: &HashSet<SteamId>,
        players: &[SessionPlayer],
        conn_ids: &[Option<SteamId>],
        t: i128,
    ) -> Vec<SteamId> {
        if !self.read_at.is_some_and(|r| t - r <= CONN_ROWS_STALE_NS) {
            return Vec::new();
        }
        let conn = |i: usize| conn_ids.get(i).copied().flatten();
        let unmatched = players.iter().enumerate().any(|(i, p)| {
            conn(i).is_none()
                && !p
                    .data
                    .steam_id
                    .is_some_and(|s| self.present.contains_key(&s))
                && !p
                    .net_handle
                    .is_some_and(|h| self.present.values().any(|hs| hs.contains(&h)))
        });
        if unmatched {
            return Vec::new();
        }
        let mut v: Vec<SteamId> = self
            .present
            .iter()
            .filter(|(id, handles)| {
                !sessions.contains(id)
                    && !self.had_session.contains(id)
                    && !players.iter().enumerate().any(|(i, p)| {
                        p.data.steam_id == Some(**id)
                            || conn(i) == Some(**id)
                            || p.net_handle.is_some_and(|h| handles.contains(&h))
                    })
            })
            .map(|(id, _)| *id)
            .collect();
        v.sort();
        v
    }

    /// The persona name kept for `id`, if any.
    pub fn name(&self, id: SteamId) -> Option<&str> {
        self.names.get(&id).map(String::as_str)
    }

    /// Keep `name` for a present account (ignored for any other).
    pub fn set_name(&mut self, id: SteamId, name: String) {
        if self.present.contains_key(&id) {
            self.names.insert(id, name);
        }
    }
}

/// The game reader inside the monitor.
pub struct GameView {
    game: Option<Game>,
    last_attach: Option<Instant>,
    /// Re-resolves of missing bases in the attached game process, and when
    /// the last one ran ([`BASE_RETRIES`]).
    base_retries: u32,
    last_base_retry: Option<Instant>,
    last_recent: Option<Instant>,
    last_block_list: Option<Instant>,
    /// The last block-list read found no valid object (back off to
    /// [`BLOCK_LIST_MISS_EVERY`]).
    block_missed: bool,
    last_searching: Option<Instant>,
    /// An attach error was logged since the last success (one per streak).
    attach_error_logged: bool,
    /// The latest read, for the table.
    pub players: Vec<SessionPlayer>,
    /// The latest identity check of each slot's own ID, parallel to
    /// `players`.
    pub identities: Vec<Identity>,
    /// Each slot's Steam account and its source at the latest poll
    /// ([`resolve_slot`]), parallel to `players`: what every consumer of
    /// "which account is in this slot" reads.
    pub slot_ids: Vec<SlotId>,
    /// slot → the identity last logged as `game_slot_id` this stay.
    logged_slot_id: HashMap<u64, SlotId>,
    /// Slots whose game-side ID is blocked while Steam has no session with
    /// it (index into `players`).
    pub spoofed_blocked: Vec<usize>,
    slots: SlotTracker,
    recent: RecentTracker,
    /// slot → identity last logged for the current stay.
    logged_identity: HashMap<u64, &'static str>,
    /// (slot, game ID) already alerted as a blocked ID.
    alerted: HashSet<(u64, SteamId)>,
    /// Steam IDs that held a slot by an exact identity during their current
    /// Steam session (a slot's own ID with a live session, including a slot
    /// in conflict; the connection list's account once proven).
    in_world: HashSet<SteamId>,
    /// Slots whose identity check said `ok` during the current stay: losing
    /// the session after that is a departure (`leaving`), not a `G` row.
    confirmed: HashSet<u64>,
    /// Slots paired with a Steam session by timing (display only).
    pairs: Pairing,
    /// The connection list's read at the latest poll, taken while slots are
    /// filled or once the list is proven for the game process (`None`
    /// otherwise), and each slot's validated connection ID from it
    /// (parallel to `players`; `crate::game::conn_ids`).
    conn_read: Option<std::result::Result<Vec<ConnEntry>, ConnFail>>,
    pub conn_ids: Vec<Option<SteamId>>,
    /// Each slot's account through the connection list, and the proof of
    /// its offsets in this game process ([`ConnMatch`]).
    conn: ConnMatch,
    /// The accounts in the proven connection list ([`ConnEntries`]).
    entries: ConnEntries,
    /// The display's `N` rows ([`GameView::refresh_entries`]).
    early: Vec<SteamId>,
    /// Whether the proven list read at the last read (`ok`, or the
    /// failure's [`ConnFail::kind`]), as last logged (`game_conn_read`).
    conn_state: Option<&'static str>,
    /// The local Steam account (`GameView::set_local`): an entry naming it
    /// is usable, and a remote slot matched to it is a conflict.
    local: Option<SteamId>,
    /// This player's session role at the latest poll.
    role: Option<SessionRole>,
    /// The game's Recently Played With list at the latest read (every
    /// [`RECENT_EVERY`]), newest first.
    recent_list: Vec<PlayerData>,
    /// This player's join method at the latest poll, and the invasion
    /// search at the latest read (every [`SEARCHING_EVERY`]).
    join: Option<JoinMethod>,
    searching: Option<bool>,
    /// The game's copy of this account's block list at the latest read
    /// (every [`BLOCK_LIST_EVERY`]), and seconds until the game's next
    /// refresh of it; `None` = not readable.
    game_blocked: Option<HashSet<SteamId>>,
    block_refresh_in: Option<f32>,
    /// The accounts `game_blocked` was built from, as the reader's cache
    /// shares them: the set is rebuilt only when the list was read again.
    block_ids: Option<std::sync::Arc<[SteamId]>>,
    /// The block-list count last logged (`game_block_list`) and the
    /// game's timer at the last readable read; `None` until the first
    /// readable read after attach.
    block_logged: Option<(usize, f32)>,
    /// The local session role's events of this run.
    role_log: RoleLog,
    role_empty: RoleEmpty,
}

/// A slot whose player had a matching Steam session this stay and lost it:
/// they are leaving the world (the session ends just before the slot).
pub fn is_leaving(confirmed_this_stay: bool, i: &Identity) -> bool {
    confirmed_this_stay && *i != Identity::Confirmed
}

/// The `game_block_list` detail for a readable block-list read, if it is
/// worth logging. `prev` = (count last logged, timer at the last readable
/// read), `None` for the first read after attach; `now` = (count, timer)
/// of this read. Logged: the first read, and every count change. ` refresh`
/// is appended when the timer went down since the previous read (the
/// game's 5-min refresh wrapped it), so the log shows whether the list
/// changes at refreshes, and whether a refresh drops entries (a rebuild)
/// or only appends.
fn block_list_event(prev: Option<(usize, f32)>, now: (usize, f32)) -> Option<String> {
    let (count, timer) = now;
    match prev {
        None => Some(count.to_string()),
        Some((c, _)) if c == count => None,
        Some((_, t)) if timer < t => Some(format!("{count} refresh")),
        Some(_) => Some(count.to_string()),
    }
}

impl GameView {
    /// The reader, not attached yet (it attaches on a poll).
    pub fn new() -> Self {
        Self {
            game: None,
            last_attach: None,
            base_retries: 0,
            last_base_retry: None,
            last_recent: None,
            last_block_list: None,
            block_missed: false,
            last_searching: None,
            attach_error_logged: false,
            players: Vec::new(),
            identities: Vec::new(),
            slot_ids: Vec::new(),
            logged_slot_id: HashMap::new(),
            spoofed_blocked: Vec::new(),
            slots: SlotTracker::default(),
            recent: RecentTracker::default(),
            logged_identity: HashMap::new(),
            alerted: HashSet::new(),
            in_world: HashSet::new(),
            confirmed: HashSet::new(),
            pairs: Pairing::default(),
            conn_read: None,
            conn_ids: Vec::new(),
            conn: ConnMatch::default(),
            entries: ConnEntries::default(),
            early: Vec::new(),
            conn_state: None,
            local: None,
            role: None,
            recent_list: Vec::new(),
            join: None,
            searching: None,
            game_blocked: None,
            block_refresh_in: None,
            block_ids: None,
            block_logged: None,
            role_log: RoleLog::default(),
            role_empty: RoleEmpty::default(),
        }
    }

    /// Whether the reader is attached.
    pub fn attached(&self) -> bool {
        self.game.is_some()
    }

    /// The attached game, for the full build's monitor hook
    /// (`monitor/hooks_actions.rs`), so its writes and calls reuse this
    /// reader's attach (bases, resolved leave function, block-list cache)
    /// instead of scanning the game a second time.
    #[cfg(feature = "actions")]
    pub fn game(&self) -> Option<&Game> {
        self.game.as_ref()
    }

    /// This player's session role (host, client, joining...) at the latest
    /// poll; `None` while detached or before the session manager exists.
    /// Goes into the snapshot for front ends; the table doesn't show it.
    pub fn session_role(&self) -> Option<SessionRole> {
        self.role
    }

    /// The game's Recently Played With list as last read (refreshed every
    /// few seconds; empty while detached), newest first.
    pub fn recent_players(&self) -> &[PlayerData] {
        &self.recent_list
    }

    /// How this player joined the current world, at the latest poll (kept
    /// for the session, [`crate::game::keep_join_method`]); `None` while
    /// detached or unreadable.
    pub fn join_method(&self) -> Option<JoinMethod> {
        self.join
    }

    /// Whether the game was searching for an invasion at the latest read
    /// (at most once a second); `None` while detached or unreadable.
    pub fn searching_invasion(&self) -> Option<bool> {
        self.searching
    }

    /// The accounts in the game's copy of this account's block list, at
    /// the latest read (at most once a second); `None` while detached or
    /// when the list could not be read.
    pub fn game_blocked(&self) -> Option<&HashSet<SteamId>> {
        self.game_blocked.as_ref()
    }

    /// Seconds until the game next refreshes its block list, at the latest
    /// read; `None` when the list could not be read.
    pub fn block_refresh_in_s(&self) -> Option<f32> {
        self.block_refresh_in
    }

    /// Set the game-wide facts directly (for snapshot tests).
    #[cfg(test)]
    pub fn set_facts_for_tests(
        &mut self,
        role: Option<SessionRole>,
        recent: Vec<PlayerData>,
        join: Option<JoinMethod>,
        searching: Option<bool>,
        blocked: Option<HashSet<SteamId>>,
        block_refresh_in: Option<f32>,
    ) {
        self.role = role;
        self.recent_list = recent;
        self.join = join;
        self.searching = searching;
        self.game_blocked = blocked;
        self.block_refresh_in = block_refresh_in;
        self.block_ids = None;
    }

    /// The game slot whose exact identity ([`SlotId::exact`]: the
    /// connection list's account, else the slot's own ID naming a live
    /// session) is `id`, if any. Never a pairing by timing, never a slot in
    /// conflict.
    /// Two slots reporting one ID (a modified client can write another
    /// present player's ID into its own slot) give that ID no slot by its
    /// report alone: only the connection list's account tells them apart.
    pub fn exact_slot(&self, id: SteamId) -> Option<&SessionPlayer> {
        self.exact_index(id).map(|i| &self.players[i])
    }

    /// The index of [`GameView::exact_slot`]: the one slot whose
    /// connection list account is `id`, else the one slot whose own ID
    /// `id` is, when no other slot reports `id` too.
    fn exact_index(&self, id: SteamId) -> Option<usize> {
        // (first slot, how many) by the connection list, and by own ID.
        let (mut conn, mut own) = ((None, 0), (None, 0));
        for (i, (_, s)) in self.players.iter().zip(&self.slot_ids).enumerate() {
            let n = match s.source {
                _ if s.exact() != Some(id) => continue,
                IdSource::Conn => &mut conn,
                IdSource::Own => &mut own,
                _ => continue,
            };
            n.0.get_or_insert(i);
            n.1 += 1;
        }
        match (conn, own) {
            ((Some(i), 1), _) => Some(i),
            ((_, 0), (Some(i), 1)) if self.reporting(id) == 1 => Some(i),
            _ => None,
        }
    }

    /// How many slots report `id` as their own.
    fn reporting(&self, id: SteamId) -> usize {
        self.players
            .iter()
            .filter(|p| p.data.steam_id == Some(id))
            .count()
    }

    /// For the slot whose identity is `id` through the connection list
    /// while it reports another ID: the kind of the reported ID
    /// ([`id_class`]). `None` for every other slot.
    pub fn altered_class(&self, id: SteamId) -> Option<&'static str> {
        self.players
            .iter()
            .zip(&self.slot_ids)
            .find(|(p, s)| {
                s.source == IdSource::Conn && s.id == Some(id) && p.data.steam_id != Some(id)
            })
            .map(|(p, _)| id_class(p.data.steam_id))
    }

    /// The ID the slot of `id` reports while it is theirs through the
    /// connection list and reports another one (`None`: no such slot, or
    /// the reported ID does not read).
    pub fn altered_reported(&self, id: SteamId) -> Option<SteamId> {
        self.players
            .iter()
            .zip(&self.slot_ids)
            .find(|(p, s)| {
                s.source == IdSource::Conn && s.id == Some(id) && p.data.steam_id != Some(id)
            })
            .and_then(|(p, _)| p.data.steam_id)
    }

    /// Whether `id` has held a slot by an exact identity during its current
    /// Steam session (its own ID, or the connection list's account once
    /// proven; a pairing by timing does not count).
    pub fn was_in_world(&self, id: SteamId) -> bool {
        self.in_world.contains(&id)
    }

    /// Whether `id` holds a slot by an exact identity now or has held one
    /// during its current Steam session (the "probably blocked you" input).
    pub fn held_slot(&self, id: SteamId) -> bool {
        self.exact_slot(id).is_some() || self.was_in_world(id)
    }

    /// The local Steam account, from the monitor (for the connection list).
    pub fn set_local(&mut self, id: SteamId) {
        self.local = Some(id);
    }

    /// For the display: the slot of the player of Steam session `id`, by
    /// its exact identity ([`GameView::exact_slot`]: `Own` when the slot
    /// reports `id`, else `Altered`), else the one slot that reports `id`
    /// when no other identity holds it (a slot in conflict keeps its match
    /// by its own ID), else the slot the connection list matches with it
    /// while the slot reports another ID, else the slot paired with it by
    /// timing. Two slots reporting `id` give neither by the report alone.
    pub fn shown_slot(&self, id: SteamId) -> Option<(&SessionPlayer, Shown)> {
        if let Some(i) = self.exact_index(id) {
            let p = &self.players[i];
            let how = if p.data.steam_id == Some(id) {
                Shown::Own
            } else {
                Shown::Altered
            };
            return Some((p, how));
        }
        if self.reporting(id) == 1
            && let Some((p, _)) = self
                .players
                .iter()
                .zip(&self.slot_ids)
                .find(|(p, s)| p.data.steam_id == Some(id) && s.id.is_none_or(|o| o == id))
        {
            return Some((p, Shown::Own));
        }
        let (slot, how) = match self.conn.slot_of(id) {
            Some(s) => (s, Shown::Altered),
            None => (self.pairs.slot_of(id)?, Shown::Paired),
        };
        self.players
            .iter()
            .find(|p| p.slot == slot)
            .map(|p| (p, how))
    }

    /// For the display: whether `id` has held a slot during its current
    /// Steam session, by its ID, matched by the connection list or paired
    /// by timing.
    pub fn shown_in_world(&self, id: SteamId) -> bool {
        self.in_world.contains(&id) || self.conn.was_matched(id) || self.pairs.was_paired(id)
    }

    /// For the display: the `N` rows as [`GameView::refresh_entries`] last
    /// set them, with the persona name kept for each.
    pub fn early_entries(&self) -> Vec<(SteamId, Option<String>)> {
        self.early
            .iter()
            .map(|&id| (id, self.entries.name(id).map(str::to_string)))
            .collect()
    }

    /// Once a poll, after the slots and the list were read: note which
    /// accounts in the list have a live Steam session in `sessions` (the
    /// same ones the table shows); then the accounts in the proven list
    /// without one now or since their entry appeared, and without a filled
    /// slot ([`ConnEntries::early`]), kept for
    /// [`GameView::early_entries`]; and for each still without a name, ask
    /// `persona` (Steam's cached name, which requests a missing one
    /// without waiting).
    pub fn refresh_entries(
        &mut self,
        sessions: &HashSet<SteamId>,
        t: i128,
        mut persona: impl FnMut(SteamId) -> Option<String>,
    ) {
        self.entries.saw_sessions(sessions);
        self.early = self
            .entries
            .early(sessions, &self.players, &self.conn_ids, t);
        for &id in &self.early {
            if self.entries.name(id).is_none()
                && let Some(n) = persona(id)
            {
                self.entries.set_name(id, n);
            }
        }
    }

    /// The slot's player left the session: their `ok` identity, or the
    /// session matched or paired with the slot, ended during this stay.
    fn departing(&self, slot: u64) -> bool {
        self.confirmed.contains(&slot) || self.conn.departed(slot) || self.pairs.departed(slot)
    }

    /// Players in a slot whose game-side ID has no Steam session and never
    /// had one this stay, and not matched or paired with one (a departure
    /// is [`GameView::leaving`] instead).
    pub fn game_only(&self) -> impl Iterator<Item = (&SessionPlayer, &Identity)> {
        self.players.iter().zip(&self.identities).filter(|(p, i)| {
            **i != Identity::Confirmed
                && !self.departing(p.slot)
                && self.conn.session_of(p.slot).is_none()
                && self.pairs.session_of(p.slot).is_none()
        })
    }

    /// Players still in a slot whose Steam session just ended (their own,
    /// or the one paired with the slot).
    pub fn leaving(&self) -> impl Iterator<Item = &SessionPlayer> {
        self.players
            .iter()
            .zip(&self.identities)
            .filter(|(p, i)| is_leaving(self.departing(p.slot), i))
            .map(|(p, _)| p)
    }

    /// Drop the reader (game restarted); it re-attaches on the next poll.
    pub fn detach(&mut self, store: &Store, t: i128) -> Result<()> {
        if self.game.take().is_some() {
            self.end_stays(store, t)?;
            store.event(t, "game_reader", "detached")?;
        }
        self.players.clear();
        self.identities.clear();
        self.slot_ids.clear();
        self.spoofed_blocked.clear();
        self.conn_read = None;
        self.conn_ids.clear();
        // A new game process proves the connection list's offsets anew.
        self.conn.detached();
        self.role = None;
        self.recent_list.clear();
        self.join = None;
        self.searching = None;
        self.game_blocked = None;
        self.block_refresh_in = None;
        self.block_ids = None;
        self.block_logged = None;
        self.role_log.detached();
        self.role_empty.detached();
        self.last_attach = None;
        self.base_retries = 0;
        self.last_base_retry = None;
        self.last_recent = None;
        self.last_block_list = None;
        self.block_missed = false;
        self.last_searching = None;
        Ok(())
    }

    /// Log a leave for everyone still in a slot (detach or end of run) and
    /// a `game_conn_gone` for every account still in the connection list.
    pub fn end_stays(&mut self, store: &Store, t: i128) -> Result<()> {
        for (slot, k) in self.slots.drain() {
            store.event(t, "game_leave", &leave_detail(slot, &k))?;
        }
        // The connection list goes with the game process (or the run ends).
        for id in self.entries.end() {
            store.event(t, "game_conn_gone", &id.to_string())?;
        }
        self.early.clear();
        self.conn_state = None;
        self.logged_identity.clear();
        self.logged_slot_id.clear();
        self.confirmed.clear();
        // Pairings and matches end with the stays; the sessions are first
        // seen anew.
        self.pairs.detached();
        self.conn.stays_ended();
        // A blocked ID is alerted again in the next game process's stays.
        self.alerted.clear();
        Ok(())
    }

    /// One poll: attach if needed, read the slots, log what changed.
    /// `steam_peers` = Steam's live sessions (active or connecting);
    /// `is_blocked` = Steam's block check. Never fails the monitor on a
    /// read problem; only database errors propagate.
    pub fn poll(
        &mut self,
        steam_peers: &HashSet<SteamId>,
        is_blocked: impl Fn(SteamId) -> bool,
        store: &Store,
        t: i128,
    ) -> Result<()> {
        if self.game.is_none() {
            if self.last_attach.is_some_and(|l| l.elapsed() < ATTACH_RETRY) {
                return Ok(());
            }
            self.last_attach = Some(Instant::now());
            match Game::attach() {
                Ok(g) => {
                    let missing: Vec<&str> = g
                        .bases
                        .iter()
                        .filter(|b| b.addr.is_err())
                        .map(|b| b.name)
                        .collect();
                    let detail = if missing.is_empty() {
                        "on".to_string()
                    } else {
                        format!("on, not found: {}", missing.join(" "))
                    };
                    store.event(t, "game_reader", &detail)?;
                    self.game = Some(g);
                    self.attach_error_logged = false;
                }
                Err(e) => {
                    // Logged once per failure streak, not every retry.
                    if !self.attach_error_logged {
                        store.event(t, "game_reader_error", &format!("{e:#}"))?;
                        self.attach_error_logged = true;
                    }
                    return Ok(());
                }
            }
        }
        // Bases not found at attach are looked for again, a bounded number
        // of times, while none is found.
        if let Some(g) = self.game.as_mut()
            && retry_bases(g.missing_bases(), g.bases.len(), self.base_retries)
            && self
                .last_base_retry
                .or(self.last_attach)
                .is_none_or(|l| l.elapsed() >= ATTACH_RETRY)
            && g.alive()
        {
            self.base_retries += 1;
            self.last_base_retry = Some(Instant::now());
            let found = g.resolve_missing();
            if !found.is_empty() {
                store.event(
                    t,
                    "game_reader",
                    &format!("found later: {}", found.join(" ")),
                )?;
            }
        }
        let Some(game) = &self.game else {
            return Ok(());
        };
        if !game.alive() {
            return self.detach(store, t);
        }
        self.players = game.session_players();
        // The connection list while a slot is filled, and on every poll
        // once it is proven for this game process: it names joining players
        // before they have a slot ([`ConnEntries`]). Before the proof, alone
        // in the world, it would prove nothing.
        // The session manager pointer is read once for both.
        let (conns, role) =
            game.connections_and_role(!self.players.is_empty() || self.conn.proven());
        self.conn_read = conns.map(|c| c.result);
        self.role = role;
        if let Some(detail) = self.role_log.role(self.role) {
            store.event(t, "game_role", &detail)?;
        }
        if let Some(detail) = self.role_empty.poll(self.role, steam_peers.is_empty(), t) {
            store.event(t, "role_empty", &detail)?;
        }
        self.join = crate::game::keep_join_method(self.join, game.join_method(), self.role);
        if self
            .last_searching
            .is_none_or(|l| l.elapsed() >= SEARCHING_EVERY)
        {
            self.last_searching = Some(Instant::now());
            // In someone else's world no search can run: the walk of the
            // effect list is skipped.
            self.searching = if self.role == Some(SessionRole::Client) {
                Some(false)
            } else {
                game.searching_invasion()
            };
        }
        self.slots_read(steam_peers, &is_blocked, store, t)?;
        let Some(game) = &self.game else {
            return Ok(());
        };

        if self.last_recent.is_none_or(|l| l.elapsed() >= RECENT_EVERY) {
            self.last_recent = Some(Instant::now());
            let recent = game.recent_players();
            for i in self.recent.new_entries(&recent) {
                store.insert_game_recent(t, &recent[i])?;
            }
            self.recent_list = recent;
        }
        let block_every = if self.block_missed {
            BLOCK_LIST_MISS_EVERY
        } else {
            BLOCK_LIST_EVERY
        };
        if self
            .last_block_list
            .is_none_or(|l| l.elapsed() >= block_every)
        {
            self.last_block_list = Some(Instant::now());
            let list = game.block_list_shared();
            self.block_missed = list.is_none();
            // An unreadable read is not an event and keeps the last state,
            // so a list readable again is logged only if its count differs.
            if let Some(b) = &list {
                let now = (b.ids.len(), b.timer_s);
                if let Some(detail) = block_list_event(self.block_logged, now) {
                    store.event(t, "game_block_list", &detail)?;
                }
                self.block_logged = Some(now);
            }
            self.block_refresh_in = list.as_ref().map(|b| b.refresh_in_s());
            match list {
                // The same accounts as the set holds unless they were read
                // again (a new allocation).
                Some(b) => {
                    let same = self.game_blocked.is_some()
                        && self
                            .block_ids
                            .as_ref()
                            .is_some_and(|ids| std::sync::Arc::ptr_eq(ids, &b.ids));
                    if !same {
                        self.game_blocked = Some(b.ids.iter().copied().collect());
                    }
                    self.block_ids = Some(b.ids);
                }
                None => {
                    self.game_blocked = None;
                    self.block_ids = None;
                }
            }
        }
        Ok(())
    }

    /// The slots just read (`players`): identities, stays, pairings by
    /// timing, identity changes and blocked IDs, with their events.
    fn slots_read(
        &mut self,
        steam_peers: &HashSet<SteamId>,
        is_blocked: &dyn Fn(SteamId) -> bool,
        store: &Store,
        t: i128,
    ) -> Result<()> {
        identities_into(&self.players, steam_peers, &mut self.identities);
        track_in_world(&mut self.in_world, &self.players, steam_peers);
        // Each slot's connection ID from a validated read; none otherwise.
        self.conn_ids = match &self.conn_read {
            Some(Ok(entries)) => conn_ids(&self.players, entries, steam_peers, self.local),
            _ => vec![None; self.players.len()],
        };

        let ch = self.slots.update(&self.players, t);
        for (slot, k) in &ch.left {
            store.event(t, "game_leave", &leave_detail(*slot, k))?;
            self.logged_identity.remove(slot);
            self.logged_slot_id.remove(slot);
            self.alerted.retain(|(s, _)| s != slot);
            self.confirmed.remove(slot);
            self.pairs.stay_ended(*slot);
            self.conn.stay_ended(*slot);
        }
        for &i in &ch.joined {
            let p = &self.players[i];
            let idt = identity_text(&self.identities[i]);
            store.insert_game_player(t, p, idt, self.conn_ids[i])?;
            store.event(
                t,
                "game_join",
                &format!("slot {} {} {}", p.slot, sid_text(&p.data), p.data.name),
            )?;
            // A reported ID no ordinary account has, whatever the
            // connection list says (once per stay: a change starts a new
            // one).
            if let Some(d) = nonstandard_detail(p) {
                store.event(t, "game_id_nonstandard", &d)?;
            }
            self.logged_identity.insert(p.slot, idt);
            self.pairs.stay_started(p.slot, t);
        }
        // Exact matches through the connection list (`ConnMatch`), before
        // the pairing so a matched slot is no candidate.
        let kinds = classify_conn(&self.players, &self.conn_ids, steam_peers, self.local);
        let read = self.conn_read.as_ref().map(|r| match r {
            Ok(entries) => Ok(entries.len()),
            Err(f) => Err(f.token()),
        });
        let events = self
            .conn
            .poll(&self.players, read, &kinds, steam_peers, &mut self.pairs);
        for e in events {
            let (kind, detail) = match e {
                ConnEvent::Ok(n) => ("game_conn_ok", n.to_string()),
                ConnEvent::Unreadable(why) => ("game_conn_unreadable", why.to_string()),
                ConnEvent::Altered(d) => ("game_id_altered", d),
                ConnEvent::Conflict(slot) => ("game_id_conflict", format!("slot {slot}")),
                ConnEvent::Unpaired(slot, sid) => {
                    ("game_unpaired", format!("slot {slot} {sid} conn_id"))
                }
            };
            store.event(t, kind, &detail)?;
        }
        // Once proven, each change of whether the list reads (`ok`, or the
        // failure's kind): `game_conn_read`. Live run: entries outlived
        // their sessions through each spell without a session; this tells
        // a list the game keeps from reads refused meanwhile.
        if self.conn.proven()
            && let Some(r) = &self.conn_read
        {
            let state = r.as_ref().map_or_else(|f| f.kind(), |_| "ok");
            if self.conn_state != Some(state) {
                self.conn_state = Some(state);
                store.event(t, "game_conn_read", state)?;
            }
        }
        // The accounts in the list, once it is proven (the proving read is
        // the first counted; debounced, see `ConnEntries`):
        // `game_conn_entry` / `game_conn_gone`.
        if self.conn.proven()
            && let Some(Ok(list)) = &self.conn_read
        {
            let (came, went) = self.entries.update(list, self.local, t);
            for id in came {
                store.event(t, "game_conn_entry", &id.to_string())?;
            }
            for id in went {
                store.event(t, "game_conn_gone", &id.to_string())?;
            }
        }
        // Pairings by timing (display only; see `Pairing`). Slots and
        // sessions matched by the connection list are no candidates.
        let (matched, matched_world) = self.conn.held();
        let held: HashSet<u64> = self.confirmed.union(&matched).copied().collect();
        let world: HashSet<SteamId> = self.in_world.union(matched_world).copied().collect();
        let changes = self.pairs.poll(
            &self.players,
            &self.identities,
            &held,
            &world,
            steam_peers,
            t,
        );
        for c in changes {
            match c {
                PairChange::Paired(slot, sid) => {
                    if let Some(p) = self.players.iter().find(|p| p.slot == slot) {
                        store.event(
                            t,
                            "game_paired",
                            &format!("slot {slot} {} {sid} {}", sid_text(&p.data), p.data.name),
                        )?;
                    }
                }
                PairChange::Unpaired(slot, sid, why) => {
                    store.event(t, "game_unpaired", &format!("slot {slot} {sid} {why}"))?;
                }
                PairChange::SessionEnded(..) => {}
            }
        }
        // Identity changes within a stay (usually no_session → ok once
        // Steam's session shows up; ok → leaving as the player departs).
        for (p, i) in self.players.iter().zip(&self.identities) {
            if *i == Identity::Confirmed {
                self.confirmed.insert(p.slot);
            }
            let leaving = is_leaving(self.departing(p.slot), i);
            let idt = if leaving { "leaving" } else { identity_text(i) };
            if self.logged_identity.get(&p.slot) != Some(&idt) {
                self.logged_identity.insert(p.slot, idt);
                let (kind, detail) = if leaving {
                    (
                        "game_leaving",
                        format!("slot {} {}", p.slot, sid_text(&p.data)),
                    )
                } else {
                    (
                        "game_identity",
                        format!("slot {} {} {idt}", p.slot, sid_text(&p.data)),
                    )
                };
                store.event(t, kind, &detail)?;
            }
        }
        // Each slot's identity from its sources, in order (`resolve_slot`);
        // the connection list's account counts as having been in the world.
        self.slot_ids = self
            .players
            .iter()
            .zip(&self.identities)
            .map(|(p, i)| {
                let own = p
                    .data
                    .steam_id
                    .filter(|_| *i == Identity::Confirmed || self.confirmed.contains(&p.slot));
                resolve_slot(
                    self.conn.proven(),
                    self.conn.conflicted(p.slot),
                    self.conn.stay_account(p.slot),
                    own,
                    self.pairs.stay_session(p.slot),
                )
            })
            .collect();
        self.in_world.extend(
            self.slot_ids
                .iter()
                .filter(|s| s.source == IdSource::Conn)
                .filter_map(|s| s.id)
                .filter(|id| steam_peers.contains(id)),
        );
        // `game_slot_id` once per stay and at each change of the identity
        // or its source; nothing until a slot has one.
        for (p, s) in self.players.iter().zip(&self.slot_ids) {
            let last = self.logged_slot_id.get(&p.slot);
            if last == Some(s) || (last.is_none() && s.source == IdSource::None) {
                continue;
            }
            self.logged_slot_id.insert(p.slot, *s);
            let id = s.id.map_or_else(|| "-".to_string(), |i| i.to_string());
            store.event(
                t,
                "game_slot_id",
                &format!("slot {} {id} {}", p.slot, s.source.token()),
            )?;
        }
        // A blocked ID in the game with no Steam session behind it: spoofed.
        // Keyed on the ID the slot reports (whatever its identity's source:
        // a slot naming a blocked player it is not is worth an alert); a
        // pairing or a match changes nothing here, but a slot whose paired
        // or matched session ended is a departure. A slot whose exact
        // identity is a blocked player is that player's live session,
        // blocked by Steam session ID like any other.
        self.spoofed_blocked.clear();
        for (idx, (p, i)) in self.players.iter().zip(&self.identities).enumerate() {
            let Some(sid) = p.data.steam_id else { continue };
            if self.confirmed.contains(&p.slot)
                || self.pairs.departed(p.slot)
                || self.conn.departed(p.slot)
            {
                continue; // a departure, not a spoof
            }
            if *i == Identity::NoSteamSession && is_blocked(sid) {
                self.spoofed_blocked.push(idx);
                if self.alerted.insert((p.slot, sid)) {
                    store.event(
                        t,
                        "game_id_blocked",
                        &format!("slot {} {sid} {}", p.slot, p.data.name),
                    )?;
                }
            }
        }
        Ok(())
    }

    /// One read's slots as if just read from the game (for tests).
    #[cfg(test)]
    pub fn slots_read_for_tests(
        &mut self,
        players: Vec<SessionPlayer>,
        steam_peers: &HashSet<SteamId>,
        is_blocked: &dyn Fn(SteamId) -> bool,
        store: &Store,
        t: i128,
    ) -> Result<()> {
        self.players = players;
        self.conn_read = None;
        self.slots_read(steam_peers, is_blocked, store, t)
    }

    /// As [`GameView::slots_read_for_tests`], with a connection-list read,
    /// taken when [`GameView::poll`] would take it.
    #[cfg(test)]
    pub fn slots_read_with_conn_for_tests(
        &mut self,
        players: Vec<SessionPlayer>,
        conn: std::result::Result<Vec<ConnEntry>, ConnFail>,
        steam_peers: &HashSet<SteamId>,
        store: &Store,
        t: i128,
    ) -> Result<()> {
        self.conn_read = (!players.is_empty() || self.conn.proven()).then_some(conn);
        self.players = players;
        self.slots_read(steam_peers, &|_| false, store, t)
    }
}

fn sid_text(d: &PlayerData) -> String {
    d.steam_id
        .map_or_else(|| format!("?{}", d.steam_id_text), |s| s.to_string())
}

fn leave_detail(slot: u64, k: &SlotKey) -> String {
    format!("slot {slot} {} {}", k.steam_id_text, k.name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const S: i128 = 1_000_000_000;

    fn p(slot: u64, name: &str, sid: &str) -> SessionPlayer {
        SessionPlayer {
            slot,
            character_type: 0,
            team_type: 1,
            data: PlayerData {
                name: name.into(),
                steam_id_text: sid.into(),
                soul_level: 120,
                ..Default::default()
            },
            net_handle: None,
        }
    }

    #[test]
    fn a_new_player_joins_once() {
        let mut t = SlotTracker::default();
        let a = [p(1, "A", "11")];
        assert_eq!(t.update(&a, 0).joined, vec![0]);
        assert_eq!(t.update(&a, S), SlotChanges::default());
    }

    #[test]
    fn a_short_gap_is_not_a_leave() {
        let mut t = SlotTracker::default();
        let a = [p(1, "A", "11")];
        t.update(&a, 0);
        // Loading screen: the slot reads empty for 2 s.
        assert_eq!(t.update(&[], S), SlotChanges::default());
        assert_eq!(t.update(&[], 2 * S), SlotChanges::default());
        assert_eq!(t.update(&a, 2 * S + 1), SlotChanges::default());
    }

    #[test]
    fn a_long_gap_is_a_leave() {
        let mut t = SlotTracker::default();
        t.update(&[p(1, "A", "11")], 0);
        let ch = t.update(&[], LEAVE_AFTER_NS);
        assert_eq!(ch.left.len(), 1);
        assert_eq!(ch.left[0].0, 1);
        assert_eq!(ch.left[0].1.name, "A");
        // Gone for good: nothing more.
        assert_eq!(t.update(&[], 10 * S), SlotChanges::default());
    }

    #[test]
    fn a_changed_identity_is_a_leave_and_a_join() {
        let mut t = SlotTracker::default();
        t.update(&[p(1, "A", "11")], 0);
        let ch = t.update(&[p(1, "A", "22")], S);
        assert_eq!(ch.joined, vec![0]);
        assert_eq!(ch.left.len(), 1);
        assert_eq!(ch.left[0].1.steam_id_text, "11");
    }

    #[test]
    fn gear_or_hp_changes_are_not_logged() {
        let mut t = SlotTracker::default();
        t.update(&[p(1, "A", "11")], 0);
        let mut b = p(1, "A", "11");
        b.data.hp = 5;
        b.data.soul_level = 121;
        b.data.equipment.head = 42;
        assert_eq!(t.update(&[b], S), SlotChanges::default());
    }

    #[test]
    fn drain_ends_every_stay() {
        let mut t = SlotTracker::default();
        t.update(&[p(2, "B", "2"), p(1, "A", "1")], 0);
        let d = t.drain();
        assert_eq!(d.iter().map(|(s, _)| *s).collect::<Vec<_>>(), vec![1, 2]);
        assert_eq!(t.update(&[], 10 * S), SlotChanges::default());
    }

    #[test]
    fn recent_entries_are_logged_once() {
        let mut r = RecentTracker::default();
        let a = p(0, "A", "1").data;
        let b = p(0, "B", "2").data;
        assert_eq!(r.new_entries(std::slice::from_ref(&a)), vec![0]);
        assert_eq!(r.new_entries(&[b.clone(), a.clone()]), vec![0]);
        assert!(r.new_entries(&[b, a]).is_empty());
    }

    #[test]
    fn unmatched_sessions_are_connecting_then_disconnecting() {
        let mut w = HashSet::new();
        let a = SteamId(76561198000000001);
        let mut pa = p(1, "A", "x");
        pa.data.steam_id = Some(a);
        let live: HashSet<SteamId> = [a].into();
        // Steam session, no slot yet.
        track_in_world(&mut w, &[], &live);
        assert_eq!(unmatched_label(w.contains(&a)), "Connecting...");
        // In the world.
        track_in_world(&mut w, std::slice::from_ref(&pa), &live);
        // Left the world, Steam session still open.
        track_in_world(&mut w, &[], &live);
        assert_eq!(unmatched_label(w.contains(&a)), "Disconnecting...");
        // Steam session ended; a new session starts as connecting again.
        track_in_world(&mut w, &[], &HashSet::new());
        track_in_world(&mut w, &[], &live);
        assert_eq!(unmatched_label(w.contains(&a)), "Connecting...");
    }

    #[test]
    fn a_slot_without_a_steam_session_is_not_in_world() {
        let mut w = HashSet::new();
        let mut pa = p(1, "A", "x");
        pa.data.steam_id = Some(SteamId(5));
        track_in_world(&mut w, &[pa], &HashSet::new());
        assert!(w.is_empty());
    }

    #[test]
    fn losing_the_session_after_ok_is_leaving_not_a_spoof() {
        assert!(is_leaving(true, &Identity::NoSteamSession));
        assert!(!is_leaving(true, &Identity::Confirmed));
        // Never confirmed this stay: still a `G` row.
        assert!(!is_leaving(false, &Identity::NoSteamSession));
    }

    #[test]
    fn block_list_count_is_logged_first_and_on_change() {
        // First read after attach.
        assert_eq!(block_list_event(None, (3, 10.0)), Some("3".into()));
        // Same count: nothing, whether or not the timer wrapped.
        assert_eq!(block_list_event(Some((3, 10.0)), (3, 11.0)), None);
        assert_eq!(block_list_event(Some((3, 299.5)), (3, 0.4)), None);
        // A change between refreshes.
        assert_eq!(
            block_list_event(Some((3, 10.0)), (4, 11.0)),
            Some("4".into())
        );
    }

    #[test]
    fn a_change_at_a_timer_wrap_is_marked_refresh() {
        assert_eq!(
            block_list_event(Some((3, 299.5)), (2, 0.4)),
            Some("2 refresh".into())
        );
        assert_eq!(
            block_list_event(Some((3, 299.5)), (4, 0.4)),
            Some("4 refresh".into())
        );
        // The first read has no previous timer to compare.
        assert_eq!(block_list_event(None, (0, 0.0)), Some("0".into()));
    }

    /// The session role a [`role_token`] names (tests only).
    fn role_of(token: &str) -> Option<SessionRole> {
        use SessionRole as R;
        match token {
            "unreadable" => None,
            "none" => Some(R::None),
            "creating" => Some(R::Creating),
            "host" => Some(R::Host),
            "joining" => Some(R::Joining),
            "client" => Some(R::Client),
            "leaving" => Some(R::Leaving),
            other => panic!("no such token in the tests: {other}"),
        }
    }

    #[test]
    fn a_role_held_with_nobody_listed_is_logged_when_it_ends() {
        const S: i128 = 1_000_000_000;
        let mut r = RoleEmpty::default();
        fn poll(r: &mut RoleEmpty, role: &str, nobody: bool, t: i128) -> Option<String> {
            r.poll(role_of(role), nobody, t)
        }
        // Alone, and a short empty stretch while joining: nothing.
        assert_eq!(poll(&mut r, "none", true, 0), None);
        assert_eq!(poll(&mut r, "joining", true, S), None);
        assert_eq!(poll(&mut r, "client", false, 6 * S), None);
        assert_eq!(poll(&mut r, "none", true, 20 * S), None);
        // Host with a player, who leaves; the role stays for 48 s.
        assert_eq!(poll(&mut r, "host", false, 30 * S), None);
        assert_eq!(poll(&mut r, "host", true, 32 * S), None);
        assert_eq!(poll(&mut r, "host", true, 60 * S), None);
        assert_eq!(
            poll(&mut r, "none", true, 80 * S),
            Some("host 48.0 then none".into())
        );
        // Ended by a player arriving; a change of role ends a stretch too.
        assert_eq!(poll(&mut r, "host", true, 100 * S), None);
        assert_eq!(
            poll(&mut r, "host", false, 115 * S),
            Some("host 15.0 then player".into())
        );
        assert_eq!(poll(&mut r, "creating", true, 200 * S), None);
        assert_eq!(
            poll(&mut r, "host", true, 212 * S),
            Some("creating 12.0 then host".into())
        );
        // A failed role holds too, under its token; unreadable ends it.
        assert_eq!(r.poll(Some(SessionRole::Failed(5)), true, 213 * S), None);
        assert_eq!(
            poll(&mut r, "unreadable", true, 230 * S),
            Some("failed_5 17.0 then unreadable".into())
        );
        // A detach drops the open stretch; unreadable is no role.
        poll(&mut r, "host", true, 240 * S);
        r.detached();
        assert_eq!(poll(&mut r, "unreadable", true, 300 * S), None);
        assert_eq!(poll(&mut r, "none", true, 400 * S), None);
        // Bounded: one `capped` after the last line, then nothing.
        let mut r = RoleEmpty::default();
        let mut lines = Vec::new();
        for i in 0..(ROLE_EMPTY_PER_RUN as i128 + 5) {
            poll(&mut r, "host", true, i * 100 * S);
            lines.extend(poll(&mut r, "none", true, i * 100 * S + 20 * S));
        }
        assert_eq!(lines.len(), ROLE_EMPTY_PER_RUN + 1);
        assert_eq!(lines.last().map(String::as_str), Some("capped"));
    }

    #[test]
    fn the_role_is_logged_when_it_changes() {
        let mut d = RoleLog::default();
        assert_eq!(role_token(None), "unreadable");
        assert_eq!(role_token(Some(SessionRole::Failed(5))), "failed_5");
        assert_eq!(role_token(Some(SessionRole::Unknown(9))), "unknown_9");
        assert_eq!(role_token(Some(SessionRole::Joining)), "joining");
        assert_eq!(d.role(role_of("none")), Some("none".to_string()));
        assert_eq!(d.role(role_of("none")), None);
        assert!(d.role(role_of("joining")).is_some());
        // After a detach the first role is logged again.
        d.detached();
        assert!(d.role(role_of("joining")).is_some());
        // A flickering role is capped per run.
        let mut n = 0;
        let mut capped = 0;
        for i in 0..CHANGES_PER_RUN + 10 {
            match d.role(role_of(if i % 2 == 0 { "host" } else { "unreadable" })) {
                Some(c) if c == "capped" => capped += 1,
                Some(_) => n += 1,
                None => {}
            }
        }
        // Three written before; the rest up to the cap, then one note.
        assert_eq!((n, capped), (CHANGES_PER_RUN - 3, 1));
    }

    #[test]
    fn a_blocked_id_is_alerted_again_after_a_game_restart() {
        let dir = std::env::temp_dir().join(format!("ds3sm-gameview-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir.join("run.sqlite")).unwrap();
        let mut g = GameView::new();
        g.alerted.insert((1, SteamId(76561198000000001)));
        g.end_stays(&store, 0).unwrap();
        assert!(g.alerted.is_empty());
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn char_label_has_name_level_and_team() {
        assert_eq!(char_label(&p(1, "Knight", "1")), "Knight SL120 host");
        assert_eq!(paired_label(&p(1, "Knight", "1")), "~Knight SL120 host");
    }

    /// Accounts of the pairing tests (made up), and an ID of the kind a
    /// modified client puts in its slot: not an ordinary account's
    /// instance bits, no Steam session.
    const A: SteamId = SteamId(76561198000000101);
    const B: SteamId = SteamId(76561198000000102);
    const C: SteamId = SteamId(76561198000000103);
    const X: SteamId = SteamId(0x0111_4881_0000_0201);
    const Y: SteamId = SteamId(0x0111_4881_0000_0202);

    /// A slot holding game-side ID `id`.
    fn ps(slot: u64, name: &str, id: SteamId) -> SessionPlayer {
        let mut s = p(slot, name, &format!("{:016x}", id.0));
        s.data.steam_id = Some(id);
        s
    }

    /// The game reader fed slot reads directly, with a run file for its
    /// events.
    struct PairRig {
        g: GameView,
        store: Store,
        dir: PathBuf,
    }

    impl PairRig {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("ds3sm-pairing-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let store = Store::open(&dir.join("run.sqlite")).unwrap();
            Self {
                g: GameView::new(),
                store,
                dir,
            }
        }

        /// One poll at `t` s: these slots, these live Steam sessions, every
        /// game-side ID blocked if `blocked`.
        fn poll(&mut self, t: f64, slots: &[SessionPlayer], live: &[SteamId], blocked: bool) {
            let live: HashSet<SteamId> = live.iter().copied().collect();
            self.g
                .slots_read_for_tests(
                    slots.to_vec(),
                    &live,
                    &|_| blocked,
                    &self.store,
                    (t * 1e9) as i128,
                )
                .unwrap();
        }

        /// Polls every half second from `from` up to (not including) `to`.
        fn run(&mut self, from: f64, to: f64, slots: &[SessionPlayer], live: &[SteamId]) {
            let mut t = from;
            while t < to {
                self.poll(t, slots, live, false);
                t += 0.5;
            }
        }

        fn events(&self, kind: &str) -> Vec<String> {
            self.store
                .conn_for_tests()
                .prepare("SELECT detail FROM event WHERE kind = ?1 ORDER BY rowid")
                .unwrap()
                .query_map([kind], |r| r.get(0))
                .unwrap()
                .collect::<std::result::Result<_, _>>()
                .unwrap()
        }

        /// The slot shown on Steam session `id`'s row, and whether by timing.
        fn shown(&self, id: SteamId) -> Option<(u64, bool)> {
            self.g
                .shown_slot(id)
                .map(|(p, by)| (p.slot, by == Shown::Paired))
        }

        /// The slot shown on Steam session `id`'s row, and how.
        fn shown_how(&self, id: SteamId) -> Option<(u64, Shown)> {
            self.g.shown_slot(id).map(|(p, by)| (p.slot, by))
        }

        /// One poll with a connection-list read.
        fn poll_conn(
            &mut self,
            t: f64,
            slots: &[SessionPlayer],
            conn: std::result::Result<Vec<ConnEntry>, ConnFail>,
            live: &[SteamId],
        ) {
            let live: HashSet<SteamId> = live.iter().copied().collect();
            self.g
                .slots_read_with_conn_for_tests(
                    slots.to_vec(),
                    conn,
                    &live,
                    &self.store,
                    (t * 1e9) as i128,
                )
                .unwrap();
        }

        /// Polls every half second with the same connection-list read.
        fn run_conn(
            &mut self,
            from: f64,
            to: f64,
            slots: &[SessionPlayer],
            conn: &[ConnEntry],
            live: &[SteamId],
        ) {
            let mut t = from;
            while t < to {
                self.poll_conn(t, slots, Ok(conn.to_vec()), live);
                t += 0.5;
            }
        }

        fn game_only(&self) -> Vec<u64> {
            self.g.game_only().map(|(p, _)| p.slot).collect()
        }
    }

    impl Drop for PairRig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// The observed case: Steam's session with the player's account starts,
    /// 20 s later a slot appears under another ID. Paired once the two have
    /// been the only candidates for the hold, not before; the session's row
    /// then shows the slot (marked), the slot is no `G` row, and the world
    /// counts for the display but not for the exact ID.
    #[test]
    fn a_lone_slot_and_session_are_paired_after_the_hold() {
        let mut r = PairRig::new("hold");
        let x = [ps(1, "Modded", X)];
        r.run(0.0, 20.0, &[], &[A]);
        assert!(!r.g.shown_in_world(A));
        r.run(20.0, 30.0, &x, &[A]);
        assert_eq!(r.shown(A), None);
        assert_eq!(r.game_only(), [1]);
        assert!(r.events("game_paired").is_empty());
        r.poll(30.0, &x, &[A], false);
        assert_eq!(
            r.events("game_paired"),
            [format!("slot 1 {} {A} Modded", X.0)]
        );
        assert_eq!(r.shown(A), Some((1, true)));
        assert!(r.game_only().is_empty());
        assert!(r.g.shown_in_world(A));
        assert!(!r.g.was_in_world(A));
        // The slot empties (after the leave delay): the pairing ends with
        // the stay, with no `game_unpaired`; the session's row is
        // `Disconnecting...` while Steam winds it down.
        r.run(30.5, 34.0, &[], &[A]);
        assert_eq!(r.events("game_leave").len(), 1);
        assert_eq!(r.shown(A), None);
        assert!(r.g.shown_in_world(A));
        assert!(r.events("game_unpaired").is_empty());
        // The session ends; a new one starts as connecting again.
        r.poll(35.0, &[], &[], false);
        r.poll(36.0, &[], &[A], false);
        assert!(!r.g.shown_in_world(A));
    }

    /// A second slotless session (a refused join) or a second candidate
    /// slot: nothing is paired until one of each remains, and then only
    /// after the hold counted from that moment.
    #[test]
    fn two_candidates_pair_nothing_until_one_remains() {
        let mut r = PairRig::new("two");
        let x = [ps(1, "Modded", X)];
        r.run(0.0, 20.0, &[], &[A, B]);
        r.run(20.0, 40.0, &x, &[A, B]);
        assert!(r.events("game_paired").is_empty());
        // B's join is refused and its session ends.
        r.run(40.0, 50.0, &x, &[A]);
        assert!(r.events("game_paired").is_empty());
        r.poll(50.0, &x, &[A], false);
        assert_eq!(r.shown(A), Some((1, true)));

        let mut r = PairRig::new("two-slots");
        let both = [ps(1, "Modded", X), ps(2, "Other", Y)];
        r.run(0.0, 10.0, &[], &[A]);
        r.run(10.0, 30.0, &both, &[A]);
        assert!(r.events("game_paired").is_empty());
        // Y's slot empties: it stays a candidate until its stay ends (after
        // the leave delay, at 32.5 s), and the hold counts from then.
        let one = &both[..1];
        r.run(30.0, 42.5, one, &[A]);
        assert_eq!(r.events("game_leave").len(), 1);
        assert!(r.events("game_paired").is_empty());
        r.poll(42.5, one, &[A], false);
        assert_eq!(r.shown(A), Some((1, true)));
    }

    /// A slot that was there before the session was first seen is not that
    /// session's player joining: never paired.
    #[test]
    fn a_slot_seen_before_its_session_is_not_paired() {
        let mut r = PairRig::new("before");
        let x = [ps(1, "Modded", X)];
        r.run(0.0, 5.0, &x, &[]);
        r.run(5.0, 60.0, &x, &[A]);
        assert!(r.events("game_paired").is_empty());
        assert_eq!(r.game_only(), [1]);
        // First seen in the same poll: not before either.
        let mut r = PairRig::new("same-poll");
        r.run(0.0, 60.0, &x, &[A]);
        assert!(r.events("game_paired").is_empty());
    }

    /// An ordinary slot whose session Steam lists a few seconds late is
    /// never paired; one listed later than the hold is, wrongly, and the
    /// pairing is dissolved (`game_unpaired ... id_confirmed`) the moment
    /// Steam lists its own session, never to be paired again this stay.
    /// Another slot carrying the paired session's ID dissolves it too.
    #[test]
    fn a_late_confirmed_slot_dissolves_a_wrong_pairing() {
        let mut r = PairRig::new("late");
        let b = [ps(1, "Ordinary", B)];
        r.run(0.0, 20.0, &[], &[A]);
        r.run(20.0, 25.0, &b, &[A]);
        r.run(25.0, 60.0, &b, &[A, B]);
        assert!(r.events("game_paired").is_empty());
        assert_eq!(r.shown(B), Some((1, false)));

        let mut r = PairRig::new("wrong");
        r.run(0.0, 20.0, &[], &[A]);
        r.run(20.0, 30.5, &b, &[A]);
        assert_eq!(r.shown(A), Some((1, true)));
        r.poll(40.0, &b, &[A, B], false);
        assert_eq!(
            r.events("game_unpaired"),
            [format!("slot 1 {A} id_confirmed")]
        );
        assert_eq!(r.shown(A), None);
        assert_eq!(r.shown(B), Some((1, false)));
        // A's row reads `Connecting...` again, not `Disconnecting...`.
        assert!(!r.g.shown_in_world(A));
        // Steam drops B's session again: the slot is a departure, not
        // paired anew.
        r.run(41.0, 60.0, &b, &[A]);
        assert_eq!(r.events("game_paired").len(), 1);
        assert_eq!(r.g.leaving().map(|p| p.slot).collect::<Vec<_>>(), [1]);

        let mut r = PairRig::new("elsewhere");
        let x = [ps(1, "Modded", X)];
        r.run(0.0, 20.0, &[], &[A]);
        r.run(20.0, 30.5, &x, &[A]);
        assert_eq!(r.shown(A), Some((1, true)));
        let both = [ps(1, "Modded", X), ps(2, "Real", A)];
        r.poll(31.0, &both, &[A], false);
        assert_eq!(
            r.events("game_unpaired"),
            [format!("slot 1 {A} id_elsewhere")]
        );
        assert_eq!(r.shown(A), Some((2, false)));
        assert_eq!(r.game_only(), [1]);
        r.run(31.5, 60.0, &x, &[A]);
        assert_eq!(r.events("game_paired").len(), 1);
    }

    /// The paired session ends while the slot is still filled: the slot is
    /// a departure (`game_leaving`, an `L` row), not a `G` row and not a
    /// blocked-ID alert, with no `game_unpaired`. While paired, the
    /// blocked-ID check keeps to the slot's own ID.
    #[test]
    fn the_paired_session_ending_makes_the_slot_a_departure() {
        let mut r = PairRig::new("departure");
        let x = [ps(1, "Modded", X)];
        r.run(0.0, 20.0, &[], &[A]);
        r.run(20.0, 30.5, &x, &[A]);
        assert_eq!(r.shown(A), Some((1, true)));
        r.poll(31.0, &x, &[A], true);
        assert_eq!(r.g.spoofed_blocked, [0]);
        r.poll(32.0, &x, &[], true);
        assert!(r.g.spoofed_blocked.is_empty());
        assert!(r.game_only().is_empty());
        assert_eq!(r.g.leaving().map(|p| p.slot).collect::<Vec<_>>(), [1]);
        assert_eq!(r.events("game_leaving"), [format!("slot 1 {}", X.0)]);
        assert!(r.events("game_unpaired").is_empty());
        r.poll(33.0, &x, &[], true);
        assert!(r.g.spoofed_blocked.is_empty());
        assert!(r.game_only().is_empty());
    }

    /// With one pairing established, new joiners leave it alone, and a
    /// second player with an altered ID is paired once that player's slot
    /// and session are the only candidates left.
    #[test]
    fn an_established_pairing_survives_and_a_second_one_follows() {
        let mut r = PairRig::new("second");
        let x = ps(1, "Modded", X);
        r.run(0.0, 20.0, &[], &[A]);
        r.run(20.0, 30.5, std::slice::from_ref(&x), &[A]);
        assert_eq!(r.shown(A), Some((1, true)));
        // B joins normally (slotless for 20 s, then its own slot); C is a
        // second altered-ID player, slotless until its slot appears.
        r.run(30.5, 50.0, std::slice::from_ref(&x), &[A, B, C]);
        assert_eq!(r.shown(A), Some((1, true)));
        let b = ps(2, "Ordinary", B);
        let y = ps(3, "Modded2", Y);
        r.run(50.0, 60.0, &[x.clone(), b.clone()], &[A, B, C]);
        r.run(60.0, 70.0, &[x.clone(), b.clone(), y.clone()], &[A, B, C]);
        assert_eq!(r.shown(C), None);
        r.poll(70.0, &[x, b, y], &[A, B, C], false);
        assert_eq!(r.shown(A), Some((1, true)));
        assert_eq!(r.shown(B), Some((2, false)));
        assert_eq!(r.shown(C), Some((3, true)));
        assert_eq!(r.events("game_paired").len(), 2);
        assert!(r.events("game_unpaired").is_empty());
        assert!(r.game_only().is_empty());
    }

    /// A slot holding game-side ID `id` whose connection handle is `h`.
    fn ph(slot: u64, name: &str, id: SteamId, h: u64) -> SessionPlayer {
        SessionPlayer {
            net_handle: Some(h),
            ..ps(slot, name, id)
        }
    }

    fn entry(handle: u64, id: SteamId) -> ConnEntry {
        ConnEntry {
            handle,
            steam_id: id.0,
        }
    }

    /// Before any slot agreed with its connection in this game process, a
    /// mismatch is only logged (`unproven`, once per stay) and the timing
    /// pairing decides the display, as without the list.
    #[test]
    fn nothing_is_relabelled_before_a_slot_agreed() {
        let mut r = PairRig::new("conn-unproven");
        let x = [ph(1, "Modded", X, 10)];
        let list = [entry(10, A)];
        r.run_conn(0.0, 20.0, &[], &list, &[A]);
        r.run_conn(20.0, 30.0, &x, &list, &[A]);
        assert_eq!(
            r.events("game_id_altered"),
            [format!(
                "slot 1 {A} {} inst 14881 unproven nonstandard",
                X.0
            )]
        );
        assert!(r.events("game_conn_ok").is_empty());
        assert_eq!(r.shown_how(A), None);
        assert_eq!(r.game_only(), [1]);
        r.poll_conn(30.0, &x, Ok(list.to_vec()), &[A]);
        assert_eq!(r.shown_how(A), Some((1, Shown::Paired)));
        assert_eq!(r.events("game_paired").len(), 1);
        assert_eq!(r.events("game_id_altered").len(), 1);
    }

    /// A slot whose ID text is blank is its connection's account, like any
    /// slot whose reported ID is not its own.
    #[test]
    fn a_slot_with_a_blank_id_is_its_connections_account() {
        let mut r = PairRig::new("conn-blank");
        let b = ph(2, "Ordinary", B, 11);
        let blank = SessionPlayer {
            net_handle: Some(10),
            ..p(1, "Blank", "")
        };
        let both = [blank, b.clone()];
        let list = [entry(10, A), entry(11, B)];
        r.run_conn(0.0, 20.0, std::slice::from_ref(&b), &list, &[A, B]);
        r.run_conn(20.0, 60.0, &both, &list, &[A, B]);
        assert_eq!(
            r.events("game_id_altered"),
            [format!("slot 1 {A} - inst - unreadable")]
        );
        assert_eq!(r.shown_how(A), Some((1, Shown::Altered)));
        assert_eq!(r.shown_how(B), Some((2, Shown::Own)));
        assert!(r.game_only().is_empty());
        assert!(r.g.shown_in_world(A));
    }

    /// Once an ordinary slot agreed (`game_conn_ok`), a slot reporting
    /// another ID is matched exactly to its connection's session: shown
    /// with the altered mark, logged once per stay, no `G` row and never a
    /// pairing candidate; the slot is the connection's account for
    /// everything exact (`was_in_world`, `exact_slot`), while no slot
    /// reports its account's ID. The matched session
    /// ending makes it a departure.
    #[test]
    fn after_an_agreeing_slot_a_differing_slot_is_matched_exactly() {
        let mut r = PairRig::new("conn-proven");
        let b = ph(2, "Ordinary", B, 11);
        let x = ph(1, "Modded", X, 10);
        let both = [x.clone(), b.clone()];
        let list = [entry(10, A), entry(11, B)];
        r.run_conn(0.0, 20.0, std::slice::from_ref(&b), &list, &[A, B]);
        assert_eq!(r.events("game_conn_ok"), ["2"]);
        r.run_conn(20.0, 60.0, &both, &list, &[A, B]);
        assert_eq!(
            r.events("game_id_altered"),
            [format!("slot 1 {A} {} inst 14881 nonstandard", X.0)]
        );
        assert_eq!(r.events("game_conn_ok").len(), 1);
        assert_eq!(r.shown_how(A), Some((1, Shown::Altered)));
        assert_eq!(r.shown_how(B), Some((2, Shown::Own)));
        assert!(r.game_only().is_empty());
        assert!(r.events("game_paired").is_empty());
        assert!(r.g.shown_in_world(A));
        assert!(r.g.was_in_world(A));
        assert_eq!(r.g.exact_slot(A).map(|p| p.slot), Some(1));
        assert!(!r.g.players.iter().any(|p| p.data.steam_id == Some(A)));
        // A new stay of the slot is logged again.
        r.run_conn(60.0, 64.0, std::slice::from_ref(&b), &list, &[A, B]);
        assert_eq!(r.events("game_leave").len(), 1);
        assert_eq!(r.shown_how(A), None);
        assert!(r.g.shown_in_world(A));
        r.run_conn(64.0, 66.0, &both, &list, &[A, B]);
        assert_eq!(r.events("game_id_altered").len(), 2);
        assert_eq!(r.shown_how(A), Some((1, Shown::Altered)));
        // A's session ends while the slot is still filled: a departure.
        r.poll_conn(66.0, &both, Ok(list.to_vec()), &[B]);
        assert_eq!(r.g.leaving().map(|p| p.slot).collect::<Vec<_>>(), [1]);
        assert!(r.game_only().is_empty());
        assert_eq!(r.events("game_leaving"), [format!("slot 1 {}", X.0)]);
        r.run_conn(66.5, 70.0, &both, &list, &[B]);
        assert!(r.game_only().is_empty());
        assert!(r.events("game_paired").is_empty());
    }

    /// A pairing by timing made before the proof is replaced by the exact
    /// match once the proof comes: quietly for the same session, with
    /// `game_unpaired ... conn_id` for another one.
    #[test]
    fn an_exact_match_replaces_a_pairing() {
        let mut r = PairRig::new("conn-replace");
        let x = ph(1, "Modded", X, 10);
        let b = ph(2, "Ordinary", B, 11);
        r.run_conn(0.0, 20.0, &[], &[entry(10, A)], &[A]);
        r.run_conn(20.0, 30.5, std::slice::from_ref(&x), &[entry(10, A)], &[A]);
        assert_eq!(r.shown_how(A), Some((1, Shown::Paired)));
        let list = [entry(10, A), entry(11, B)];
        r.run_conn(30.5, 32.0, &[x.clone(), b.clone()], &list, &[A, B]);
        assert_eq!(r.shown_how(A), Some((1, Shown::Altered)));
        assert!(r.events("game_unpaired").is_empty());

        let mut r = PairRig::new("conn-replace-other");
        r.run_conn(0.0, 20.0, &[], &[entry(10, C)], &[A]);
        r.run_conn(20.0, 30.5, std::slice::from_ref(&x), &[entry(10, C)], &[A]);
        assert_eq!(r.shown_how(A), Some((1, Shown::Paired)));
        let list = [entry(10, C), entry(11, B)];
        r.run_conn(30.5, 32.0, &[x, b], &list, &[A, B, C]);
        assert_eq!(r.events("game_unpaired"), [format!("slot 1 {A} conn_id")]);
        assert_eq!(r.shown_how(C), Some((1, Shown::Altered)));
        assert_eq!(r.shown_how(A), None);
        assert!(!r.g.shown_in_world(A));
    }

    /// Equal IDs change nothing but prove the offsets.
    #[test]
    fn equal_ids_change_nothing() {
        let mut r = PairRig::new("conn-equal");
        let b = [ph(1, "Ordinary", B, 11)];
        r.run_conn(0.0, 30.0, &b, &[entry(11, B)], &[B]);
        assert_eq!(r.events("game_conn_ok"), ["1"]);
        assert!(r.events("game_id_altered").is_empty());
        assert!(r.events("game_id_conflict").is_empty());
        assert_eq!(r.shown_how(B), Some((1, Shown::Own)));
        assert!(r.g.was_in_world(B));
        assert!(r.game_only().is_empty());
    }

    /// The accounts in the list, by Steam ID: an entry recreated with
    /// another handle, or two entries for one account, are one presence;
    /// non-standard IDs and the local account are left out; a present
    /// account with a session or a slot (by handle or reported ID) has a
    /// row already.
    #[test]
    fn conn_entries_are_tracked_by_account() {
        const S: i128 = 1_000_000_000;
        let local = SteamId(76561198000000199);
        let mut e = ConnEntries::default();
        let first = [entry(11, B), entry(10, A), entry(12, X), entry(13, local)];
        // Present from the second read holding them on.
        assert_eq!(e.update(&first, Some(local), S), (vec![], vec![]));
        assert_eq!(e.update(&first, Some(local), 2 * S), (vec![A, B], vec![]));
        // A's entry recreated with a new handle, and a second one for A.
        let now = [entry(14, A), entry(11, B), entry(15, A)];
        assert_eq!(e.update(&now, Some(local), 3 * S), (vec![], vec![]));
        let none = HashSet::new();
        let t = 3 * S;
        assert_eq!(e.early(&none, &[], &[], t), [A, B]);
        assert_eq!(e.early(&[B].into(), &[], &[], t), [A]);
        // A slot holding A's connection (another reported ID), or reporting
        // B, or matched to B by the list.
        assert_eq!(e.early(&none, &[ph(1, "Modded", X, 15)], &[None], t), [B]);
        assert_eq!(e.early(&none, &[ps(2, "Ordinary", B)], &[None], t), [A]);
        assert_eq!(e.early(&none, &[ps(2, "Ordinary", X)], &[Some(B)], t), [A]);
        // A slot matched to no entry: it may be one of them, so no rows.
        assert!(e.early(&none, &[ps(2, "Other", X)], &[None], t).is_empty());
        assert!(
            e.early(&none, &[ph(2, "Other", X, 99)], &[None], t)
                .is_empty()
        );
        // No rows once the latest read is a few seconds old.
        assert_eq!(e.early(&none, &[], &[], t + CONN_ROWS_STALE_NS), [A, B]);
        assert!(
            e.early(&none, &[], &[], t + CONN_ROWS_STALE_NS + 1)
                .is_empty()
        );
        // B had a session while listed: no row after it ends either; a
        // session of an account not in the list is not kept.
        let mut e2 = ConnEntries::default();
        e2.update(&now, Some(local), t);
        e2.update(&now, Some(local), t);
        e2.saw_sessions(&[B, C].into());
        assert_eq!(e2.early(&none, &[], &[], t), [A]);
        assert!(!e2.had_session.contains(&C));
        // Names only for present accounts, dropped when they go.
        e.set_name(C, "Gamma".into());
        e.set_name(A, "Alpha".into());
        assert_eq!((e.name(A), e.name(C)), (Some("Alpha"), None));
        // One read without A (a torn read): nothing yet; A back: nothing.
        assert_eq!(
            e.update(&[entry(11, B)], Some(local), 4 * S),
            (vec![], vec![])
        );
        assert_eq!(e.update(&now, Some(local), 5 * S), (vec![], vec![]));
        // One read with C only: no entry for it.
        let c = [entry(14, A), entry(11, B), entry(16, C)];
        assert_eq!(e.update(&c, Some(local), 6 * S), (vec![], vec![]));
        assert_eq!(e.update(&now, Some(local), 7 * S), (vec![], vec![]));
        // Two reads without A: gone, and its name with it.
        assert_eq!(
            e.update(&[entry(11, B)], Some(local), 8 * S),
            (vec![], vec![])
        );
        assert_eq!(
            e.update(&[entry(11, B)], Some(local), 9 * S),
            (vec![], vec![A])
        );
        assert_eq!(e.name(A), None);
        assert_eq!(e.end(), [B]);
        assert!(e.end().is_empty() && e.early(&none, &[], &[], 9 * S).is_empty());
    }

    /// `game_conn_entry` / `game_conn_gone` only once the list is proven,
    /// then for everyone in it (two reads in a row, either way); the list is
    /// read with no slot filled once proven; an unreadable read changes
    /// nothing, and its rows go once the last read is a few seconds old; the
    /// row of an account without a session or slot carries its Steam name
    /// once given; a slot matched to no entry hides the rows.
    #[test]
    fn conn_entries_are_logged_once_the_list_is_proven() {
        const S: f64 = 1e9;
        let mut r = PairRig::new("conn-entries");
        let b = [ph(2, "Ordinary", B, 11)];
        let list = vec![entry(10, A), entry(11, B)];
        let mut asked = Vec::new();
        let mut refresh = |r: &mut PairRig, t: f64, live: &[SteamId]| {
            let live: HashSet<SteamId> = live.iter().copied().collect();
            r.g.refresh_entries(&live, (t * S) as i128, |id| {
                asked.push(id);
                Some("Alpha".to_string())
            });
            r.g.early_entries()
        };
        // Before the proof: neither events nor rows, slot or not.
        r.run_conn(0.0, 5.0, &[], &list, &[]);
        r.run_conn(5.0, 6.0, &b, &list, &[]);
        assert!(r.events("game_conn_entry").is_empty());
        assert!(refresh(&mut r, 5.5, &[]).is_empty());
        // B's slot agrees with its live session: proven; A (in the list, no
        // session, no slot) and B are logged on the next read holding them.
        r.poll_conn(6.0, &b, Ok(list.clone()), &[B]);
        assert_eq!(r.events("game_conn_ok"), ["2"]);
        assert!(r.events("game_conn_entry").is_empty());
        r.poll_conn(6.5, &b, Ok(list.clone()), &[B]);
        assert_eq!(r.events("game_conn_entry"), [A.to_string(), B.to_string()]);
        assert_eq!(refresh(&mut r, 6.5, &[B]), [(A, Some("Alpha".to_string()))]);
        // B's slot empties: the list is still read; nothing changed, and
        // the name is not asked again.
        r.run_conn(7.0, 12.0, &[], &list, &[B]);
        assert_eq!(r.events("game_conn_entry").len(), 2);
        assert_eq!(refresh(&mut r, 11.5, &[B]).len(), 1);
        // Refused reads keep the state: no burst of events; the rows stay a
        // few seconds, then go.
        for t in [12.0, 12.5, 13.0] {
            r.poll_conn(t, &[], Err(ConnFail::Vector), &[B]);
        }
        assert!(r.events("game_conn_gone").is_empty());
        assert_eq!(refresh(&mut r, 13.0, &[B]).len(), 1);
        assert!(refresh(&mut r, 15.0, &[B]).is_empty());
        // A's entry goes (two reads), then comes back with its session.
        r.poll_conn(15.5, &[], Ok(vec![entry(11, B)]), &[B]);
        assert!(r.events("game_conn_gone").is_empty());
        r.poll_conn(16.0, &[], Ok(vec![entry(11, B)]), &[B]);
        assert_eq!(r.events("game_conn_gone"), [A.to_string()]);
        let back = vec![entry(16, A), entry(11, B), entry(17, C)];
        r.run_conn(16.5, 17.5, &[], &back, &[A, B]);
        assert_eq!(r.events("game_conn_entry").len(), 4);
        assert_eq!(
            refresh(&mut r, 17.0, &[A, B]),
            [(C, Some("Alpha".to_string()))]
        );
        // A slot whose connection matches no entry: C's row could be its
        // player's, so no `N` row at all.
        r.poll_conn(17.5, &[ph(3, "Other", X, 99)], Ok(back.clone()), &[A, B]);
        assert!(refresh(&mut r, 17.5, &[A, B]).is_empty());
        assert_eq!(asked, [A, C]);
        // The end of the run (or a detach) closes every presence.
        r.g.end_stays(&r.store, 20_000_000_000).unwrap();
        assert_eq!(
            r.events("game_conn_gone"),
            [A, A, B, C].map(|id| id.to_string())
        );
    }

    /// Live run: the game kept a departed player's entry until its next
    /// session was made. An account that had a Steam session since its
    /// entry appeared is no "Connecting..." player: no `N` row while that
    /// entry stays; gone and back without a session, it has one again.
    /// Each change of whether the list reads is logged once.
    #[test]
    fn an_entry_outliving_its_session_gets_no_n_row() {
        let mut r = PairRig::new("conn-linger");
        let b = [ph(2, "Ordinary", B, 11)];
        let list = vec![entry(10, A), entry(11, B)];
        let rows = |r: &mut PairRig, t: f64, live: &[SteamId]| {
            let live: HashSet<SteamId> = live.iter().copied().collect();
            r.g.refresh_entries(&live, (t * 1e9) as i128, |_| None);
            r.g.early_entries()
        };
        // A has a session while its entry appears (B's slot proves the list).
        for i in 0..4 {
            let t = f64::from(i) * 0.5;
            r.poll_conn(t, &b, Ok(list.clone()), &[A, B]);
            assert!(rows(&mut r, t, &[A, B]).is_empty());
        }
        assert_eq!(r.events("game_conn_entry"), [A.to_string(), B.to_string()]);
        // A's session ends; its entry stays: no row.
        for i in 4..8 {
            let t = f64::from(i) * 0.5;
            r.poll_conn(t, &b, Ok(list.clone()), &[B]);
            assert!(rows(&mut r, t, &[B]).is_empty(), "{t}");
        }
        // Reads refused, then back: logged at each change only.
        r.poll_conn(4.0, &b, Err(ConnFail::Object), &[B]);
        r.poll_conn(4.5, &b, Err(ConnFail::Object), &[B]);
        // A's entry goes (two reads), then comes back with no session.
        r.poll_conn(5.0, &b, Ok(vec![entry(11, B)]), &[B]);
        r.poll_conn(5.5, &b, Ok(vec![entry(11, B)]), &[B]);
        assert_eq!(r.events("game_conn_gone"), [A.to_string()]);
        let back = vec![entry(12, A), entry(11, B)];
        r.poll_conn(6.0, &b, Ok(back.clone()), &[B]);
        r.poll_conn(6.5, &b, Ok(back), &[B]);
        assert_eq!(rows(&mut r, 6.5, &[B]), [(A, None)]);
        assert_eq!(r.events("game_conn_read"), ["ok", "object", "ok"]);
    }

    /// The slot reports one live session and its connection names another:
    /// both cannot be right, so the slot keeps today's match by its own ID
    /// and `game_id_conflict` is logged once per stay. A remote slot whose
    /// connection names the local account is a conflict too.
    #[test]
    fn two_live_ids_disagreeing_are_a_conflict() {
        let mut r = PairRig::new("conn-conflict");
        let slots = [ph(1, "Ordinary", B, 10), ph(2, "Third", C, 11)];
        let list = [entry(10, A), entry(11, C)];
        r.run_conn(0.0, 10.0, &slots, &list, &[A, B, C]);
        assert_eq!(r.events("game_conn_ok"), ["2"]);
        assert_eq!(r.events("game_id_conflict"), ["slot 1"]);
        assert!(r.events("game_id_altered").is_empty());
        assert_eq!(r.shown_how(B), Some((1, Shown::Own)));
        assert_eq!(r.shown_how(A), None);
        assert!(!r.g.shown_in_world(A));

        let mut r = PairRig::new("conn-local");
        let me = SteamId(76561198000000109);
        r.g.set_local(me);
        let slots = [ph(1, "Modded", X, 10), ph(2, "Third", C, 11)];
        r.run_conn(0.0, 5.0, &slots, &[entry(10, me), entry(11, C)], &[A, C]);
        assert_eq!(r.events("game_id_conflict"), ["slot 1"]);
        assert_eq!(r.shown_how(me), None);
        assert_eq!(r.game_only(), [1]);
    }

    /// An unreadable list (logged once per game process) or a slot whose
    /// handle no entry has: the same as without the list, timing pairing
    /// included.
    #[test]
    fn an_unreadable_list_changes_nothing() {
        let x = [ph(1, "Modded", X, 10)];
        for (name, conn) in [
            ("conn-unreadable", Err(ConnFail::Handles)),
            ("conn-no-entry", Ok(vec![entry(99, A)])),
        ] {
            let mut r = PairRig::new(name);
            let mut t = 0.0;
            while t < 20.0 {
                r.poll_conn(t, &[], conn.clone(), &[A]);
                t += 0.5;
            }
            while t < 30.0 {
                r.poll_conn(t, &x, conn.clone(), &[A]);
                t += 0.5;
            }
            assert_eq!(r.shown_how(A), None);
            assert_eq!(r.game_only(), [1]);
            r.poll_conn(30.0, &x, conn.clone(), &[A]);
            assert_eq!(
                r.events("game_paired"),
                [format!("slot 1 {} {A} Modded", X.0)]
            );
            assert_eq!(r.shown_how(A), Some((1, Shown::Paired)));
            assert!(r.events("game_id_altered").is_empty());
            let want: &[&str] = if conn.is_err() { &["handles"] } else { &[] };
            assert_eq!(r.events("game_conn_unreadable"), want);
        }
    }

    #[test]
    fn altered_details_name_the_instance() {
        let x = ps(3, "Modded", X);
        assert_eq!(
            altered_detail(&x, A, false),
            format!("slot 3 {A} {} inst 14881 unproven nonstandard", X.0)
        );
        let mut u = x.clone();
        u.data.steam_id = None;
        assert_eq!(
            altered_detail(&u, A, true),
            format!("slot 3 {A} - inst - unreadable")
        );
        // A well-formed ordinary ID: possibly another real account.
        assert_eq!(
            altered_detail(&ps(3, "Copy", B), A, true),
            format!("slot 3 {A} {B} inst 1 standard")
        );
        assert_eq!(altered_label(&x), "!Modded SL120 host");
        assert_ne!(ALTERED_MARK, PAIRED_MARK);
    }

    impl PairRig {
        fn ids(&self) -> Vec<(u64, SlotId)> {
            self.g
                .players
                .iter()
                .zip(&self.g.slot_ids)
                .map(|(p, s)| (p.slot, *s))
                .collect()
        }
    }

    fn sid(id: SteamId, source: IdSource) -> SlotId {
        SlotId {
            id: Some(id),
            source,
        }
    }

    /// The order of the sources, and what each may feed.
    #[test]
    fn sources_are_tried_in_order() {
        let r = resolve_slot;
        // Before the proof the connection list is not used at all.
        assert_eq!(
            r(false, false, Some(A), Some(B), Some(C)),
            sid(B, IdSource::Own)
        );
        assert_eq!(
            r(false, true, Some(A), Some(B), None),
            sid(B, IdSource::Own)
        );
        assert_eq!(
            r(false, false, Some(A), None, Some(C)),
            sid(C, IdSource::Timing)
        );
        assert_eq!(r(false, false, Some(A), None, None), SlotId::NONE);
        // After it, first.
        assert_eq!(
            r(true, false, Some(A), Some(B), Some(C)),
            sid(A, IdSource::Conn)
        );
        assert_eq!(
            r(true, false, None, Some(B), Some(C)),
            sid(B, IdSource::Own)
        );
        assert_eq!(
            r(true, false, None, None, Some(C)),
            sid(C, IdSource::Timing)
        );
        // A conflict gives nothing, whatever else is known.
        let c = r(true, true, Some(A), Some(B), Some(C));
        assert_eq!(c.source, IdSource::Conflict);
        assert_eq!((c.id, c.exact()), (None, None));
        // Only `Conn` and `Own` are exact.
        assert_eq!(sid(A, IdSource::Conn).exact(), Some(A));
        assert_eq!(sid(A, IdSource::Own).exact(), Some(A));
        assert_eq!(sid(A, IdSource::Timing).exact(), None);
        assert_eq!(id_class(Some(A)), "standard");
        assert_eq!(id_class(Some(X)), "nonstandard");
        assert_eq!(id_class(None), "unreadable");
    }

    /// Once an ordinary slot proved the offsets, every slot with a usable
    /// connection is that connection's account (`Conn`), whether or not it
    /// reports the same ID: the source is truthful for the ordinary slot,
    /// and the altered slot's player held a slot (the world, history and
    /// block-back inputs) under the real account. Its reported ID's kind is
    /// there for the history and the event; `game_slot_id` follows it.
    #[test]
    fn once_proven_the_connection_list_is_the_identity() {
        let mut r = PairRig::new("ids-proven");
        let b = ph(2, "Ordinary", B, 11);
        let x = ph(1, "Modded", X, 10);
        let list = [entry(10, A), entry(11, B)];
        r.run_conn(0.0, 20.0, std::slice::from_ref(&b), &list, &[A, B]);
        assert_eq!(r.ids(), [(2, sid(B, IdSource::Conn))]);
        r.run_conn(20.0, 25.0, &[x.clone(), b.clone()], &list, &[A, B]);
        assert_eq!(
            r.ids(),
            [(1, sid(A, IdSource::Conn)), (2, sid(B, IdSource::Conn))]
        );
        assert_eq!(r.g.exact_slot(A).map(|p| p.slot), Some(1));
        assert_eq!(r.g.exact_slot(B).map(|p| p.slot), Some(2));
        assert!(r.g.exact_slot(X).is_none());
        assert!(r.g.held_slot(A) && r.g.was_in_world(A));
        assert_eq!(r.g.altered_class(A), Some("nonstandard"));
        assert_eq!(r.g.altered_class(B), None);
        assert_eq!(
            r.events("game_slot_id"),
            [format!("slot 2 {B} conn"), format!("slot 1 {A} conn")]
        );
        // A's session ends while the slot is filled (a departure): the
        // stay keeps its identity, no new event; A no longer in the world.
        r.poll_conn(25.0, &[x, b], Ok(list.to_vec()), &[B]);
        assert_eq!(r.ids()[0], (1, sid(A, IdSource::Conn)));
        assert_eq!(r.events("game_slot_id").len(), 2);
        assert!(!r.g.was_in_world(A));
    }

    /// Before the proof, or with the list unreadable or without an entry,
    /// every slot is what it was before the list was read: its own ID with
    /// a live session (`Own`), else the timing pairing, which is never
    /// exact (no slot held, no history name, no world for blocking back).
    #[test]
    fn before_the_proof_identities_are_as_without_the_list() {
        let x = [ph(1, "Modded", X, 10)];
        for (name, conn) in [
            ("ids-unproven", Ok(vec![entry(10, A)])),
            ("ids-unreadable", Err(ConnFail::Handles)),
            ("ids-no-entry", Ok(vec![entry(99, A)])),
        ] {
            let mut r = PairRig::new(name);
            let mut t = 0.0;
            while t < 20.0 {
                r.poll_conn(t, &[], conn.clone(), &[A]);
                t += 0.5;
            }
            while t <= 30.0 {
                r.poll_conn(t, &x, conn.clone(), &[A]);
                t += 0.5;
            }
            assert_eq!(r.ids(), [(1, sid(A, IdSource::Timing))], "{name}");
            assert!(r.g.exact_slot(A).is_none());
            assert!(!r.g.held_slot(A) && !r.g.was_in_world(A));
            assert_eq!(r.g.altered_class(A), None);
            assert_eq!(r.events("game_slot_id"), [format!("slot 1 {A} timing")]);
        }
        // An ordinary slot without a usable list: its own ID.
        let mut r = PairRig::new("ids-own");
        let b = [ph(1, "Ordinary", B, 11)];
        r.run_conn(0.0, 5.0, &b, &[entry(11, B)], &[]);
        assert_eq!(r.ids(), [(1, SlotId::NONE)]);
        r.poll(5.0, &b, &[B], false);
        assert_eq!(r.ids(), [(1, sid(B, IdSource::Own))]);
        assert!(r.g.held_slot(B));
        assert_eq!(r.events("game_slot_id"), [format!("slot 1 {B} own")]);
    }

    /// A pairing proven wrong is withdrawn (`none`), and the slot's own ID
    /// takes over once Steam lists it.
    #[test]
    fn a_withdrawn_pairing_is_logged() {
        let mut r = PairRig::new("ids-withdrawn");
        let b = [ps(1, "Ordinary", B)];
        r.run(0.0, 20.0, &[], &[A]);
        r.run(20.0, 30.5, &b, &[A]);
        let both = [ps(1, "Ordinary", B), ps(2, "Real", A)];
        r.poll(31.0, &both, &[A], false);
        r.poll(32.0, &b, &[A, B], false);
        assert_eq!(
            r.events("game_slot_id"),
            [
                format!("slot 1 {A} timing"),
                "slot 1 - none".to_string(),
                format!("slot 2 {A} own"),
                format!("slot 1 {B} own"),
            ]
        );
    }

    /// A slot reporting one live player while its connection names
    /// another (the case of a reported ID equal to another live player's):
    /// after the proof neither is its identity, so nothing acts on it or
    /// stores anything under either account; the display keeps the
    /// reported ID, and the reported ID still counts as having held a slot
    /// (that can only withhold a block-back). Before the proof it is the
    /// reported ID, as before the list was read.
    /// A modified client writing another present player's ID into its own
    /// slot: two slots report one ID. Before the connection list is proven
    /// neither is that player's (no character, no stat check, nothing
    /// stored); once proven, the slot the list names is.
    #[test]
    fn missing_bases_are_looked_for_again_only_while_none_is_found() {
        // None found at attach (the code still unpacked): up to the limit.
        assert!(retry_bases(7, 7, 0));
        assert!(retry_bases(7, 7, BASE_RETRIES - 1));
        assert!(!retry_bases(7, 7, BASE_RETRIES));
        // Some found: a missing pattern stays missing, no copy of the
        // module for it.
        assert!(!retry_bases(1, 7, 0));
        assert!(!retry_bases(6, 7, 3));
        // All found: nothing to do.
        assert!(!retry_bases(0, 7, 0));
    }

    #[test]
    fn two_slots_reporting_one_id_give_it_a_slot_only_by_the_list() {
        let mut r = PairRig::new("ids-twice");
        let slots = [ph(1, "Copy", B, 10), ph(2, "Ordinary", B, 11)];
        let mut t = 0.0;
        while t < 10.0 {
            r.poll_conn(t, &slots, Err(ConnFail::Object), &[A, B]);
            t += 0.5;
        }
        assert_eq!(
            r.ids(),
            [(1, sid(B, IdSource::Own)), (2, sid(B, IdSource::Own))]
        );
        assert!(r.g.exact_slot(B).is_none());
        assert_eq!(r.shown_how(B), None);
        assert!(r.g.exact_slot(A).is_none());

        // Proven by the ordinary slot: the copy is in conflict, the
        // ordinary slot is B's.
        let list = [entry(10, A), entry(11, B)];
        r.run_conn(10.0, 20.0, &slots, &list, &[A, B]);
        assert_eq!(r.ids()[1], (2, sid(B, IdSource::Conn)));
        assert_eq!(r.g.exact_slot(B).map(|p| p.slot), Some(2));
        assert_eq!(r.shown_how(B), Some((2, Shown::Own)));
        assert!(r.g.exact_slot(A).is_none());
    }

    #[test]
    fn a_conflict_gives_no_identity_once_proven() {
        let mut r = PairRig::new("ids-conflict");
        let slots = [ph(1, "Copy", B, 10), ph(2, "Third", C, 11)];
        let list = [entry(10, A), entry(11, C)];
        r.run_conn(0.0, 10.0, &slots, &list, &[A, B, C]);
        let ids = r.ids();
        assert_eq!(ids[0].1.source, IdSource::Conflict);
        assert_eq!(ids[1], (2, sid(C, IdSource::Conn)));
        assert!(r.g.exact_slot(A).is_none() && r.g.exact_slot(B).is_none());
        assert_eq!(r.g.altered_class(A), None);
        assert_eq!(r.shown_how(B), Some((1, Shown::Own)));
        assert!(r.g.held_slot(B));
        assert!(!r.g.held_slot(A));
        assert_eq!(
            r.events("game_slot_id"),
            ["slot 1 - conflict".to_string(), format!("slot 2 {C} conn")]
        );

        let mut r = PairRig::new("ids-conflict-unproven");
        let one = [ph(1, "Copy", B, 10)];
        r.run_conn(0.0, 10.0, &one, &[entry(10, A)], &[A, B]);
        assert_eq!(r.events("game_id_conflict"), ["slot 1"]);
        assert_eq!(r.ids(), [(1, sid(B, IdSource::Own))]);
        assert_eq!(r.g.exact_slot(B).map(|p| p.slot), Some(1));
    }

    /// A reported ID no ordinary account has is logged once per stay with
    /// or without the connection list, and such a slot is read and shown.
    #[test]
    fn a_nonstandard_reported_id_is_logged_without_the_list() {
        let mut r = PairRig::new("nonstandard");
        let x = [ps(1, "Modded", X)];
        r.run(0.0, 5.0, &x, &[]);
        assert_eq!(
            r.events("game_id_nonstandard"),
            [format!("slot 1 {} inst 14881", X.0)]
        );
        assert_eq!(r.game_only(), [1]);
        // An ordinary ID: nothing; a new stay of the slot: logged again.
        r.run(5.0, 10.0, &[ps(1, "Ordinary", B)], &[B]);
        r.run(10.0, 15.0, &x, &[]);
        assert_eq!(r.events("game_id_nonstandard").len(), 2);
        assert!(crate::game::parse_steam_hex(&format!("{:016x}", X.0)).is_some());
    }
}
