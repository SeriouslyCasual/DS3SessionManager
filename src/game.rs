//! Read-only Dark Souls III game reader (`game` feature).
//!
//! # What it reads
//!
//! - **Current session players** (slots 1-5): character name, the SteamID64
//!   the game holds for them, soul level, stats, covenant, equipment, NAT
//!   type, character and team type; and each slot's connection handle.
//! - The game's **connection list** ([`Game::connections`]): the Steam
//!   account each connection is with, matched to a slot by that handle
//!   ([`conn_ids`]), so a slot whose own ID was altered still names the
//!   account Steam's session is with.
//! - **Recently Played With**: the game's own list, same details.
//! - **Player counts** and this player's **session role** (host, client...).
//! - This player's **join method** (sign, orb, covenant...) and whether the
//!   game is **searching for an invasion**.
//! - The game's copy of this account's Steam **block list**
//!   ([`Game::block_list`]; chains and checks in `ds3_layout::block_list`).
//! - Actions build: the game's **leave function** (found by its call sites,
//!   [`Game::leave_function`]) and a **loading-screen** flag
//!   ([`Game::loading`]).
//!
//! Item IDs print as names when `src/ds3_items.tsv` knows them
//! (`itemnames.rs`), else in their raw form.
//!
//! # How
//!
//! 1. Open the game read-only (`procmem.rs`).
//! 2. Copy its module once and find every global object by AOB scan, all
//!    patterns in one pass (`aob.rs`, patterns in `ds3_layout.rs`); a base
//!    not found is looked for again a few times ([`Game::resolve_missing`]).
//! 3. On every read, follow the pointer chains from those globals, reading
//!    each object's fields in as few reads as possible (a player's game
//!    data in one block). Chains break (`None`) while loading or for empty
//!    slots; that's normal, and a failed read is `None`, never a 0.
//!
//! Layering: `aob` (pure scanning) → `procmem` (Windows reads) →
//! `ds3_layout` (data) → `game` (meaning). Only this file knows what the
//! fields mean, so the monitor, GUI and blocking code use [`SessionPlayer`]
//! and never touch offsets.

use crate::ds3_layout::{self as l, Base, block_list as bl, chr, pgd, sp_effect};
use crate::itemnames;
use crate::model::SteamId;
use crate::procmem::Process;
use crate::{aob, win};
use anyhow::{Context, Result};
use std::cell::{Cell, RefCell};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Equipped item IDs (the game's own param IDs; their names are in
/// `itemnames.rs`, the window shows their icons).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Equipment {
    pub left_hand: [u32; 3],
    pub right_hand: [u32; 3],
    pub head: u32,
    pub chest: u32,
    pub arms: u32,
    pub legs: u32,
    pub rings: [u32; 4],
    pub covenant_item: u32,
}

/// The nine attributes, in the game's menu order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Attributes {
    pub vigor: u32,
    pub attunement: u32,
    pub endurance: u32,
    pub vitality: u32,
    pub strength: u32,
    pub dexterity: u32,
    pub intelligence: u32,
    pub faith: u32,
    pub luck: u32,
}

/// One player's game data (PlayerGameData).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlayerData {
    pub name: String,
    /// The SteamID64 as the game holds it. Compare with Steam's own session
    /// IDs: a mismatch is a sign of identity spoofing (anti-bypass).
    pub steam_id: Option<SteamId>,
    /// The raw text, kept for diagnostics when it doesn't parse.
    pub steam_id_text: String,
    pub soul_level: u32,
    pub reinforce_lv: u8,
    pub hp: u32,
    pub max_hp: u32,
    pub base_max_hp: u32,
    pub max_fp: u32,
    pub max_stamina: u32,
    pub attributes: Attributes,
    pub covenant: u8,
    pub invade_type: u8,
    pub gender: u8,
    pub nat_type: u32,
    pub equipment: Equipment,
}

/// A player character in the current session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionPlayer {
    /// Slot 1-5 in the game's player array.
    pub slot: u64,
    pub character_type: u32,
    pub team_type: u32,
    pub data: PlayerData,
    /// The handle of the player's connection, `[[PlayerIns+0x1FD0]+0x8]`
    /// (`chr::NET`); `None` when unreadable or 0. Only compared with the
    /// connection list's handles ([`conn_ids`]).
    pub net_handle: Option<u64>,
}

/// Text from a UTF-16LE byte buffer, up to the first 0 character (invalid
/// UTF-16 shows as U+FFFD). One allocation: the string itself.
pub fn utf16_until_nul(bytes: &[u8]) -> String {
    let units = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .take_while(|&u| u != 0);
    char::decode_utf16(units)
        .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

/// Characters of the SteamID64 text in PlayerGameData (16 hex digits).
const STEAM_ID_CHARS: usize = 16;

/// Decode one PlayerGameData from the [`pgd::BLOCK_LEN`] bytes at
/// [`pgd::BLOCK_START`] (one read, `Game::player_data`). `None` if `b` is
/// shorter or the name is empty (a free slot or a half-loaded entry).
pub fn decode_player_data(b: &[u8]) -> Option<PlayerData> {
    let b = b.get(..pgd::BLOCK_LEN)?;
    // Offsets are layout constants inside the block (unit-tested).
    let at = |off: u64| (off - pgd::BLOCK_START) as usize;
    let u = |off: u64| u32::from_le_bytes(b[at(off)..at(off) + 4].try_into().unwrap_or_default());
    let byte = |off: u64| b[at(off)];
    let text = |off: u64, chars: usize| utf16_until_nul(&b[at(off)..at(off) + chars * 2]);
    let name = text(pgd::NAME, pgd::NAME_CHARS);
    if name.is_empty() {
        return None;
    }
    let steam_id_text = text(pgd::STEAM_ID_HEX, STEAM_ID_CHARS);
    Some(PlayerData {
        name,
        steam_id: parse_steam_hex(&steam_id_text),
        steam_id_text,
        soul_level: u(pgd::SOUL_LEVEL),
        reinforce_lv: byte(pgd::REINFORCE_LV),
        hp: u(pgd::HP),
        max_hp: u(pgd::MAX_HP),
        base_max_hp: u(pgd::BASE_MAX_HP),
        max_fp: u(pgd::MAX_FP),
        max_stamina: u(pgd::MAX_STAMINA),
        attributes: Attributes {
            vigor: u(pgd::VIGOR),
            attunement: u(pgd::ATTUNEMENT),
            endurance: u(pgd::ENDURANCE),
            vitality: u(pgd::VITALITY),
            strength: u(pgd::STRENGTH),
            dexterity: u(pgd::DEXTERITY),
            intelligence: u(pgd::INTELLIGENCE),
            faith: u(pgd::FAITH),
            luck: u(pgd::LUCK),
        },
        covenant: byte(pgd::COVENANT),
        invade_type: byte(pgd::INVADE_TYPE),
        gender: byte(pgd::GENDER),
        nat_type: u(pgd::NAT_TYPE),
        equipment: Equipment {
            left_hand: pgd::LEFT_HAND.map(u),
            right_hand: pgd::RIGHT_HAND.map(u),
            head: u(pgd::HEAD),
            chest: u(pgd::CHEST),
            arms: u(pgd::ARMS),
            legs: u(pgd::LEGS),
            rings: pgd::RINGS.map(u),
            covenant_item: u(pgd::COVENANT_ITEM),
        },
    })
}

/// Whether a decoded session player is a loaded character rather than a
/// slot read mid-load (a stale pointer can decode to a non-empty name):
/// the Steam ID text is exactly 16 hex digits of an individual account
/// ([`parse_steam_hex`]) and the soul level is 1 to
/// [`pgd::SOUL_LEVEL_MAX`]. The NAT type is not used (not reliable for
/// remote players). Recently Played With entries keep the name rule only.
pub fn plausible_session_player(d: &PlayerData) -> bool {
    (1..=pgd::SOUL_LEVEL_MAX).contains(&d.soul_level)
        && d.steam_id_text.len() == STEAM_ID_CHARS
        && d.steam_id_text.bytes().all(|c| c.is_ascii_hexdigit())
        && d.steam_id.is_some()
}

/// Whether a decoded session player is a loaded character whose ID text
/// does not read as an individual account (a client can write any ID):
/// the soul level as in [`plausible_session_player`], a name without
/// invalid or control characters, and an ID text that is empty (a client
/// can leave it blank) or exactly 16 printable ASCII characters. Such a
/// slot is kept only once two consecutive polls read the same data in it
/// ([`keep_slot`]), so a slot read mid-load stays out.
pub fn plausible_unreadable_id(d: &PlayerData) -> bool {
    (1..=pgd::SOUL_LEVEL_MAX).contains(&d.soul_level)
        && d.steam_id.is_none()
        && (d.steam_id_text.is_empty() || d.steam_id_text.len() == STEAM_ID_CHARS)
        && d.steam_id_text.bytes().all(|c| c.is_ascii_graphic())
        && d.name
            .chars()
            .all(|c| c != char::REPLACEMENT_CHARACTER && !c.is_control())
}

/// What a poll read in a slot whose ID text does not read: the game-data
/// address and the data, for the next poll's [`keep_slot`].
pub type UnreadSlot = (u64, PlayerData);

/// Whether slot data `d`, read at game-data address `at`, is kept: a
/// loaded character ([`plausible_session_player`]) at once; one whose ID
/// text does not read ([`plausible_unreadable_id`]) only when the previous
/// poll (`prev`) read the same data at the same address. The second value
/// is what to remember of this read for the next poll.
pub fn keep_slot(at: u64, d: &PlayerData, prev: Option<&UnreadSlot>) -> (bool, Option<UnreadSlot>) {
    if plausible_session_player(d) {
        return (true, None);
    }
    if !plausible_unreadable_id(d) {
        return (false, None);
    }
    let same = prev.is_some_and(|(a, p)| *a == at && p == d);
    (same, Some((at, d.clone())))
}

/// Bytes of the session array holding slots 1-5's PlayerIns pointers.
const SLOT_ARRAY_LEN: usize = ((l::SESSION_SLOTS - 1) * l::SESSION_SLOT_STRIDE + 8) as usize;

/// Slots 1-5's PlayerIns pointers (0 = empty) from the array bytes that
/// start at slot 1 ([`SLOT_ARRAY_LEN`], one read).
fn decode_slot_pointers(b: &[u8; SLOT_ARRAY_LEN]) -> [u64; l::SESSION_SLOTS as usize] {
    let stride = l::SESSION_SLOT_STRIDE as usize;
    std::array::from_fn(|k| {
        let i = k * stride;
        u64::from_le_bytes(b[i..i + 8].try_into().unwrap_or_default())
    })
}

/// The game stores SteamID64s as hex text (e.g. `0110000100000001`).
/// Only a valid individual-account ID (universe 1, type 1) is accepted.
pub fn parse_steam_hex(text: &str) -> Option<SteamId> {
    let t = text.trim();
    if t.is_empty() || t.len() > 16 {
        return None;
    }
    let v = u64::from_str_radix(t, 16).ok()?;
    // Bits 56-63: universe (1 = public); bits 52-55: account type (1 = individual).
    ((v >> 56) == 1 && ((v >> 52) & 0xF) == 1).then_some(SteamId(v))
}

/// How a session player's game-side ID relates to Steam's sessions.
#[derive(Debug, PartialEq, Eq)]
pub enum Identity {
    /// Steam has a live P2P session with the ID the game holds.
    Confirmed,
    /// The game's ID has no Steam session (yet, or spoofed).
    NoSteamSession,
    /// The game's ID text didn't parse as an individual SteamID64.
    Unreadable,
}

/// Compare each session player's game-side ID with the IDs Steam has live
/// sessions with. Returns per-player results plus the Steam peers no
/// session player claims (candidates for a hidden or spoofed identity).
/// Used by the `game` command (`gamecmd.rs`) and the monitor's game slots
/// (`gameview.rs`).
pub fn identity_check(
    players: &[SessionPlayer],
    steam_peers: &std::collections::HashSet<SteamId>,
) -> (Vec<Identity>, Vec<SteamId>) {
    use std::collections::HashSet;
    let mut per = Vec::new();
    identities_into(players, steam_peers, &mut per);
    let claimed: HashSet<SteamId> = players.iter().filter_map(|p| p.data.steam_id).collect();
    let mut unclaimed: Vec<SteamId> = steam_peers.difference(&claimed).copied().collect();
    unclaimed.sort();
    (per, unclaimed)
}

/// The per-player part of [`identity_check`] alone, into `out` (cleared
/// first; the monitor reuses it every poll).
pub fn identities_into(
    players: &[SessionPlayer],
    steam_peers: &std::collections::HashSet<SteamId>,
    out: &mut Vec<Identity>,
) {
    out.clear();
    out.extend(players.iter().map(|p| match p.data.steam_id {
        None => Identity::Unreadable,
        Some(id) if steam_peers.contains(&id) => Identity::Confirmed,
        Some(_) => Identity::NoSteamSession,
    }));
}

// ---------------------------------------------------------------------------
// The game's connection list (`ds3_layout::conn`): which Steam account each
// slot's connection is with, independent of the ID the slot reports
// ---------------------------------------------------------------------------

/// Why a read of the connection list is refused. A read is used whole or
/// not at all: never in part, never guessed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnFail {
    /// The session manager or its connection object is not there (title
    /// screen, loading, or a base not found).
    Object,
    /// The vector's begin and end are unreadable or fail the checks
    /// ([`decode_conn_vector`]).
    Vector,
    /// An entry pointer is not a plausible address, or an entry is
    /// unreadable ([`decode_conn_pointers`]).
    Entry,
    /// An entry's handle is 0, or two entries share one
    /// ([`check_conn_entries`]).
    Handles,
}

impl ConnFail {
    /// The word logged in `game_conn_unreadable`: a missing object counts
    /// as `vector` (the vector cannot be reached).
    pub fn token(self) -> &'static str {
        match self {
            Self::Object | Self::Vector => "vector",
            Self::Entry => "entry",
            Self::Handles => "handles",
        }
    }

    /// The word logged in `game_conn_read`: each failure by its own name.
    pub fn kind(self) -> &'static str {
        match self {
            Self::Object => "object",
            Self::Vector => "vector",
            Self::Entry => "entry",
            Self::Handles => "handles",
        }
    }
}

/// One entry of the connection list as read: the connection's handle and
/// the raw SteamID64 of the account at the other end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnEntry {
    pub handle: u64,
    pub steam_id: u64,
}

/// One read of the connection list, with the steps for diagnostics; the
/// monitor uses [`ConnRead::result`] only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnRead {
    /// `[SprjSessionManager]` and `[that+0x18]`, when reached.
    pub manager: Option<u64>,
    pub object: Option<u64>,
    /// The vector's begin and end, when read (valid or not).
    pub vector: Option<(u64, u64)>,
    pub result: Result<Vec<ConnEntry>, ConnFail>,
}

/// Highest user-space address of a 64-bit Windows process.
const USER_SPACE_END: u64 = 0x7FFF_FFFF_FFFF;

/// Whether `p` can be the address of a game object: in user space above
/// the first 64 KiB (never mapped) and 8-byte aligned (heap objects are
/// 16-byte aligned).
pub fn plausible_object(p: u64) -> bool {
    (0x1_0000..=USER_SPACE_END).contains(&p) && p.is_multiple_of(8)
}

/// The vector's begin and entry count from the 16 bytes at
/// `[obj+conn::BEGIN]` (begin, then end). Refused (`Vector`) unless begin
/// is a plausible address, end is not below it, the span is whole 8-byte
/// pointers, and there are at most `conn::MAX_ENTRIES`.
pub fn decode_conn_vector(b: &[u8; 16]) -> Result<(u64, usize), ConnFail> {
    // Begin and end are read together, end right after begin.
    const _: () = assert!(l::conn::END == l::conn::BEGIN + 8);
    let begin = u64::from_le_bytes(b[..8].try_into().unwrap_or_default());
    let end = u64::from_le_bytes(b[8..].try_into().unwrap_or_default());
    if !plausible_object(begin) || end < begin || !(end - begin).is_multiple_of(8) {
        return Err(ConnFail::Vector);
    }
    let count = ((end - begin) / 8) as usize;
    if count > l::conn::MAX_ENTRIES {
        return Err(ConnFail::Vector);
    }
    Ok((begin, count))
}

/// The entry pointers from the vector's bytes; refused (`Entry`) if any is
/// not a plausible address.
pub fn decode_conn_pointers(b: &[u8]) -> Result<Vec<u64>, ConnFail> {
    let (words, rest) = b.as_chunks::<8>();
    if !rest.is_empty() {
        return Err(ConnFail::Entry);
    }
    words
        .iter()
        .map(|w| u64::from_le_bytes(*w))
        .map(|p| plausible_object(p).then_some(p).ok_or(ConnFail::Entry))
        .collect()
}

/// One entry from the `conn::ENTRY_LEN` bytes read at
/// `entry+conn::ENTRY_START`.
pub fn decode_conn_entry(b: &[u8; l::conn::ENTRY_LEN]) -> ConnEntry {
    let at = |off: u64| (off - l::conn::ENTRY_START) as usize;
    let word =
        |off: u64| u64::from_le_bytes(b[at(off)..at(off) + 8].try_into().unwrap_or_default());
    ConnEntry {
        handle: word(l::conn::ENTRY_HANDLE),
        steam_id: word(l::conn::ENTRY_STEAM_ID),
    }
}

/// Every entry's handle is non-zero and no two are equal, else `Handles`:
/// a slot is matched to an entry by handle, so a duplicate would make the
/// match ambiguous and a zero one meaningless.
pub fn check_conn_entries(entries: &[ConnEntry]) -> Result<(), ConnFail> {
    let mut seen = std::collections::HashSet::with_capacity(entries.len());
    if entries
        .iter()
        .all(|e| e.handle != 0 && seen.insert(e.handle))
    {
        Ok(())
    } else {
        Err(ConnFail::Handles)
    }
}

/// Whether a raw SteamID64 is an ordinary individual account (high 32 bits
/// exactly `conn::STANDARD_ID_HIGH`: universe 1, type 1, instance 1).
pub fn standard_id(raw: u64) -> bool {
    (raw >> 32) as u32 == l::conn::STANDARD_ID_HIGH
}

/// The 20-bit instance field of a SteamID64 (1 for an ordinary account).
pub fn steam_instance(id: SteamId) -> u32 {
    ((id.0 >> 32) & 0xF_FFFF) as u32
}

/// An entry's Steam ID, if it may be used: a standard individual ID that
/// Steam has a live session with, or the local account's. Any other entry
/// proves nothing and is ignored on its own.
pub fn usable_conn_id(
    raw: u64,
    steam_peers: &std::collections::HashSet<SteamId>,
    local: Option<SteamId>,
) -> Option<SteamId> {
    let id = SteamId(raw);
    (standard_id(raw) && (steam_peers.contains(&id) || local == Some(id))).then_some(id)
}

/// Index of the entry whose handle is `handle`: only for a non-zero handle
/// that exactly one entry has.
pub fn conn_entry_of(handle: Option<u64>, entries: &[ConnEntry]) -> Option<usize> {
    let h = handle.filter(|&h| h != 0)?;
    let mut hits = entries.iter().enumerate().filter(|(_, e)| e.handle == h);
    match (hits.next(), hits.next()) {
        (Some((i, _)), None) => Some(i),
        _ => None,
    }
}

/// The Steam account each slot's connection is with (parallel to
/// `players`), from a validated list: the entry matched by the slot's
/// handle ([`conn_entry_of`]), if its ID is usable ([`usable_conn_id`]).
/// Two slots matched to one entry get `None` both (one connection cannot be
/// two players).
pub fn conn_ids(
    players: &[SessionPlayer],
    entries: &[ConnEntry],
    steam_peers: &std::collections::HashSet<SteamId>,
    local: Option<SteamId>,
) -> Vec<Option<SteamId>> {
    let at: Vec<Option<usize>> = players
        .iter()
        .map(|p| conn_entry_of(p.net_handle, entries))
        .collect();
    at.iter()
        .map(|&i| {
            let i = i?;
            if at.iter().filter(|&&j| j == Some(i)).count() > 1 {
                return None;
            }
            usable_conn_id(entries[i].steam_id, steam_peers, local)
        })
        .collect()
}

/// This player's part in the online session, from the game's session
/// manager (the raw values in brackets).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionRole {
    /// Offline or alone in the world (0).
    None,
    /// Opening a session as host (1).
    Creating,
    /// Hosting: others joined this world (3).
    Host,
    /// Joining someone else's world (4).
    Joining,
    /// In someone else's world (6).
    Client,
    /// Leaving the session (7).
    Leaving,
    /// Creating (2), joining (5) or leaving (8) failed; holds the raw value.
    Failed(u8),
    /// A value not listed above (a sign of a moved offset).
    Unknown(u8),
}

impl SessionRole {
    pub fn from_byte(v: u8) -> Self {
        match v {
            0 => Self::None,
            1 => Self::Creating,
            3 => Self::Host,
            4 => Self::Joining,
            6 => Self::Client,
            7 => Self::Leaving,
            2 | 5 | 8 => Self::Failed(v),
            _ => Self::Unknown(v),
        }
    }

    /// Short text, e.g. `host` or `failed (join)`.
    pub fn label(self) -> String {
        match self {
            Self::None => "none".into(),
            Self::Creating => "creating".into(),
            Self::Host => "host".into(),
            Self::Joining => "joining".into(),
            Self::Client => "client".into(),
            Self::Leaving => "leaving".into(),
            Self::Failed(2) => "failed (create)".into(),
            Self::Failed(5) => "failed (join)".into(),
            Self::Failed(8) => "failed (leave)".into(),
            Self::Failed(v) => format!("failed ({v})"),
            Self::Unknown(v) => format!("?{v}"),
        }
    }
}

/// How this player joined the current world, from `[GameMan]+C54` (set
/// only while joining; `keep_join_method`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinMethod {
    /// Host, or a value with no join method (also out-of-range values).
    None,
    WhiteSign,
    RedSign,
    RedEyeOrb,
    /// Summoned or sent by a covenant (Darkmoon, Watchdogs, Aldrich,
    /// Spears, Blue Sentinels).
    Covenant,
    Arena,
}

/// Join method by the negated raw value (index 0 = raw 0, index 21 = raw
/// -21): the game's invasion types, grouped.
const JOIN_METHODS: [JoinMethod; 22] = {
    use JoinMethod::*;
    [
        None, WhiteSign, RedSign, RedEyeOrb, WhiteSign, None, Covenant, Covenant, None, Covenant,
        Covenant, None, Arena, None, WhiteSign, RedSign, RedSign, RedEyeOrb, RedEyeOrb, None, None,
        Covenant,
    ]
};

impl JoinMethod {
    /// Decode the raw value: 0 to -21 index the table, anything else is
    /// `None`.
    pub fn from_raw(v: i32) -> Self {
        if (-21..=0).contains(&v) {
            JOIN_METHODS[(-v) as usize]
        } else {
            Self::None
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::WhiteSign => "white sign",
            Self::RedSign => "red sign",
            Self::RedEyeOrb => "red eye orb",
            Self::Covenant => "covenant",
            Self::Arena => "arena",
        }
    }
}

/// The join method to keep for the current session. The game holds the
/// value only while joining and resets it to 0 once in the other world
/// (covenant and red eye orb both show while loading, then `none`). So a
/// value seen is kept while the session role says this player is
/// joining, in, or leaving another world, and dropped otherwise.
pub fn keep_join_method(
    kept: Option<JoinMethod>,
    now: Option<JoinMethod>,
    role: Option<SessionRole>,
) -> Option<JoinMethod> {
    match now {
        Some(m) if m != JoinMethod::None => Some(m),
        _ if matches!(
            role,
            Some(SessionRole::Joining | SessionRole::Client | SessionRole::Leaving)
        ) && kept.is_some_and(|k| k != JoinMethod::None) =>
        {
            kept
        }
        _ => now,
    }
}

/// Whether a special-effect list holds effect `id`. `head` is the first
/// node (0 = empty list); `node` reads one node's (effect ID, next node).
/// `None` (unknown) if a node can't be read or the walk reaches
/// [`sp_effect::MAX_NODES`] without an end (a cycle or a wrong offset).
pub fn list_has_effect(
    head: u64,
    id: i32,
    node: impl Fn(u64) -> Option<(i32, u64)>,
) -> Option<bool> {
    let mut at = head;
    for _ in 0..sp_effect::MAX_NODES {
        if at == 0 {
            return Some(false);
        }
        let (effect, next) = node(at)?;
        if effect == id {
            return Some(true);
        }
        at = next;
    }
    None
}

/// The block list's owning object, decoded from its first
/// [`bl::HEADER`] bytes (layout in `ds3_layout::block_list`; the field
/// names are guesses from the values).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BlockHeader {
    /// +0x08: the list's first byte.
    pub begin: u64,
    /// +0x10: the end of the last entry.
    pub end: u64,
    /// +0x18: the end of the reserved space.
    pub cap_end: u64,
    /// +0x28: capacity in entries.
    pub capacity: u32,
    /// +0x2C: seconds since the last refresh.
    pub timer: f32,
    /// +0x30: the refresh period, seconds.
    pub period: f32,
}

impl BlockHeader {
    /// The fields as they are, unchecked ([`decode_block_list`] validates
    /// them). `None` only if `b` is shorter than [`bl::HEADER`].
    pub fn from_bytes(b: &[u8]) -> Option<Self> {
        let b = b.get(..bl::HEADER)?;
        let q = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap_or_default());
        let d = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap_or_default());
        Some(Self {
            begin: q(bl::BEGIN),
            end: q(bl::END),
            cap_end: q(bl::CAP_END),
            capacity: d(bl::CAPACITY_FIELD),
            timer: f32::from_bits(d(bl::TIMER)),
            period: f32::from_bits(d(bl::PERIOD)),
        })
    }

    /// Entries between `begin` and `end`, when the gap is whole entries.
    pub fn entries(&self) -> Option<u64> {
        let d = self.end.checked_sub(self.begin)?;
        d.is_multiple_of(bl::ENTRY as u64)
            .then_some(d / bl::ENTRY as u64)
    }

    /// Entries between `begin` and `cap_end`, when the gap is whole entries.
    pub fn cap_entries(&self) -> Option<u64> {
        let d = self.cap_end.checked_sub(self.begin)?;
        d.is_multiple_of(bl::ENTRY as u64)
            .then_some(d / bl::ENTRY as u64)
    }
}

/// Decode and validate the block list's owning object at `obj_addr` from
/// its first [`bl::HEADER`] bytes. Strict, because a candidate chain may
/// land on any object: begin non-zero, begin <= end <= capacity end, whole
/// entries, capacity end = begin + 16000, capacity field 1000, period
/// 300.0, timer finite and within 0 to the period (plus a little slack),
/// and the list outside the object's own fields. The vtable is not checked
/// (it is build specific).
pub fn decode_block_list(header: &[u8], obj_addr: u64) -> Option<BlockHeader> {
    let h = BlockHeader::from_bytes(header)?;
    let ok = h.begin != 0
        && h.begin <= h.end
        && h.end <= h.cap_end
        && h.entries().is_some()
        && h.cap_entries() == Some(u64::from(bl::CAPACITY))
        && h.capacity == bl::CAPACITY
        && h.period == bl::PERIOD_S
        && h.timer.is_finite()
        && (0.0..=bl::PERIOD_S + bl::TIMER_SLACK_S).contains(&h.timer)
        && (h.cap_end <= obj_addr || h.begin >= obj_addr.saturating_add(bl::FIELDS_END));
    ok.then_some(h)
}

/// Whether one 16-byte entry is a lower-case hex SteamID64 with the
/// individual-account prefix.
pub fn is_block_entry(c: &[u8]) -> bool {
    c.len() == bl::ENTRY
        && c.starts_with(bl::ID_PREFIX)
        && c.iter()
            .all(|x| x.is_ascii_digit() || (b'a'..=b'f').contains(x))
}

/// The accounts in the list's text (`end - begin` bytes). Every entry must
/// be valid ([`is_block_entry`]); one bad entry, a partial entry or more
/// than the capacity gives `None`, so a half-written buffer is never
/// trusted. Empty text is an empty list.
pub fn parse_block_ids(text: &[u8]) -> Option<Vec<SteamId>> {
    if !text.len().is_multiple_of(bl::ENTRY) || text.len() > bl::ENTRY * bl::CAPACITY as usize {
        return None;
    }
    text.chunks(bl::ENTRY)
        .map(|c| {
            if !is_block_entry(c) {
                return None;
            }
            let s = std::str::from_utf8(c).ok()?;
            u64::from_str_radix(s, 16).ok().map(SteamId)
        })
        .collect()
}

/// The game's block list as read (`Game::block_list`).
#[derive(Clone, Debug, PartialEq)]
pub struct GameBlockList {
    /// The accounts, in the game's order (appended as they are blocked).
    pub ids: Vec<SteamId>,
    /// Seconds since the game's last refresh, and the refresh period.
    pub timer_s: f32,
    pub period_s: f32,
    /// Which candidate chain found the object (`block_list::CANDIDATES`).
    pub via: &'static str,
}

impl GameBlockList {
    /// Seconds until the game's next refresh (0 if overdue).
    pub fn refresh_in_s(&self) -> f32 {
        (self.period_s - self.timer_s).max(0.0)
    }
}

/// The game's block list as read by [`Game::block_list_shared`]: the
/// accounts are shared with the reader's cache instead of copied, so the
/// same allocation comes back until the list bytes are read again
/// (`Arc::ptr_eq` with the last one held tells whether they were).
#[derive(Clone, Debug)]
pub struct SharedBlockList {
    /// The accounts, in the game's order.
    pub ids: Arc<[SteamId]>,
    /// Seconds since the game's last refresh, and the refresh period.
    pub timer_s: f32,
    pub period_s: f32,
}

impl SharedBlockList {
    /// Seconds until the game's next refresh (0 if overdue).
    pub fn refresh_in_s(&self) -> f32 {
        (self.period_s - self.timer_s).max(0.0)
    }
}

/// The block list's owning object as validated (`Game::block_object`), for
/// the `actions` feature: the address it needs to write a field, and the
/// header it decides from. Same validation as [`Game::block_list`].
#[cfg(feature = "actions")]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BlockObject {
    /// The object's own address (its fields are at the `block_list`
    /// offsets from here).
    pub addr: u64,
    pub header: BlockHeader,
    /// Accounts in the list (the list parsed, as for `block_list`).
    pub count: usize,
    /// Which candidate chain found the object (`block_list::CANDIDATES`).
    pub via: &'static str,
}

/// One validated walk to the block list, shared by [`Game::block_list`]
/// and [`Game::block_object`].
struct FoundBlockList {
    #[cfg(feature = "actions")]
    addr: u64,
    header: BlockHeader,
    ids: Arc<[SteamId]>,
    via: &'static str,
}

/// One base's scan result, kept for the `game` command's report.
pub struct BaseStatus {
    pub name: &'static str,
    pub addr: Result<u64, String>,
}

/// The game's leave-session function as found by [`resolve_leave`]
/// (`actions` feature).
#[cfg(feature = "actions")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LeaveFunction {
    /// Absolute address in the game process.
    pub addr: u64,
    /// Offset from the module base (`act status` shows it).
    pub rva: u64,
    /// Call sites that matched, all loading the session manager.
    pub sites: usize,
}

/// The block list as last read through candidate `via`: while the header's
/// begin and end stay and its timer keeps counting up (no refresh), the
/// list bytes are not read again (the game rebuilds the list only at a
/// refresh).
struct BlockCache {
    via: usize,
    obj: u64,
    begin: u64,
    end: u64,
    timer: f32,
    ids: Arc<[SteamId]>,
    read_at: Instant,
}

impl BlockCache {
    /// Whether the list read `age` ago still holds for this header: same
    /// candidate, object, begin and end, the timer not lower (no refresh)
    /// and younger than [`BLOCK_TEXT_MAX_AGE`].
    fn covers(&self, via: usize, obj: u64, h: &BlockHeader, age: Duration) -> bool {
        (self.via, self.obj, self.begin, self.end) == (via, obj, h.begin, h.end)
            && h.timer >= self.timer
            && age < BLOCK_TEXT_MAX_AGE
    }
}

/// The list bytes are read again at least this often anyway (a reader
/// slower than the 300 s refresh could miss the timer going down).
const BLOCK_TEXT_MAX_AGE: Duration = Duration::from_secs(60);

/// An attached game: the process plus the globals found by AOB scan.
pub struct Game {
    proc: Process,
    pub pid: u32,
    pub bases: Vec<BaseStatus>,
    /// Index into `block_list::CANDIDATES` of the chain that last led to a
    /// valid block list.
    block_via: Cell<Option<usize>>,
    block_cache: RefCell<Option<BlockCache>>,
    /// What the latest poll read in each slot (1-5) whose ID text does not
    /// read ([`keep_slot`]).
    unread_slots: RefCell<[Option<UnreadSlot>; l::SESSION_SLOTS as usize]>,
    /// The leave function, resolved at attach from the same module copy as
    /// the bases (the image is not copied twice).
    #[cfg(feature = "actions")]
    leave: Result<LeaveFunction, String>,
}

impl Game {
    /// Find the running game, open it read-only and scan for every base
    /// (one copy of the module, one pass over it for every pattern).
    pub fn attach() -> Result<Self> {
        let pid = win::find_process(win::DS3_EXE).context("Dark Souls III isn't running")?;
        let proc = Process::open(pid, win::DS3_EXE)?;
        let image = proc.module_image();
        let mut game = Self {
            proc,
            pid,
            bases: l::BASES
                .iter()
                .map(|b| BaseStatus {
                    name: b.name,
                    addr: Err("not scanned".into()),
                })
                .collect(),
            block_via: Cell::new(None),
            block_cache: RefCell::new(None),
            unread_slots: RefCell::default(),
            #[cfg(feature = "actions")]
            leave: Err("not scanned".into()),
        };
        game.scan(&image);
        Ok(game)
    }

    /// How many bases are not resolved (each [`BaseStatus`] says why).
    pub fn missing_bases(&self) -> usize {
        self.bases.iter().filter(|b| b.addr.is_err()).count()
    }

    /// Copy the module again and resolve the bases still missing (a pattern
    /// may not match while the game is still starting). Returns the names
    /// newly found; nothing is copied when none is missing.
    pub fn resolve_missing(&mut self) -> Vec<&'static str> {
        if self.missing_bases() == 0 {
            return Vec::new();
        }
        let image = self.proc.module_image();
        self.scan(&image)
    }

    /// Resolve every base not resolved yet in `image` (and, `actions`, the
    /// leave function once the session manager is known), all patterns in
    /// one pass ([`find_patterns`]). Returns the names newly found.
    fn scan(&mut self, image: &[u8]) -> Vec<&'static str> {
        let todo: Vec<usize> = (0..l::BASES.len())
            .filter(|&i| self.bases.get(i).is_some_and(|b| b.addr.is_err()))
            .collect();
        #[cfg_attr(not(feature = "actions"), allow(unused_mut))]
        let mut texts: Vec<&str> = todo.iter().map(|&i| l::BASES[i].aob).collect();
        #[cfg(feature = "actions")]
        let leave_at = self.leave.is_err().then(|| {
            texts.push(l::leave::CALL_SITE);
            texts.len() - 1
        });
        let hits = find_patterns(image, &texts);
        let mut found = Vec::new();
        for (k, &i) in todo.iter().enumerate() {
            let b = l::BASES[i];
            let addr = match &hits[k] {
                Ok(h) => resolve_hits(image, b, h),
                Err(e) => Err(e.clone()),
            }
            .map(|off| self.proc.base + off as u64);
            if addr.is_ok() {
                found.push(b.name);
            }
            self.bases[i].addr = addr;
        }
        // From the manager static the bases already found, as an offset.
        #[cfg(feature = "actions")]
        if let Some(k) = leave_at {
            let base = self.proc.base;
            self.leave = self
                .base(&l::SPRJ_SESSION_MANAGER)
                .map(|a| (a - base) as usize)
                .ok_or_else(|| String::from("SprjSessionManager not found"))
                .and_then(|manager| match &hits[k] {
                    Ok(sites) => resolve_leave(image, manager, sites),
                    Err(e) => Err(e.clone()),
                })
                .map(|(off, sites)| LeaveFunction {
                    addr: base + off as u64,
                    rva: off as u64,
                    sites,
                });
        }
        found
    }

    /// Address of a resolved base (the global pointer's own address).
    fn base(&self, b: &Base) -> Option<u64> {
        self.bases
            .iter()
            .find(|s| s.name == b.name)
            .and_then(|s| s.addr.as_ref().ok().copied())
    }

    /// When the game process the reader opened started
    /// (`procmem::creation_time`): a handle opened later by pid names the
    /// same process only if its start is the same.
    #[cfg(feature = "actions")]
    pub fn created(&self) -> Option<u64> {
        self.proc.created()
    }

    /// Whether the game is still running (reads start failing once it exits).
    pub fn alive(&self) -> bool {
        self.proc.u8(self.proc.base).is_some()
    }

    /// Players in session slots 1-5 (empty slots, and slots that don't
    /// decode as a loaded character, [`keep_slot`], are skipped; a slot
    /// whose ID text does not read shows from the second poll that read
    /// the same data in it). Reads: the array pointer (two), slots 1-5's pointers in
    /// one, then four per filled slot (the game-data and network-object
    /// pointers in one, the game data in one block, the character and team
    /// type, the connection handle).
    pub fn session_players(&self) -> Vec<SessionPlayer> {
        let Some(array) = self
            .base(&l::WORLD_CHR_MAN)
            .and_then(|w| self.proc.chain(w, &[l::SESSION_PLAYERS]))
        else {
            return Vec::new();
        };
        let prev = self.unread_slots.take();
        let mut next: [Option<UnreadSlot>; l::SESSION_SLOTS as usize] = Default::default();
        let players = (1..=l::SESSION_SLOTS)
            .zip(self.slot_pointers(array))
            .zip(prev.iter().zip(next.iter_mut()))
            .filter(|&((_, ins), _)| ins != 0)
            .filter_map(|((slot, ins), (prev, next))| {
                self.session_player(slot, ins, prev.as_ref(), next)
            })
            .collect();
        self.unread_slots.replace(next);
        players
    }

    /// Slots 1-5's PlayerIns pointers (0 = empty or unreadable): one read
    /// of the array, or one read per slot if that fails.
    fn slot_pointers(&self, array: u64) -> [u64; l::SESSION_SLOTS as usize] {
        let mut b = [0u8; SLOT_ARRAY_LEN];
        if let Some(first) = array.checked_add(l::SESSION_SLOT_STRIDE)
            && self.proc.read(first, &mut b)
        {
            return decode_slot_pointers(&b);
        }
        std::array::from_fn(|k| {
            (k as u64 + 1)
                .checked_mul(l::SESSION_SLOT_STRIDE)
                .and_then(|o| array.checked_add(o))
                .and_then(|a| self.proc.ptr(a))
                .unwrap_or(0)
        })
    }

    /// The player at PlayerIns `ins`; `None` if any read fails or the data
    /// is not a loaded character (never a field read as 0; [`keep_slot`],
    /// with what the previous poll read in this slot, `prev`, and what to
    /// remember of this one, `next`).
    fn session_player(
        &self,
        slot: u64,
        ins: u64,
        prev: Option<&UnreadSlot>,
        next: &mut Option<UnreadSlot>,
    ) -> Option<SessionPlayer> {
        let (data_ptr, net) = self.player_pointers(ins)?;
        let data = self.player_data(data_ptr)?;
        let (keep, seen) = keep_slot(data_ptr, &data, prev);
        *next = seen;
        if !keep {
            return None;
        }
        // Character and team type in one read.
        const LEN: usize = (chr::TEAM_TYPE - chr::CHARACTER_TYPE + 4) as usize;
        let mut b = [0u8; LEN];
        if !self
            .proc
            .read(ins.checked_add(chr::CHARACTER_TYPE)?, &mut b)
        {
            return None;
        }
        let team = (chr::TEAM_TYPE - chr::CHARACTER_TYPE) as usize;
        Some(SessionPlayer {
            slot,
            character_type: u32::from_le_bytes(b[..4].try_into().ok()?),
            team_type: u32::from_le_bytes(b[team..team + 4].try_into().ok()?),
            data,
            // Unreadable is `None`; the slot itself is still a player.
            net_handle: net
                .and_then(|n| self.proc.u64(n.checked_add(chr::NET_HANDLE)?))
                .filter(|&h| h != 0),
        })
    }

    /// The PlayerGameData pointer (required) and the network-object pointer
    /// (`None` when null) of PlayerIns `ins`, in one read of
    /// `chr::POINTERS_LEN` bytes; if that read fails, the game-data pointer
    /// alone, as before the network object was read.
    fn player_pointers(&self, ins: u64) -> Option<(u64, Option<u64>)> {
        let at = ins.checked_add(chr::GAME_DATA)?;
        let mut b = [0u8; chr::POINTERS_LEN];
        if !self.proc.read(at, &mut b) {
            return Some((self.proc.ptr(at)?, None));
        }
        let word = |off: u64| {
            let i = (off - chr::GAME_DATA) as usize;
            u64::from_le_bytes(b[i..i + 8].try_into().unwrap_or_default())
        };
        let data = word(chr::GAME_DATA);
        let net = word(chr::NET);
        (data != 0).then_some((data, (net != 0).then_some(net)))
    }

    /// The game's connection list (`ds3_layout::conn`), validated whole:
    /// the session manager and its connection object (two pointer reads),
    /// the vector's begin and end (one), its entry pointers (one), then
    /// one read per entry. Nothing is cached: an entry freed and another
    /// allocated at its address between two polls would otherwise keep the
    /// old account. Any failed read or check refuses the whole read.
    /// (The monitor reads it with the role, [`Game::connections_and_role`].)
    #[allow(dead_code)]
    pub fn connections(&self) -> ConnRead {
        self.connections_of(self.session_manager())
    }

    /// The connection list (when `conn`) and this player's session role,
    /// as [`Game::connections`] and [`Game::session_role`] read them, with
    /// the session manager pointer read once for both (the monitor's poll).
    pub fn connections_and_role(&self, conn: bool) -> (Option<ConnRead>, Option<SessionRole>) {
        let manager = self.session_manager();
        let conns = conn.then(|| self.connections_of(manager));
        (conns, self.role_of(manager))
    }

    /// [`Game::connections`] from the session manager `manager` as read.
    fn connections_of(&self, manager: Option<u64>) -> ConnRead {
        let mut r = ConnRead {
            manager,
            object: None,
            vector: None,
            result: Err(ConnFail::Object),
        };
        let Some(sm) = r.manager else { return r };
        r.object = sm
            .checked_add(l::conn::OBJECT)
            .and_then(|a| self.proc.ptr(a));
        let Some(obj) = r.object else { return r };
        r.result = Err(ConnFail::Vector);
        let mut v = [0u8; 16];
        if !obj
            .checked_add(l::conn::BEGIN)
            .is_some_and(|a| self.proc.read(a, &mut v))
        {
            return r;
        }
        r.vector = Some((
            u64::from_le_bytes(v[..8].try_into().unwrap_or_default()),
            u64::from_le_bytes(v[8..].try_into().unwrap_or_default()),
        ));
        r.result = self.conn_entries(&v);
        r
    }

    /// The entries of a vector whose begin/end bytes are `v`, validated.
    fn conn_entries(&self, v: &[u8; 16]) -> Result<Vec<ConnEntry>, ConnFail> {
        let (begin, count) = decode_conn_vector(v)?;
        if count == 0 {
            return Ok(Vec::new());
        }
        let mut b = vec![0u8; count * 8];
        if !self.proc.read(begin, &mut b) {
            return Err(ConnFail::Entry);
        }
        let entries = decode_conn_pointers(&b)?
            .into_iter()
            .map(|p| {
                let mut e = [0u8; l::conn::ENTRY_LEN];
                let at = p.checked_add(l::conn::ENTRY_START).ok_or(ConnFail::Entry)?;
                if self.proc.read(at, &mut e) {
                    Ok(decode_conn_entry(&e))
                } else {
                    Err(ConnFail::Entry)
                }
            })
            .collect::<Result<Vec<_>, _>>()?;
        check_conn_entries(&entries)?;
        Ok(entries)
    }

    /// The game's Recently Played With list (newest first, as the game keeps it).
    pub fn recent_players(&self) -> Vec<PlayerData> {
        let Some(gdm) = self.base(&l::GAME_DATA_MAN) else {
            return Vec::new();
        };
        let Some(container) = self.proc.chain(gdm, &[l::RECENT_CONTAINER]) else {
            return Vec::new();
        };
        (0..l::RECENT_ENTRIES)
            .filter_map(|i| {
                let off = i
                    .checked_mul(l::RECENT_STRIDE)?
                    .checked_add(l::RECENT_FIRST)?;
                self.player_data(self.proc.ptr(container.checked_add(off)?)?)
            })
            .collect()
    }

    /// (players, phantoms) in the world, as the game counts them.
    pub fn counts(&self) -> Option<(u32, u32)> {
        let gm = self.proc.ptr(self.base(&l::GAME_MAN)?)?;
        Some((
            self.proc.u32(gm.checked_add(l::PLAYER_COUNT)?)?,
            self.proc.u32(gm.checked_add(l::PHANTOM_COUNT)?)?,
        ))
    }

    /// This player's session role. `None` if the session manager isn't
    /// found or not created yet (title screen).
    pub fn session_role(&self) -> Option<SessionRole> {
        self.role_of(self.session_manager())
    }

    /// The session manager object and this player's session role read
    /// from it (the reads of [`Game::session_role`]), for a check that both
    /// still hold right before an action.
    #[cfg(feature = "actions")]
    pub fn session_manager_and_role(&self) -> (Option<u64>, Option<SessionRole>) {
        let manager = self.session_manager();
        (manager, self.role_of(manager))
    }

    /// [`Game::session_role`] from the session manager `manager` as read.
    fn role_of(&self, manager: Option<u64>) -> Option<SessionRole> {
        let sm = manager?;
        self.proc
            .u8(sm.checked_add(l::SESSION_STATE)?)
            .map(SessionRole::from_byte)
    }

    /// The session manager object (`[SprjSessionManager]`, non-null).
    /// `None` if the static isn't found or the object isn't created yet.
    pub fn session_manager(&self) -> Option<u64> {
        self.proc.ptr(self.base(&l::SPRJ_SESSION_MANAGER)?)
    }

    /// The game's leave-session function, resolved at attach
    /// ([`resolve_leave`]). The error names the check that failed.
    #[cfg(feature = "actions")]
    pub fn leave_function(&self) -> Result<LeaveFunction, String> {
        self.leave
            .clone()
            .map_err(|e| format!("leave function not found: {e}"))
    }

    /// Whether a loading screen is showing: the local player's animation
    /// is -1 (`ds3_layout::loading`). `None` when
    /// the chain can't be followed, which may itself happen while loading.
    #[cfg(feature = "actions")]
    pub fn loading(&self) -> Option<bool> {
        use crate::ds3_layout::loading;
        let obj = self
            .proc
            .chain(self.base(&l::WORLD_CHR_MAN)?, &loading::CHAIN)?;
        let anim = self.proc.u32(obj.checked_add(loading::ANIMATION)?)? as i32;
        Some(anim == loading::LOADING)
    }

    /// The raw join-method value (`[GameMan]+C54`, signed). `None` if
    /// `GameMan` isn't found or the object isn't created yet.
    pub fn join_method_raw(&self) -> Option<i32> {
        let gm = self.proc.ptr(self.base(&l::GAME_MAN)?)?;
        self.proc
            .u32(gm.checked_add(l::JOIN_METHOD)?)
            .map(|v| v as i32)
    }

    /// How this player joined the current world.
    pub fn join_method(&self) -> Option<JoinMethod> {
        self.join_method_raw().map(JoinMethod::from_raw)
    }

    /// Whether the game is searching for a world to invade: effect 9200 in
    /// this player's special-effect list. `None` if
    /// the list can't be reached or walked to its end. One read per node
    /// (its ID and next pointer together), at most
    /// [`sp_effect::MAX_NODES`] nodes; the monitor asks once a second.
    pub fn searching_invasion(&self) -> Option<bool> {
        let list = self
            .proc
            .chain(self.base(&l::GAME_DATA_MAN)?, &sp_effect::LIST)?;
        let head = self.proc.u64(list.checked_add(sp_effect::HEAD)?)?;
        list_has_effect(head, sp_effect::SEARCHING_INVASION, |n| {
            // ID at +0x60 and next at +0x78 in one 0x20-byte read.
            let mut b = [0u8; (sp_effect::NEXT - sp_effect::ID + 8) as usize];
            if !self.proc.read(n.checked_add(sp_effect::ID)?, &mut b) {
                return None;
            }
            let at = (sp_effect::NEXT - sp_effect::ID) as usize;
            let id = i32::from_le_bytes(b[..4].try_into().ok()?);
            let next = u64::from_le_bytes(b[at..at + 8].try_into().ok()?);
            Some((id, next))
        })
    }

    /// The game's copy of the accounts this account blocked on Steam.
    /// Tries the chain that worked last time first (two pointer reads and
    /// the header; the list bytes only when begin or end moved, the timer
    /// went down, i.e. a refresh, or [`BLOCK_TEXT_MAX_AGE`] passed), then
    /// every candidate in order (`block_list::CANDIDATES`). `None` when no
    /// candidate leads to an object that validates and a list that parses;
    /// never an error.
    pub fn block_list(&self) -> Option<GameBlockList> {
        self.find_block_list().map(|f| GameBlockList {
            ids: f.ids.to_vec(),
            timer_s: f.header.timer,
            period_s: f.header.period,
            via: f.via,
        })
    }

    /// [`Game::block_list`] (the same reads) with the accounts shared
    /// with the cache, not copied: the monitor rebuilds its set of them
    /// only when they were read again.
    pub fn block_list_shared(&self) -> Option<SharedBlockList> {
        self.find_block_list().map(|f| SharedBlockList {
            ids: f.ids,
            timer_s: f.header.timer,
            period_s: f.header.period,
        })
    }

    /// The block list's owning object, found and validated exactly as
    /// [`Game::block_list`] does (same candidates, same cache, the list
    /// must parse too). Read-only; the `actions` feature writes through
    /// its own handle at the address returned.
    #[cfg(feature = "actions")]
    pub fn block_object(&self) -> Option<BlockObject> {
        self.find_block_list().map(|f| BlockObject {
            addr: f.addr,
            header: f.header,
            count: f.ids.len(),
            via: f.via,
        })
    }

    /// The cached candidate first, then every other one in order.
    fn find_block_list(&self) -> Option<FoundBlockList> {
        let cached = self.block_via.get();
        if let Some(i) = cached
            && let Some(found) = self.block_list_via(i)
        {
            return Some(found);
        }
        self.block_via.set(None);
        self.block_cache.replace(None);
        let (i, found) = (0..bl::CANDIDATES.len())
            .filter(|&i| Some(i) != cached)
            .find_map(|i| self.block_list_via(i).map(|found| (i, found)))?;
        self.block_via.set(Some(i));
        Some(found)
    }

    /// The block list through candidate `i`, validated.
    fn block_list_via(&self, i: usize) -> Option<FoundBlockList> {
        let c = bl::CANDIDATES.get(i)?;
        let start = match c.start {
            bl::Start::Base(b) => self.base(b)?,
            bl::Start::Module(off) => {
                if off >= self.proc.size as u64 {
                    return None;
                }
                self.proc.base.checked_add(off)?
            }
        };
        let obj = self.proc.chain(start, c.offsets)?;
        let mut head = [0u8; bl::HEADER];
        if !self.proc.read(obj, &mut head) {
            return None;
        }
        let h = decode_block_list(&head, obj)?;
        let ids = match self.cached_block_ids(i, obj, &h) {
            Some(ids) => ids,
            None => {
                // At most 16000 bytes: validation ties end to the capacity end.
                let mut text = vec![0u8; (h.end - h.begin) as usize];
                if !text.is_empty() && !self.proc.read(h.begin, &mut text) {
                    return None;
                }
                let ids: Arc<[SteamId]> = parse_block_ids(&text)?.into();
                self.block_cache.replace(Some(BlockCache {
                    via: i,
                    obj,
                    begin: h.begin,
                    end: h.end,
                    timer: h.timer,
                    ids: Arc::clone(&ids),
                    read_at: Instant::now(),
                }));
                ids
            }
        };
        Some(FoundBlockList {
            #[cfg(feature = "actions")]
            addr: obj,
            header: h,
            ids,
            via: c.via,
        })
    }

    /// The list as last read, if this header shows no refresh since then
    /// (same candidate, object, begin and end; the timer not lower; read
    /// less than [`BLOCK_TEXT_MAX_AGE`] ago). Keeps the new timer.
    fn cached_block_ids(&self, via: usize, obj: u64, h: &BlockHeader) -> Option<Arc<[SteamId]>> {
        let mut cache = self.block_cache.borrow_mut();
        let c = cache.as_mut()?;
        if !c.covers(via, obj, h, c.read_at.elapsed()) {
            return None;
        }
        c.timer = h.timer;
        Some(Arc::clone(&c.ids))
    }

    /// One PlayerGameData at `p`, read as one block ([`pgd::BLOCK_LEN`]
    /// bytes, on the stack) and decoded by [`decode_player_data`]. `None`
    /// if the block can't be read or the name is empty.
    fn player_data(&self, p: u64) -> Option<PlayerData> {
        let mut b = [0u8; pgd::BLOCK_LEN];
        if !self.proc.read(p.checked_add(pgd::BLOCK_START)?, &mut b) {
            return None;
        }
        decode_player_data(&b)
    }
}

// ---------------------------------------------------------------------------
// Names for the game's codes; anything not listed prints as `?<n>`.
// ---------------------------------------------------------------------------

/// The game's "no item" marker (all bits set).
pub const NO_ITEM: u32 = u32::MAX;
/// The item the game puts in an empty hand slot.
pub const FIST: u32 = 110_000;

fn listed(v: u32, list: &[(u32, &str)]) -> String {
    list.iter()
        .find(|(k, _)| *k == v)
        .map_or_else(|| format!("?{v}"), |(_, n)| (*n).to_string())
}

pub fn covenant_name(v: u8) -> String {
    listed(
        v.into(),
        &[
            (0, "none"),
            (1, "Blade of the Darkmoon"),
            (2, "Warriors of Sunlight"),
            (3, "Mound-makers"),
            (4, "Spears of the Church"),
            (5, "Rosaria's Fingers"),
            (6, "Watchdogs of Farron"),
            (7, "Aldrich Faithful"),
            (8, "Way of Blue"),
            (9, "Blue Sentinels"),
        ],
    )
}

pub fn character_type_name(v: u32) -> String {
    listed(v, &[(0, "host"), (1, "phantom"), (2, "dark spirit")])
}

pub fn team_name(v: u32) -> String {
    listed(
        v,
        &[
            (0, "none"),
            (1, "host"),
            (2, "phantom"),
            (3, "black phantom"),
            (4, "hollow"),
            (8, "friend"),
            (12, "battle friend"),
            (16, "dark spirit"),
            (17, "Watchdog of Farron"),
            (18, "Aldrich Faithful"),
            (24, "darkwraith"),
            (29, "arena"),
            (31, "mad phantom"),
            (32, "mad spirit"),
        ],
    )
}

pub fn invade_type_name(v: u8) -> String {
    listed(
        v.into(),
        &[
            (0, "none"),
            (1, "co-op"),
            (2, "invasion"),
            (3, "invasion"),
            (4, "mad phantom"),
            (6, "sinner hunter"),
            (7, "red hunter"),
            (8, "guardian of Rosaria"),
            (9, "guardian of the forest"),
            (10, "guardian of Anor"),
            (11, "avatar"),
            (12, "battle royal"),
            (13, "umbasa white"),
            (14, "umbasa red"),
            (15, "berserker red"),
            (16, "force join umbasa"),
            (17, "force join berserker"),
            (18, "join session white"),
            (19, "force join session"),
            (20, "red hunter"),
            (21, "blue sentinel"),
        ],
    )
}

/// NAT type as a number 0-3, or `?` with the raw value when it's out of range
/// (a sign the offset is wrong for this game version).
pub fn nat_text(v: u32) -> String {
    if v <= 3 {
        v.to_string()
    } else {
        format!("?{v:#x}")
    }
}

/// An item ID, or `none` for the empty marker (no name lookup).
pub fn item_text(v: u32) -> String {
    if v == NO_ITEM {
        "none".into()
    } else {
        v.to_string()
    }
}

/// An item's name when known, else [`item_text`].
fn named(name: Option<&str>, v: u32) -> String {
    match name {
        Some(name) if v != NO_ITEM => name.to_string(),
        _ => item_text(v),
    }
}

/// An armour piece: its name when known (`src/ds3_items.tsv`), else the ID.
pub fn armor_text(v: u32) -> String {
    named(itemnames::armor(v), v)
}

/// A ring: its name when known, else the ID.
pub fn ring_text(v: u32) -> String {
    named(itemnames::ring(v), v)
}

/// A good (consumables, covenant items, spells): its name when known.
pub fn good_text(v: u32) -> String {
    named(itemnames::good(v), v)
}

/// Infusion names by the hundreds digit of a weapon ID (0-15).
pub const INFUSIONS: [&str; 16] = [
    "",
    "Heavy",
    "Sharp",
    "Refined",
    "Simple",
    "Crystal",
    "Fire",
    "Chaos",
    "Lightning",
    "Deep",
    "Dark",
    "Poison",
    "Blood",
    "Raw",
    "Blessed",
    "Hollow",
];

/// A weapon: its name with the upgrade level when known (e.g.
/// "Longsword+5"), else the ID split the way the game builds it: base
/// weapon, infusion in the hundreds (0-1500) and upgrade level in the
/// units (0-10), e.g. `2140005` = base 2140000, no infusion, +5.
pub fn weapon_text(v: u32) -> String {
    weapon_text_from(v, itemnames::weapon(v))
}

/// A weapon ID split the way the game builds it: the base weapon (the
/// ID without its last four digits), the infusion (hundreds, [`INFUSIONS`];
/// `None` for one the table doesn't list, `""` for none) and the upgrade
/// level (units). `None` when the level is above 10: no weapon ID.
pub fn weapon_parts(id: u32) -> Option<(u32, Option<&'static str>, u32)> {
    let rest = id % 10_000;
    let level = rest % 100;
    (level <= 10).then(|| {
        let infusion = INFUSIONS.get((rest / 100) as usize).copied();
        (id - rest, infusion, level)
    })
}

/// [`weapon_text`] with the name lookup's answer passed in.
fn weapon_text_from(v: u32, name: Option<String>) -> String {
    if v == NO_ITEM {
        return "none".into();
    }
    if let Some(name) = name {
        return name;
    }
    match (v, weapon_parts(v)) {
        (FIST, _) => "fist".into(),
        (_, Some((base, Some(""), lvl))) => format!("{base} +{lvl}"),
        (_, Some((base, Some(name), lvl))) => format!("{base} {name} +{lvl}"),
        _ => v.to_string(),
    }
}

/// Every pattern's matches in `image`, all in one pass
/// (`aob::find_many`); a pattern that doesn't parse gives its error.
fn find_patterns(image: &[u8], texts: &[&str]) -> Vec<Result<Vec<usize>, String>> {
    let parsed: Vec<Result<aob::Pattern, String>> = texts.iter().map(|t| aob::parse(t)).collect();
    let ok: Vec<&[Option<u8>]> = parsed
        .iter()
        .filter_map(|p| p.as_ref().ok().map(Vec::as_slice))
        .collect();
    let mut hits = aob::find_many(image, &ok).into_iter();
    parsed
        .into_iter()
        .map(|p| p.map(|_| hits.next().unwrap_or_default()))
        .collect()
}

/// Find a base in the module image: the AOB match, then the RIP-relative
/// target ([`resolve_hits`]). Returns the offset from the module base.
#[cfg_attr(not(test), allow(dead_code))]
fn resolve(image: &[u8], b: &Base) -> Result<usize, String> {
    let hits = find_patterns(image, &[b.aob])
        .pop()
        .unwrap_or_else(|| Err("no pattern".into()))?;
    resolve_hits(image, b, &hits)
}

/// The global a base's pattern matches (`hits`) load. Returns the offset
/// from the module base.
///
/// A match counts only if its instruction is a RIP-relative load
/// (`aob::rip_global`: the ModRM byte says so, which matters for a pattern
/// with a wildcard ModRM such as `GameMan`'s) and the global lies inside
/// the module image; any other match is not a match.
///
/// The pattern may match in several places as long as every match loads
/// the same global (the `SprjSessionManager` pattern matches twice).
/// Matches that disagree are refused: a pattern
/// pointing at two different globals can't be trusted.
fn resolve_hits(image: &[u8], b: &Base, hits: &[usize]) -> Result<usize, String> {
    let mut target = None;
    for &at in hits {
        let Some(t) = at
            .checked_add(b.instr_offset)
            .and_then(|i| aob::rip_global(image, i, b.disp_at, b.instr_len))
        else {
            continue;
        };
        match target {
            None => target = Some(t),
            Some(first) if first != t => {
                return Err(format!(
                    "pattern matched {} times with different targets",
                    hits.len()
                ));
            }
            Some(_) => {}
        }
    }
    match target {
        Some(t) => Ok(t),
        None if hits.is_empty() => Err("pattern not found".into()),
        None => Err(format!(
            "pattern matched {} time(s), none a RIP-relative load of a global inside the module",
            hits.len()
        )),
    }
}

/// Find the game's leave function in the module image from its call sites
/// (`ds3_layout::leave`; `sites`: the call-site pattern's matches, from the
/// attach's one pass). `manager` is the `SprjSessionManager` static's
/// offset as ds3sm's own pattern found it. Returns the function's offset
/// and the number of call sites.
///
/// Rule: every call site must load exactly that static into `rcx` (the
/// pattern then checks itself against an independent pattern); at least
/// one must match; the target of the first (lowest) call site is taken
/// (the installed exe has two byte-identical copies of the function, one
/// per site); the target
/// must lie inside the image and start with the function's prologue, which
/// reads the session state. The error names the failed check.
#[cfg(feature = "actions")]
fn resolve_leave(image: &[u8], manager: usize, sites: &[usize]) -> Result<(usize, usize), String> {
    use crate::ds3_layout::leave as lv;
    let first = *sites.first().ok_or("call-site pattern not found")?;
    for &at in sites {
        let loads = aob::rip_target(image, at, lv::LOAD_DISP_AT, lv::LOAD_LEN);
        if loads != Some(manager) {
            return Err(format!(
                "a call site (of {}) loads another static than SprjSessionManager",
                sites.len()
            ));
        }
    }
    let func = aob::rip_target(image, first + lv::CALL_AT, lv::CALL_DISP_AT, lv::CALL_LEN)
        .filter(|&t| t < image.len())
        .ok_or("call target outside the module")?;
    let prologue = aob::parse(lv::PROLOGUE)?;
    if !aob::matches_at(image, func, &prologue) {
        return Err("call target does not start with the expected prologue".into());
    }
    Ok((func, sites.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::itemnames::{Kind, Table};
    use std::collections::HashSet;

    /// The text helpers with an explicit name table instead of the
    /// embedded one.
    fn named_with(t: &Table, kind: Kind, v: u32) -> String {
        named(t.name(kind, v), v)
    }

    fn weapon_text_with(t: &Table, v: u32) -> String {
        weapon_text_from(v, t.weapon(v))
    }

    /// Writes `mov rcx, [rip+disp]` then a marker byte at `at`, loading the
    /// global at offset `target`.
    fn put_load(image: &mut [u8], at: usize, target: usize) {
        let disp = (target as i64 - (at as i64 + 7)) as i32;
        image[at..at + 3].copy_from_slice(&[0x48, 0x8B, 0x0D]);
        image[at + 3..at + 7].copy_from_slice(&disp.to_le_bytes());
        image[at + 7] = 0xC3;
    }

    #[test]
    fn a_base_may_match_twice_if_both_load_the_same_global() {
        let base = Base {
            name: "Test",
            aob: "48 8B 0D ?? ?? ?? ?? C3",
            instr_offset: 0,
            disp_at: 3,
            instr_len: 7,
        };
        let mut image = vec![0u8; 0x200];
        assert!(resolve(&image, &base).unwrap_err().contains("not found"));
        put_load(&mut image, 0x10, 0x100);
        assert_eq!(resolve(&image, &base), Ok(0x100));
        put_load(&mut image, 0x40, 0x100);
        assert_eq!(resolve(&image, &base), Ok(0x100));
        put_load(&mut image, 0x80, 0x180);
        assert!(
            resolve(&image, &base)
                .unwrap_err()
                .contains("different targets")
        );
    }

    fn player(slot: u64, sid: Option<u64>) -> SessionPlayer {
        SessionPlayer {
            slot,
            character_type: 0,
            team_type: 0,
            data: PlayerData {
                name: format!("p{slot}"),
                steam_id: sid.map(SteamId),
                ..Default::default()
            },
            net_handle: None,
        }
    }

    #[test]
    fn identities_are_confirmed_missing_or_unreadable() {
        let peers: HashSet<SteamId> = [SteamId(1), SteamId(2), SteamId(9)].into();
        let players = [player(1, Some(1)), player(2, Some(5)), player(3, None)];
        let (ids, unclaimed) = identity_check(&players, &peers);
        assert_eq!(
            ids,
            vec![
                Identity::Confirmed,
                Identity::NoSteamSession,
                Identity::Unreadable
            ]
        );
        assert_eq!(unclaimed, vec![SteamId(2), SteamId(9)]);
        // The monitor's part alone, into a reused list.
        let mut out: Vec<Identity> = (0..5).map(|_| Identity::Unreadable).collect();
        identities_into(&players, &peers, &mut out);
        assert_eq!(out, ids);
        identities_into(&[], &peers, &mut out);
        assert!(out.is_empty());
    }

    /// The 16 bytes of a vector's begin and end.
    fn vector(begin: u64, end: u64) -> [u8; 16] {
        let mut b = [0u8; 16];
        b[..8].copy_from_slice(&begin.to_le_bytes());
        b[8..].copy_from_slice(&end.to_le_bytes());
        b
    }

    #[test]
    fn a_connection_vector_is_refused_unless_every_check_holds() {
        let begin = 0x1_2345_6780;
        assert_eq!(
            decode_conn_vector(&vector(begin, begin + 24)),
            Ok((begin, 3))
        );
        assert_eq!(decode_conn_vector(&vector(begin, begin)), Ok((begin, 0)));
        let max = l::conn::MAX_ENTRIES as u64;
        assert_eq!(
            decode_conn_vector(&vector(begin, begin + 8 * max)),
            Ok((begin, l::conn::MAX_ENTRIES))
        );
        for (b, e) in [
            (0, 0),                               // null
            (0, 24),                              // null begin
            (begin, begin - 8),                   // end below begin
            (begin, begin + 12),                  // not whole pointers
            (begin, begin + 8 * (max + 1)),       // too many
            (begin + 4, begin + 12),              // misaligned
            (0x8000, 0x8008),                     // below 64 KiB
            (0x8000_0000_0000, 0x8000_0000_0008), // not user space
        ] {
            assert_eq!(
                decode_conn_vector(&vector(b, e)),
                Err(ConnFail::Vector),
                "{b:#x}..{e:#x}"
            );
        }
    }

    #[test]
    fn entry_pointers_and_entries_decode() {
        let words = |v: &[u64]| v.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>();
        assert_eq!(
            decode_conn_pointers(&words(&[0x1_0000_1000, 0x1_0000_2000])),
            Ok(vec![0x1_0000_1000, 0x1_0000_2000])
        );
        for bad in [0, 0x10, 0x1_0000_1004, 0x8000_0000_0000] {
            assert_eq!(
                decode_conn_pointers(&words(&[0x1_0000_1000, bad])),
                Err(ConnFail::Entry)
            );
        }
        assert_eq!(decode_conn_pointers(&[0u8; 12]), Err(ConnFail::Entry));
        let mut e = [0u8; l::conn::ENTRY_LEN];
        let at = |off: u64| (off - l::conn::ENTRY_START) as usize;
        e[at(l::conn::ENTRY_HANDLE)..][..8].copy_from_slice(&7u64.to_le_bytes());
        e[at(l::conn::ENTRY_STEAM_ID)..][..8].copy_from_slice(&76561198000000101u64.to_le_bytes());
        assert_eq!(
            decode_conn_entry(&e),
            ConnEntry {
                handle: 7,
                steam_id: 76561198000000101
            }
        );
        assert_eq!(l::conn::ENTRY_LEN, 0x68);
        assert_eq!(chr::POINTERS_LEN, 0x38);
    }

    #[test]
    fn duplicate_or_zero_handles_refuse_the_list() {
        let e = |handle| ConnEntry {
            handle,
            steam_id: 76561198000000101,
        };
        assert_eq!(check_conn_entries(&[]), Ok(()));
        assert_eq!(check_conn_entries(&[e(1), e(2)]), Ok(()));
        assert_eq!(check_conn_entries(&[e(1), e(1)]), Err(ConnFail::Handles));
        assert_eq!(check_conn_entries(&[e(1), e(0)]), Err(ConnFail::Handles));
        assert_eq!(ConnFail::Object.token(), "vector");
        assert_eq!(ConnFail::Handles.token(), "handles");
    }

    /// A slot gets the account of the entry its handle names, only if that
    /// ID is a standard one with a live Steam session (or the local
    /// account); an entry that fails proves nothing and gives `None`, as do
    /// a handle no entry has, no handle, and one entry claimed by two slots.
    #[test]
    fn slots_get_their_connections_account_only_when_usable() {
        let (a, b, me) = (
            SteamId(76561198000000101),
            SteamId(76561198000000102),
            SteamId(76561198000000109),
        );
        let odd = 0x0111_4881_0000_0201_u64;
        let entries = [
            ConnEntry {
                handle: 10,
                steam_id: a.0,
            },
            ConnEntry {
                handle: 11,
                steam_id: odd,
            },
            ConnEntry {
                handle: 12,
                steam_id: b.0,
            },
            ConnEntry {
                handle: 13,
                steam_id: me.0,
            },
        ];
        let live: HashSet<SteamId> = [a, SteamId(odd)].into();
        let slot = |n, h: Option<u64>| SessionPlayer {
            net_handle: h,
            ..player(n, Some(1))
        };
        let players = [
            slot(1, Some(10)), // a: live
            slot(2, Some(11)), // non-standard ID, even with a "session"
            slot(3, Some(12)), // b: standard, no session
            slot(4, Some(13)), // the local account
            slot(5, Some(99)), // no entry
        ];
        assert_eq!(
            conn_ids(&players, &entries, &live, Some(me)),
            [Some(a), None, None, Some(me), None]
        );
        assert_eq!(
            conn_ids(&players, &entries, &live, None),
            [Some(a), None, None, None, None]
        );
        let two = [slot(1, Some(10)), slot(2, Some(10)), slot(3, None)];
        assert_eq!(conn_ids(&two, &entries, &live, None), [None, None, None]);
        assert_eq!(conn_entry_of(Some(0), &entries), None);
        assert_eq!(steam_instance(SteamId(odd)), 0x14881);
        assert_eq!(steam_instance(a), 1);
        assert!(standard_id(a.0) && !standard_id(odd));
    }

    #[test]
    fn utf16_stops_at_nul() {
        let mut b: Vec<u8> = "Solaire"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        b.extend([0, 0, b'x', 0]);
        assert_eq!(utf16_until_nul(&b), "Solaire");
        assert_eq!(utf16_until_nul(&[]), "");
    }

    #[test]
    fn steam_ids_parse_from_the_games_hex_text() {
        // 76561197960287930 = 0x01100001000056BA
        assert_eq!(
            parse_steam_hex("01100001000056ba"),
            Some(SteamId(76561197960287930))
        );
        assert_eq!(
            parse_steam_hex(" 01100001000056BA "),
            Some(SteamId(76561197960287930))
        );
        // Not an individual public-universe account, garbage, too long, empty.
        assert_eq!(parse_steam_hex("01700001000056ba"), None);
        assert_eq!(parse_steam_hex("zz"), None);
        assert_eq!(parse_steam_hex("001100001000056ba"), None);
        assert_eq!(parse_steam_hex(""), None);
    }

    #[test]
    fn bases_resolve_through_the_rip_relative_operand() {
        // Fake module: WorldChrMan's pattern at 0x10 with disp32 =
        // 0x04000100 (bytes 00 01 00 04; the pattern pins the top byte), so
        // the global lies past 64 MiB: the image must reach it.
        let code = [
            0x48, 0x8B, 0x1D, 0x00, 0x01, 0x00, 0x04, 0x48, 0x8B, 0xF9, 0x48, 0x85, 0xDB, 0x00,
            0x00, 0x8B, 0x11, 0x85, 0xD2, 0x00, 0x00, 0x8D,
        ];
        let mut small = vec![0u8; 0x200];
        small[0x10..0x10 + code.len()].copy_from_slice(&code);
        assert!(
            resolve(&small, &l::WORLD_CHR_MAN)
                .unwrap_err()
                .contains("none a RIP-relative load")
        );
        let target = 0x10 + 7 + 0x0400_0100;
        // Room for GameMan's global below too.
        let mut img = vec![0u8; 0x0400_1000];
        img[0x10..0x10 + code.len()].copy_from_slice(&code);
        assert_eq!(resolve(&img, &l::WORLD_CHR_MAN), Ok(target));
        assert!(
            resolve(&img, &l::GAME_MAN)
                .unwrap_err()
                .contains("not found")
        );
        // GameMan's pattern has a wildcard ModRM: `mov rcx,[rsp+..]` (4C,
        // SIB) at 0x100 is not a load of a global, `mov rcx,[rip+..]` (0D)
        // at 0x200 is.
        let gm = |modrm: u8, disp: u8| {
            [
                0x48, 0x8B, modrm, 0x10, 0x00, disp, 0x04, 0x89, 0x48, 0x28, 0xC3,
            ]
        };
        img[0x100..0x10B].copy_from_slice(&gm(0x4C, 0x00));
        assert!(
            resolve(&img, &l::GAME_MAN)
                .unwrap_err()
                .contains("1 time(s)")
        );
        img[0x200..0x20B].copy_from_slice(&gm(0x0D, 0x00));
        assert_eq!(resolve(&img, &l::GAME_MAN), Ok(0x200 + 7 + 0x0400_0010));
    }

    /// A PlayerGameData block with a name, Steam ID text and soul level.
    fn pgd_block(name: &str, sid: &str, sl: u32) -> Vec<u8> {
        let mut b = vec![0u8; pgd::BLOCK_LEN];
        let at = |off: u64| (off - pgd::BLOCK_START) as usize;
        let mut put = |off: u64, v: &[u8]| b[at(off)..at(off) + v.len()].copy_from_slice(v);
        let wide = |t: &str| -> Vec<u8> { t.encode_utf16().flat_map(u16::to_le_bytes).collect() };
        put(pgd::NAME, &wide(name));
        put(pgd::STEAM_ID_HEX, &wide(sid));
        put(pgd::SOUL_LEVEL, &sl.to_le_bytes());
        put(pgd::HP, &(1234u32).to_le_bytes());
        put(pgd::MAX_HP, &(1500u32).to_le_bytes());
        put(pgd::VIGOR, &(27u32).to_le_bytes());
        put(pgd::LUCK, &(7u32).to_le_bytes());
        put(pgd::REINFORCE_LV, &[10]);
        put(pgd::COVENANT, &[9]);
        put(pgd::GENDER, &[1]);
        put(pgd::LEFT_HAND[2], &FIST.to_le_bytes());
        put(pgd::RINGS[3], &(20410u32).to_le_bytes());
        put(pgd::COVENANT_ITEM, &NO_ITEM.to_le_bytes());
        put(pgd::NAT_TYPE, &(2u32).to_le_bytes());
        b
    }

    #[test]
    fn player_data_decodes_from_one_block() {
        let b = pgd_block("Solaire", "01100001000056ba", 120);
        let d = decode_player_data(&b).unwrap();
        assert_eq!(d.name, "Solaire");
        assert_eq!(d.steam_id, Some(SteamId(0x0110_0001_0000_56ba)));
        assert_eq!(d.steam_id_text, "01100001000056ba");
        assert_eq!((d.soul_level, d.hp, d.max_hp), (120, 1234, 1500));
        assert_eq!((d.attributes.vigor, d.attributes.luck), (27, 7));
        assert_eq!(
            (d.reinforce_lv, d.covenant, d.gender, d.nat_type),
            (10, 9, 1, 2)
        );
        assert_eq!(d.equipment.left_hand, [0, 0, FIST]);
        assert_eq!(d.equipment.rings, [0, 0, 0, 20410]);
        assert_eq!(d.equipment.covenant_item, NO_ITEM);
        // The block spans the lowest to the highest field.
        assert_eq!(pgd::BLOCK_START, pgd::HP);
        assert_eq!(pgd::BLOCK_LEN, 0x7F8);
        // A free slot (empty name) and a short buffer give nothing.
        assert_eq!(
            decode_player_data(&pgd_block("", "01100001000056ba", 120)),
            None
        );
        assert_eq!(decode_player_data(&b[..b.len() - 1]), None);
    }

    #[test]
    fn only_a_loaded_character_counts_as_a_session_player() {
        let ok = |name: &str, sid: &str, sl: u32| {
            decode_player_data(&pgd_block(name, sid, sl))
                .as_ref()
                .is_some_and(plausible_session_player)
        };
        assert!(ok("Solaire", "01100001000056ba", 1));
        assert!(ok("Solaire", "01100001000056BA", 802));
        // Soul level out of range: a slot read mid-load.
        assert!(!ok("Solaire", "01100001000056ba", 0));
        assert!(!ok("Solaire", "01100001000056ba", 803));
        // The Steam ID text: short, not hex, not an individual account.
        assert!(!ok("Solaire", "56ba", 120));
        assert!(!ok("Solaire", " 1100001000056ba", 120));
        assert!(!ok("Solaire", "0110000100005zba", 120));
        assert!(!ok("Solaire", "01700001000056ba", 120));
    }

    #[test]
    fn a_slot_whose_id_does_not_read_is_kept_after_two_same_reads() {
        let d = |name: &str, sid: &str, sl: u32| decode_player_data(&pgd_block(name, sid, sl));
        // A loaded character: at once, nothing remembered.
        let ok = d("Solaire", "01100001000056ba", 120).unwrap();
        assert_eq!(keep_slot(0x1000, &ok, None), (true, None));
        // Another universe or type, or text that is no hex: not at the
        // first read, kept at a second read of the same data there.
        // A blank ID text is kept the same way.
        for sid in [
            "01700001000056ba",
            "0110000100005zba",
            "ffffffffffffffff",
            "",
        ] {
            let odd = d("Solaire", sid, 120).unwrap();
            assert!(plausible_unreadable_id(&odd), "{sid}");
            let (keep, seen) = keep_slot(0x1000, &odd, None);
            assert!(!keep);
            assert_eq!(seen, Some((0x1000, odd.clone())));
            assert!(keep_slot(0x1000, &odd, seen.as_ref()).0);
            // Other data, or the same data at another address: not yet.
            let mut moved = odd.clone();
            moved.hp += 1;
            assert!(!keep_slot(0x1000, &moved, seen.as_ref()).0);
            assert!(!keep_slot(0x2000, &odd, seen.as_ref()).0);
        }
        // What a slot read mid-load looks like: never, however steady.
        for (name, sid, sl) in [
            ("Solaire", "56ba", 120),
            ("Solaire", " 1100001000056ba", 120),
            ("Solaire", "0110000100005zba", 0),
            ("Solaire", "0110000100005zba", 803),
            ("Sol\u{1}aire", "0110000100005zba", 120),
            ("Sol\u{fffd}", "0110000100005zba", 120),
            ("Solaire", "", 0),
            ("Sol\u{1}aire", "", 120),
        ] {
            let odd = d(name, sid, sl).unwrap();
            assert!(!plausible_unreadable_id(&odd), "{name} {sid} {sl}");
            let prev = (0x1000, odd.clone());
            assert_eq!(keep_slot(0x1000, &odd, Some(&prev)), (false, None));
        }
    }

    #[test]
    fn slot_pointers_decode_from_one_read() {
        let mut b = [0u8; SLOT_ARRAY_LEN];
        let stride = l::SESSION_SLOT_STRIDE as usize;
        for k in 0..l::SESSION_SLOTS as usize {
            b[k * stride..k * stride + 8].copy_from_slice(&(0x1000 * (k as u64 + 1)).to_le_bytes());
        }
        // Slot 3 empty.
        b[2 * stride..2 * stride + 8].fill(0);
        assert_eq!(
            decode_slot_pointers(&b),
            [0x1000, 0x2000, 0, 0x4000, 0x5000]
        );
        assert_eq!(SLOT_ARRAY_LEN, 4 * 0x38 + 8);
    }

    #[test]
    fn codes_get_names_and_unknown_values_stay_visible() {
        assert_eq!(covenant_name(0), "none");
        assert_eq!(covenant_name(9), "Blue Sentinels");
        assert_eq!(covenant_name(42), "?42");
        assert_eq!(character_type_name(2), "dark spirit");
        assert_eq!(team_name(16), "dark spirit");
        assert_eq!(invade_type_name(2), "invasion");
        assert_eq!(nat_text(1), "1");
        // The float 1.0 read from the old offset.
        assert_eq!(nat_text(0x3F80_0000), "?0x3f800000");
    }

    #[test]
    fn items_and_weapons_decode_without_names() {
        // The same content as the shipped header-only `ds3_items.tsv`: the
        // output is the raw form, as before names existed.
        let empty = Table::parse("# kind\tid\tname\n");
        assert_eq!(empty.len(), 0);
        assert_eq!(item_text(NO_ITEM), "none");
        assert_eq!(item_text(20410), "20410");
        assert_eq!(named_with(&empty, Kind::Ring, 20410), "20410");
        assert_eq!(named_with(&empty, Kind::Armor, NO_ITEM), "none");
        let w = |v| weapon_text_with(&empty, v);
        assert_eq!(w(FIST), "fist");
        assert_eq!(w(NO_ITEM), "none");
        assert_eq!(w(2_140_005), "2140000 +5");
        assert_eq!(w(21_300_005), "21300000 +5");
        assert_eq!(w(2_140_610), "2140000 Fire +10");
        // Not the weapon pattern (units above 10): left as the raw ID.
        assert_eq!(w(2_140_055), "2140055");
    }

    #[test]
    fn items_and_weapons_show_names_when_known() {
        let t = Table::parse(
            "weapon\t2140000\tTest Blade\nweapon\t110000\tBare Hands\n\
             ring\t20410\tTest Band\narmor\t21000000\tTest Helm\n",
        );
        assert_eq!(named_with(&t, Kind::Ring, 20410), "Test Band");
        assert_eq!(named_with(&t, Kind::Ring, 0x2000_0000 | 20410), "Test Band");
        assert_eq!(named_with(&t, Kind::Armor, 21_000_000), "Test Helm");
        // Unknown ID of a known kind: the raw ID.
        assert_eq!(named_with(&t, Kind::Armor, 21_000_100), "21000100");
        let w = |v| weapon_text_with(&t, v);
        assert_eq!(w(2_140_005), "Test Blade+5");
        assert_eq!(w(2_140_610), "Fire Test Blade+10");
        assert_eq!(w(FIST), "Bare Hands");
        assert_eq!(w(NO_ITEM), "none");
        assert_eq!(w(2_140_055), "2140055");
        assert_eq!(w(3_000_005), "3000000 +5");
    }

    #[test]
    fn session_roles_decode() {
        use SessionRole as R;
        let all: Vec<R> = (0..=9).map(R::from_byte).collect();
        assert_eq!(
            all,
            vec![
                R::None,
                R::Creating,
                R::Failed(2),
                R::Host,
                R::Joining,
                R::Failed(5),
                R::Client,
                R::Leaving,
                R::Failed(8),
                R::Unknown(9),
            ]
        );
        assert_eq!(R::Host.label(), "host");
        assert_eq!(R::Failed(5).label(), "failed (join)");
        assert_eq!(R::Unknown(200).label(), "?200");
    }

    #[test]
    fn join_methods_decode_with_out_of_range_as_none() {
        use JoinMethod as J;
        let all: Vec<J> = (0..=21).map(|i| J::from_raw(-i)).collect();
        assert_eq!(
            all,
            vec![
                J::None,
                J::WhiteSign,
                J::RedSign,
                J::RedEyeOrb,
                J::WhiteSign,
                J::None,
                J::Covenant,
                J::Covenant,
                J::None,
                J::Covenant,
                J::Covenant,
                J::None,
                J::Arena,
                J::None,
                J::WhiteSign,
                J::RedSign,
                J::RedSign,
                J::RedEyeOrb,
                J::RedEyeOrb,
                J::None,
                J::None,
                J::Covenant,
            ]
        );
        for v in [1, 7, -22, i32::MIN, i32::MAX] {
            assert_eq!(J::from_raw(v), J::None, "{v}");
        }
        assert_eq!(J::RedEyeOrb.label(), "red eye orb");
    }

    #[test]
    fn the_join_method_is_kept_while_in_another_world() {
        use JoinMethod as J;
        use SessionRole as R;
        let orb = Some(J::RedEyeOrb);
        let none = Some(J::None);
        // Seen while joining, then the game resets it: kept as client.
        assert_eq!(keep_join_method(None, orb, Some(R::Joining)), orb);
        assert_eq!(keep_join_method(orb, none, Some(R::Client)), orb);
        assert_eq!(keep_join_method(orb, None, Some(R::Leaving)), orb);
        // Back home or hosting: dropped.
        assert_eq!(keep_join_method(orb, none, Some(R::None)), none);
        assert_eq!(keep_join_method(orb, none, Some(R::Host)), none);
        assert_eq!(keep_join_method(orb, None, None), None);
        // A new value replaces the kept one; nothing kept stays nothing.
        assert_eq!(
            keep_join_method(orb, Some(J::Covenant), Some(R::Joining)),
            Some(J::Covenant)
        );
        assert_eq!(keep_join_method(none, none, Some(R::Client)), none);
    }

    /// A fake effect list: node address → (effect ID, next node).
    fn walk(nodes: &[(u64, i32, u64)], head: u64) -> Option<bool> {
        let map: std::collections::HashMap<u64, (i32, u64)> =
            nodes.iter().map(|&(a, id, n)| (a, (id, n))).collect();
        list_has_effect(head, 9200, |a| map.get(&a).copied())
    }

    #[test]
    fn effect_lists_are_walked_to_their_end() {
        let list = [(0x100, 10, 0x200), (0x200, 9200, 0x300), (0x300, 11, 0)];
        assert_eq!(walk(&list, 0x100), Some(true));
        // Starting past the effect: ends at the null next, not found.
        assert_eq!(walk(&list, 0x300), Some(false));
        // A null head is an empty list.
        assert_eq!(walk(&list, 0), Some(false));
        // An unreadable node: unknown, not "not searching".
        assert_eq!(walk(&[(0x100, 10, 0x999)], 0x100), None);
    }

    #[test]
    fn effect_list_walks_are_bounded() {
        // A cycle without the effect.
        let cycle = [(0x100, 1, 0x200), (0x200, 2, 0x100)];
        assert_eq!(walk(&cycle, 0x100), None);
        // A list longer than the cap, the effect past it.
        let n = sp_effect::MAX_NODES as u64;
        let long: Vec<(u64, i32, u64)> = (1..=n + 1)
            .map(|i| (i, if i == n + 1 { 9200 } else { 0 }, i + 1))
            .collect();
        assert_eq!(walk(&long, 1), None);
        // The effect as the last node within the cap is found.
        assert_eq!(walk(&long, 2), Some(true));
    }

    /// A block-list object at `obj` with its list at `obj + 0x40`.
    fn block_object(obj: u64, count: u64, capacity: u32, timer: f32, period: f32) -> Vec<u8> {
        let begin = obj + 0x40;
        let mut b = vec![0u8; bl::HEADER];
        let put = |b: &mut Vec<u8>, o: usize, v: &[u8]| b[o..o + v.len()].copy_from_slice(v);
        put(&mut b, 0x00, &0x7ff6_1234_5678u64.to_le_bytes());
        put(&mut b, 0x08, &begin.to_le_bytes());
        put(&mut b, 0x10, &(begin + 16 * count).to_le_bytes());
        put(&mut b, 0x18, &(begin + 16_000).to_le_bytes());
        put(&mut b, 0x20, &0x7ff6_1111_0000u64.to_le_bytes());
        put(&mut b, 0x28, &capacity.to_le_bytes());
        put(&mut b, 0x2c, &timer.to_le_bytes());
        put(&mut b, 0x30, &period.to_le_bytes());
        b
    }

    const OBJ: u64 = 0x2_0003_b6a0;

    #[test]
    fn block_list_headers_decode_and_validate() {
        let b = block_object(OBJ, 12, 1000, 12.5, 300.0);
        let h = decode_block_list(&b, OBJ).unwrap();
        assert_eq!(h.begin, OBJ + 0x40);
        assert_eq!(h.entries(), Some(12));
        assert_eq!(h.cap_entries(), Some(1000));
        assert_eq!(h.capacity, 1000);
        assert_eq!(h.timer, 12.5);
        assert_eq!(h.period, 300.0);
        // An empty list and a full one are valid.
        assert!(decode_block_list(&block_object(OBJ, 0, 1000, 0.0, 300.0), OBJ).is_some());
        assert!(decode_block_list(&block_object(OBJ, 1000, 1000, 300.0, 300.0), OBJ).is_some());
        // Too short.
        assert!(decode_block_list(&b[..bl::HEADER - 1], OBJ).is_none());
        assert!(BlockHeader::from_bytes(&b[..bl::HEADER - 1]).is_none());
    }

    #[test]
    fn block_list_headers_that_do_not_fit_are_refused() {
        let bad = |b: Vec<u8>| assert!(decode_block_list(&b, OBJ).is_none());
        // Wrong capacity, wrong period, timer out of range or not a number.
        bad(block_object(OBJ, 3, 999, 10.0, 300.0));
        bad(block_object(OBJ, 3, 1000, 10.0, 600.0));
        bad(block_object(OBJ, 3, 1000, -1.0, 300.0));
        bad(block_object(OBJ, 3, 1000, 400.0, 300.0));
        bad(block_object(OBJ, 3, 1000, f32::NAN, 300.0));
        // More entries than the capacity (end past the capacity end).
        bad(block_object(OBJ, 1001, 1000, 10.0, 300.0));
        let set = |b: &mut Vec<u8>, o: usize, v: u64| b[o..o + 8].copy_from_slice(&v.to_le_bytes());
        let ok = block_object(OBJ, 3, 1000, 10.0, 300.0);
        let begin = OBJ + 0x40;
        // A partial entry.
        let mut b = ok.clone();
        set(&mut b, 0x10, begin + 16 * 3 + 5);
        bad(b);
        // End before begin.
        let mut b = ok.clone();
        set(&mut b, 0x10, begin - 16);
        bad(b);
        // Capacity end not 16000 bytes on.
        let mut b = ok.clone();
        set(&mut b, 0x18, begin + 16_016);
        bad(b);
        // Null begin (end and capacity end moved with it).
        let mut b = ok.clone();
        set(&mut b, 0x08, 0);
        set(&mut b, 0x10, 48);
        set(&mut b, 0x18, 16_000);
        bad(b);
        // The list overlapping the object's own fields.
        let mut b = ok.clone();
        set(&mut b, 0x08, OBJ + 0x10);
        set(&mut b, 0x10, OBJ + 0x10 + 48);
        set(&mut b, 0x18, OBJ + 0x10 + 16_000);
        bad(b);
        assert!(decode_block_list(&ok, OBJ).is_some());
    }

    #[test]
    fn block_ids_parse_only_when_every_entry_is_valid() {
        assert_eq!(
            parse_block_ids(b"01100001000056ba0110000112345678"),
            Some(vec![
                SteamId(0x0110_0001_0000_56ba),
                SteamId(0x0110_0001_1234_5678)
            ])
        );
        // An empty list.
        assert_eq!(parse_block_ids(b""), Some(Vec::new()));
        // Bad prefix, upper case, a non-hex character, a partial entry.
        assert_eq!(parse_block_ids(b"01100002000056ba"), None);
        assert_eq!(parse_block_ids(b"01100001000056BA"), None);
        assert_eq!(parse_block_ids(b"01100001000056bg"), None);
        assert_eq!(parse_block_ids(b"01100001000056ba01100001"), None);
        // One good and one half-written entry: the whole list is refused.
        assert_eq!(
            parse_block_ids(&[&b"01100001000056ba"[..], &[0u8; 16]].concat()),
            None
        );
        assert_eq!(
            parse_block_ids(b"01100001000056ba01100001\0\0\0\0\0\0\0\0"),
            None
        );
        // More than the capacity.
        assert_eq!(parse_block_ids(&b"01100001000056ba".repeat(1001)), None);
        assert_eq!(
            parse_block_ids(&b"01100001000056ba".repeat(1000)).map(|v| v.len()),
            Some(1000)
        );
    }

    #[test]
    fn the_list_bytes_are_read_again_only_after_a_refresh_or_a_move() {
        let h = decode_block_list(&block_object(OBJ, 3, 1000, 20.0, 300.0), OBJ).unwrap();
        let cache = BlockCache {
            via: 0,
            obj: OBJ,
            begin: h.begin,
            end: h.end,
            timer: 19.0,
            ids: Arc::from([]),
            read_at: Instant::now(),
        };
        let s = Duration::from_secs;
        // The timer counted up: the list read before still holds.
        assert!(cache.covers(0, OBJ, &h, s(1)));
        // Too old, another candidate or object.
        assert!(!cache.covers(0, OBJ, &h, BLOCK_TEXT_MAX_AGE));
        assert!(!cache.covers(1, OBJ, &h, s(1)));
        assert!(!cache.covers(0, OBJ + 0x10, &h, s(1)));
        // The timer went down: a refresh rebuilt the list.
        let refreshed = decode_block_list(&block_object(OBJ, 3, 1000, 0.5, 300.0), OBJ).unwrap();
        assert!(!cache.covers(0, OBJ, &refreshed, s(1)));
        // End moved: an entry more.
        let longer = decode_block_list(&block_object(OBJ, 4, 1000, 25.0, 300.0), OBJ).unwrap();
        assert!(!cache.covers(0, OBJ, &longer, s(1)));
    }

    #[test]
    fn refresh_time_counts_down_from_the_period() {
        let list = |timer_s| GameBlockList {
            ids: Vec::new(),
            timer_s,
            period_s: 300.0,
            via: "test",
        };
        assert_eq!(list(51.0).refresh_in_s(), 249.0);
        assert_eq!(list(302.0).refresh_in_s(), 0.0);
    }

    /// The base a candidate starts from, if it starts from one.
    fn candidate_base(c: &bl::Candidate) -> Option<&'static str> {
        match c.start {
            bl::Start::Base(b) => Some(b.name),
            bl::Start::Module(_) => None,
        }
    }

    #[test]
    fn block_list_candidates_start_with_the_owner_then_the_session_manager() {
        let c = &bl::CANDIDATES;
        assert_eq!(
            candidate_base(&c[0]),
            Some(l::FRPG_SESSION_MANAGER_IMP.name)
        );
        assert_eq!(c[0].offsets, [0x108]);
        assert_eq!(candidate_base(&c[1]), Some(l::SPRJ_SESSION_MANAGER.name));
        assert_eq!(c[1].offsets, [0x10, 0x108]);
        // Each `via` names its start and offsets.
        for c in c.iter() {
            if let Some(name) = candidate_base(c) {
                assert!(c.via.starts_with(name), "{}", c.via);
            }
            let offsets: String = c.offsets.iter().map(|o| format!(" +{o:#x}")).collect();
            assert!(c.via.ends_with(&offsets), "{}", c.via);
        }
    }

    #[test]
    fn every_base_is_a_block_list_candidate_before_the_fixed_chains() {
        let n = bl::CANDIDATES
            .iter()
            .position(|c| candidate_base(c).is_none())
            .unwrap();
        for b in l::BASES {
            assert!(
                bl::CANDIDATES[..n]
                    .iter()
                    .any(|c| candidate_base(c) == Some(b.name) && c.offsets == [0x108]),
                "{}",
                b.name
            );
        }
        for c in &bl::CANDIDATES[n..] {
            assert!(candidate_base(c).is_none(), "{}", c.via);
        }
    }

    #[test]
    fn the_block_list_owner_resolves_from_its_load() {
        // `mov rax,[rip+0x40]` at 0x20, then the rest of the pattern (the
        // short jump's offset is a wildcard).
        let mut img = vec![0u8; 0x100];
        let code = [
            0x48, 0x8B, 0x05, 0x40, 0x00, 0x00, 0x00, 0x45, 0x32, 0xF6, 0x44, 0x0F, 0xB6, 0xB8,
            0x18, 0x01, 0x00, 0x00, 0x45, 0x84, 0xFF, 0x74, 0x3F, 0x40, 0x0F, 0xB6, 0xF7,
        ];
        img[0x20..0x20 + code.len()].copy_from_slice(&code);
        assert_eq!(
            resolve(&img, &l::FRPG_SESSION_MANAGER_IMP),
            Ok(0x20 + 7 + 0x40)
        );
        // One byte of the field offset (+0x118) changed: no match.
        img[0x20 + 14] = 0x20;
        assert!(resolve(&img, &l::FRPG_SESSION_MANAGER_IMP).is_err());
    }

    #[test]
    fn every_layout_pattern_parses() {
        for b in l::BASES {
            assert!(aob::parse(b.aob).is_ok(), "{}", b.name);
        }
    }

    /// The manager static in the synthetic images below.
    #[cfg(feature = "actions")]
    const MANAGER: usize = 0x800;

    /// rel32/disp32 from the end of an instruction at `end` to `target`.
    #[cfg(feature = "actions")]
    fn rel(end: usize, target: usize) -> [u8; 4] {
        ((target as i64 - end as i64) as i32).to_le_bytes()
    }

    /// Writes a leave call site at `at`: `mov rcx,[rip+..]` loading
    /// `loads`, `call` to `func`, and the rest of the pattern.
    #[cfg(feature = "actions")]
    fn put_call_site(image: &mut [u8], at: usize, loads: usize, func: usize) {
        let mut code = vec![0x48, 0x8B, 0x0D];
        code.extend(rel(at + 7, loads));
        code.push(0xE8);
        code.extend(rel(at + 12, func));
        code.extend([0x84, 0xC0, 0x74, 0x10, 0x48, 0x8B, 0x05, 1, 2, 3, 4]);
        code.extend([0x48, 0x8D, 0x54, 0x24, 0x30, 0x48, 0x8B, 0x48, 0x10]);
        image[at..at + code.len()].copy_from_slice(&code);
    }

    /// The leave function in `img`, its call sites found as attach does.
    #[cfg(feature = "actions")]
    fn leave_of(img: &[u8]) -> Result<(usize, usize), String> {
        let sites = find_patterns(img, &[l::leave::CALL_SITE]).remove(0)?;
        resolve_leave(img, MANAGER, &sites)
    }

    /// Writes the leave function's prologue at `at`.
    #[cfg(feature = "actions")]
    fn put_prologue(image: &mut [u8], at: usize) {
        let p: Vec<u8> = aob::parse(l::leave::PROLOGUE)
            .unwrap()
            .into_iter()
            .map(|b| b.unwrap())
            .collect();
        image[at..at + p.len()].copy_from_slice(&p);
    }

    #[cfg(feature = "actions")]
    #[test]
    fn the_leave_function_is_the_first_call_sites_target() {
        let mut img = vec![0u8; 0x1000];
        put_call_site(&mut img, 0x100, MANAGER, 0x400);
        put_call_site(&mut img, 0x200, MANAGER, 0x500);
        put_prologue(&mut img, 0x400);
        put_prologue(&mut img, 0x500);
        assert_eq!(leave_of(&img), Ok((0x400, 2)));
        // One site is enough.
        img[0x200] = 0;
        assert_eq!(leave_of(&img), Ok((0x400, 1)));
    }

    #[cfg(feature = "actions")]
    #[test]
    fn the_leave_function_is_refused_on_any_failed_check() {
        let err = |img: &[u8]| leave_of(img).unwrap_err();
        let mut img = vec![0u8; 0x1000];
        assert!(err(&img).contains("not found"));
        // A second site loading another static: refused, even though the
        // first one is right.
        put_prologue(&mut img, 0x400);
        put_call_site(&mut img, 0x100, MANAGER, 0x400);
        put_call_site(&mut img, 0x200, MANAGER + 8, 0x400);
        assert!(err(&img).contains("another static"));
        // Target outside the image.
        put_call_site(&mut img, 0x200, MANAGER, 0x400);
        put_call_site(&mut img, 0x100, MANAGER, 0x2000);
        assert!(err(&img).contains("outside the module"));
        // Target inside, but not the prologue (one byte off).
        put_call_site(&mut img, 0x100, MANAGER, 0x401);
        assert!(err(&img).contains("prologue"));
        // The prologue too close to the end to fit.
        put_call_site(&mut img, 0x100, MANAGER, 0xFF8);
        assert!(err(&img).contains("prologue"));
    }

    #[cfg(feature = "actions")]
    #[test]
    fn the_leave_prologue_reads_the_session_state() {
        // `mov eax,[rcx+disp32]` at +10: the state offset the reader uses.
        let p = aob::parse(l::leave::PROLOGUE).unwrap();
        let disp: Vec<u8> = p[12..16].iter().map(|b| b.unwrap()).collect();
        assert_eq!(disp, (l::SESSION_STATE as u32).to_le_bytes());
        assert!(aob::parse(l::leave::CALL_SITE).is_ok());
    }
}
