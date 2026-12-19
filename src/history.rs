//! Player history and the local block list, kept across runs in one local
//! database (`runs/players.sqlite` by default).
//!
//! # What it keeps
//!
//! - `player`: per Steam ID, first and last seen, and how many Steam
//!   sessions the monitor has seen with them ("times met").
//! - `seen`: every value seen for a player, with first/last time and a
//!   count, by kind: `steam_name`, `char_name`, `place` (country and
//!   region), `ip_hash` (a salted hash of the player's address, never the
//!   address), `lender` (the account the player's copy of the game is lent
//!   from, Steam Family Sharing), `id_altered` (the player's game reported
//!   another ID than their account; the kind of that ID, never the ID; once
//!   per session), `id_reported` (the ID it reported) and `invalid_stats`
//!   (the stat check found attributes that can't be real: the levels and
//!   the attributes; once per session).
//! - `block`: the local block list. A player on it is treated exactly like
//!   a player blocked on Steam (firewall enforcement, `B` flag), without
//!   blocking them on Steam. Managed with `ds3sm-cli block`.
//! - `ip_block`: blocked address hashes (`ds3sm-cli block ip`): any player whose
//!   own address hashes to one is blocked too.
//! - `note` and `tag`: the user's own note and short tags per player.
//! - `link`: accounts of one person, in groups (`ds3sm-cli player link`, or
//!   automatically through a shared lender); a block on one account covers
//!   the group. `link_dismissed`: suggested pairs the user rejected.
//! - `blocked_me`: players marked as "probably blocked you"
//!   (`blockedme.rs`), only when `blocked_me_keep` is on in `ds3sm.toml`
//!   (off by default: then nothing is written). A cleared mark is deleted.
//! - `temp_block`: temporary Steam blocks (`tempblock.rs`, `ds3sm-cli block
//!   temp`): state, the time it was reached, when the block was first seen
//!   on Steam, and the user's reason. A finished one is deleted.
//!
//! The monitor writes one row per new session and one per new value, never
//! per poll, so the file stays small. Nothing here is ever exported.
//!
//! # Schema versions
//!
//! `PRAGMA user_version` holds the schema version. Version 0 is the first
//! layout (`player`, `seen`, `block`); version 1 added `note`, `tag`,
//! `link`, `link_dismissed` and `ip_block`; version 2 added `blocked_me`;
//! version 3 added `temp_block`.
//! [`migrate`] brings an older file up to [`SCHEMA_VERSION`] in place,
//! inside one transaction.
//!
//! # Per-poll cost
//!
//! The monitor asks [`History::block_reason`] and [`History::ip_blocked`]
//! for every live player every poll. Both read in-memory caches only (the
//! block list, the members of link groups with a blocked member, the
//! blocked address hashes). [`History::refresh`] reloads them, at most every
//! 2 s, and only when another process (`ds3sm-cli block`, `ds3sm-cli player`)
//! changed the file (`PRAGMA data_version`).

use crate::model::SteamId;
use crate::tempblock::{Change, Tracker};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

/// Kinds of value kept in `seen`.
pub const STEAM_NAME: &str = "steam_name";
pub const CHAR_NAME: &str = "char_name";
/// The player's game reported another Steam ID than the account the game's
/// connection list names for their slot, keyed by that account: the value
/// is the kind of the reported ID (`standard`, `nonstandard` or
/// `unreadable`), never the ID; written once per session, so the count is
/// the sessions it was seen in.
pub const ID_ALTERED: &str = "id_altered";
/// The Steam ID the player's game reported in that case, in decimal, keyed
/// by their real account; written once per session and ID. It may be some
/// other person's real account: shown as what the game reported, never as
/// who the player is.
pub const ID_REPORTED: &str = "id_reported";
/// The player's character had attributes the game's rules don't allow
/// (`statcheck::mark`): the level shown, the level by the attributes and
/// the attributes. Written once per session, so the count is the sessions
/// it was seen in. An automatic mark, apart from the user's tags.
pub const INVALID_STATS: &str = "invalid_stats";
pub const PLACE: &str = "place";
/// A salted hash of the player's address (`netclass::ExitIndex::
/// ip_hash`, the shared-exit index's salt), as lowercase hex. Never the
/// address itself.
pub const IP_HASH: &str = "ip_hash";
/// The Steam account the player's copy of the game is lent from (Steam
/// Family Sharing), as a SteamID64 in text. Written by
/// [`History::note_lender`].
pub const LENDER: &str = "lender";

/// The schema this build writes (see the module docs).
pub const SCHEMA_VERSION: i64 = 3;

/// Tags offered before any are used (`known_tags`).
pub const SUGGESTED_TAGS: [&str; 6] = [
    "cheater",
    "laggy",
    "friend",
    "good connection",
    "toxic",
    "avoid",
];
/// Longest tag, in characters.
pub const TAG_MAX: usize = 24;
/// Longest note, in characters.
pub const NOTE_MAX: usize = 500;
/// A value (address hash or Steam name) carried by more players than this
/// is not evidence of one person: a VPN exit, a datacenter, a shared
/// carrier address, or a common name. `suggest` skips it.
pub const SUGGEST_MAX_CARRIERS: i64 = 3;
/// A Steam name shorter than this is too common to suggest a link.
pub const SUGGEST_MIN_NAME: i64 = 4;
/// An address hash carried by this many players is a shared exit: blocking
/// it needs `--force`.
pub const SHARED_HASH_PLAYERS: usize = 2;

/// A `place` value labelled as a VPN, datacenter or satellite network
/// (`geo::NetKind::label` after the place), as an SQL condition on `p.value`.
/// Those addresses are an exit many players share, not a home.
const PLACE_IS_EXIT: &str =
    "(p.value LIKE '% vpn' OR p.value LIKE '% dc/vpn' OR p.value LIKE '% sat')";

/// What was known about a player before the current session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prior {
    /// Sessions seen before this one (0: never met, but noted or tagged).
    pub times_met: i64,
    pub last_seen_ns: i128,
    /// Other Steam names and character names, most recent first.
    pub steam_names: Vec<String>,
    pub char_names: Vec<String>,
    /// Sessions in which the player's game reported another ID
    /// ([`ID_ALTERED`]), and the last time; `None` if never.
    pub id_altered: Option<(i64, i128)>,
    /// The user's note, if any.
    pub note: Option<String>,
    /// The user's tags, oldest first.
    pub tags: Vec<String>,
}

/// One `seen` row: (kind, value, first seen ns, last seen ns, count).
pub type SeenRow = (String, String, i128, i128, i64);

/// One entry of the local block list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub steam_id: SteamId,
    pub note: String,
    pub added_ns: i128,
}

/// One blocked address hash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IpBlock {
    pub hash: [u8; 16],
    pub note: String,
    pub added_ns: i128,
}

/// Why ds3sm blocks a player (a Steam block is the monitor's own check).
/// Checked in this order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlockReason {
    /// On the local block list, with its note (may be empty).
    Local { note: String },
    /// The player's link to the group came from a shared lender, and `via`,
    /// another member, is blocked.
    Lender { via: SteamId },
    /// Linked (one person) to `via`, a blocked account.
    Group { via: SteamId },
    /// Plays from a blocked address hash. The monitor decides this one: it
    /// knows the live addresses ([`History::ip_blocked`]).
    Ip,
}

/// How an account joined its link group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkSource {
    /// Both accounts play on a copy lent by the same account.
    Lender,
    /// The user linked them (`ds3sm-cli player link`).
    Confirmed,
}

impl LinkSource {
    pub fn as_str(self) -> &'static str {
        match self {
            LinkSource::Lender => "lender",
            LinkSource::Confirmed => "confirmed",
        }
    }
}

/// Why two accounts may be one person.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkEvidence {
    /// The same address hash (lowercase hex).
    SameAddress(String),
    /// The exact same Steam name.
    SameSteamName(String),
}

/// A pair `suggest` offers to link, with every piece of evidence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Suggestion {
    /// `a < b`.
    pub a: SteamId,
    pub b: SteamId,
    pub evidence: Vec<LinkEvidence>,
}

/// One player as a list of everyone shows them (the window's Players
/// page).
#[cfg(feature = "gui")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Known {
    pub steam_id: SteamId,
    /// The Steam name seen last.
    pub steam_name: Option<String>,
    /// The character name seen last.
    pub char_name: Option<String>,
    /// Sessions met in (0: never met, but noted or tagged), and the last.
    pub times_met: i64,
    pub last_seen_ns: i128,
    pub note: Option<String>,
    /// The user's tags, oldest first.
    pub tags: Vec<String>,
    /// In a link group.
    pub linked: bool,
    /// The other accounts of its link group, sorted (empty: not linked).
    pub linked_to: Vec<SteamId>,
    /// Sessions in which the stat check found their attributes invalid
    /// ([`INVALID_STATS`]), and the last time; `None` if never.
    pub invalid_stats: Option<(i64, i128)>,
}

pub struct History {
    conn: Connection,
    /// The block list, cached; reloaded by [`History::reload_blocks`] so a
    /// `ds3sm-cli block` run during a monitor run takes effect within seconds.
    blocks: HashMap<SteamId, Block>,
    /// Every member of a link group that has a blocked member: the blocked
    /// member (the lowest ID if several) and whether the link came from a
    /// lender. Cached with the block list.
    linked: HashMap<SteamId, (SteamId, bool)>,
    /// Blocked address hashes, cached with the block list.
    ip_blocks: HashMap<[u8; 16], i128>,
    /// `PRAGMA data_version` when the caches were loaded: it changes when
    /// another connection commits.
    data_version: i64,
    /// Counts cache reloads, so a reader of other tables (the monitor's
    /// temporary blocks) knows when to read them again.
    generation: u64,
}

/// SteamID64 as SQLite stores it (the same 64 bits, signed).
fn sql_id(id: SteamId) -> i64 {
    id.0 as i64
}

/// The `seen_ns` a temporary block's state carries (`OnSteam` only).
fn seen_of(state: &crate::tempblock::State) -> Option<i64> {
    match state {
        crate::tempblock::State::OnSteam { seen } => Some(*seen as i64),
        _ => None,
    }
}

fn steam_id(v: i64) -> SteamId {
    SteamId(v as u64)
}

/// Switch the file to write-ahead logging. SQLite answers "busy" at once,
/// without waiting, while another connection is switching the same new
/// file, so it is tried again for up to 2 s.
fn wal(conn: &Connection) -> rusqlite::Result<()> {
    let mut tries = 0;
    loop {
        match conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(())) {
            Err(rusqlite::Error::SqliteFailure(e, _))
                if e.code == rusqlite::ErrorCode::DatabaseBusy && tries < 40 =>
            {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            other => return other,
        }
    }
}

/// Bring the file's schema up to [`SCHEMA_VERSION`] (see the module docs).
/// The version is read again under a write lock, so two processes opening
/// an old file at once migrate it once.
fn migrate(conn: &Connection) -> Result<()> {
    let version = |c: &Connection| -> Result<i64> {
        Ok(c.query_row("PRAGMA user_version", [], |r| r.get(0))?)
    };
    if version(conn)? == SCHEMA_VERSION {
        return Ok(());
    }
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let v = version(&tx)?;
    if v > SCHEMA_VERSION {
        bail!(
            "the player history was written by a newer ds3sm (schema {v}, this build reads {SCHEMA_VERSION})"
        );
    }
    if v < 1 {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS note (
                 steam_id INTEGER PRIMARY KEY,
                 text TEXT NOT NULL,
                 updated_ns INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS tag (
                 steam_id INTEGER NOT NULL,
                 tag TEXT NOT NULL,
                 added_ns INTEGER NOT NULL,
                 PRIMARY KEY (steam_id, tag)
             );
             CREATE TABLE IF NOT EXISTS link (
                 steam_id INTEGER PRIMARY KEY,
                 group_id INTEGER NOT NULL,
                 source TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS link_by_group ON link (group_id);
             CREATE TABLE IF NOT EXISTS link_dismissed (
                 a INTEGER NOT NULL,
                 b INTEGER NOT NULL,
                 PRIMARY KEY (a, b),
                 CHECK (a < b)
             );
             CREATE TABLE IF NOT EXISTS ip_block (
                 ip_hash BLOB PRIMARY KEY,
                 note TEXT NOT NULL,
                 added_ns INTEGER NOT NULL
             );",
        )?;
    }
    if v < 2 {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS blocked_me (
                 steam_id INTEGER PRIMARY KEY,
                 attempts INTEGER NOT NULL,
                 first_ns INTEGER NOT NULL,
                 last_ns INTEGER NOT NULL
             );",
        )?;
    }
    if v < 3 {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS temp_block (
                 steam_id INTEGER PRIMARY KEY,
                 state TEXT NOT NULL,
                 since_ns INTEGER NOT NULL,
                 seen_ns INTEGER,
                 reason TEXT NOT NULL
             );",
        )?;
    }
    // A constant, so safe to put in the statement (PRAGMA takes no
    // parameters).
    tx.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))?;
    tx.commit()?;
    Ok(())
}

impl History {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            std::fs::create_dir_all(dir)?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("opening player history {}", path.display()))?;
        // `synchronous = NORMAL` is safe with WAL (as in `store.rs`): a
        // commit no longer waits for the disk, only checkpoints do, and a
        // power cut can lose at most the last commits, never corrupt the
        // file. It saves an fsync per write, several per session start.
        // Two processes may open a new file at the same time: the busy
        // timeout comes first, the switch to WAL is tried again while the
        // other holds the file, and the tables are made under a write lock.
        conn.execute_batch("PRAGMA busy_timeout = 2000;")
            .and_then(|()| wal(&conn))
            .and_then(|()| conn.execute_batch("PRAGMA synchronous = NORMAL;"))
            .and_then(|()| {
                let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
                tx.execute_batch(
                    "CREATE TABLE IF NOT EXISTS player (
                         steam_id INTEGER PRIMARY KEY,
                         first_seen_ns INTEGER NOT NULL,
                         last_seen_ns INTEGER NOT NULL,
                         times_met INTEGER NOT NULL
                     );
                     CREATE TABLE IF NOT EXISTS seen (
                         steam_id INTEGER NOT NULL,
                         kind TEXT NOT NULL,
                         value TEXT NOT NULL,
                         first_seen_ns INTEGER NOT NULL,
                         last_seen_ns INTEGER NOT NULL,
                         count INTEGER NOT NULL,
                         PRIMARY KEY (steam_id, kind, value)
                     );
                     CREATE INDEX IF NOT EXISTS seen_by_value ON seen (kind, value);
                     CREATE TABLE IF NOT EXISTS block (
                         steam_id INTEGER PRIMARY KEY,
                         note TEXT NOT NULL,
                         added_ns INTEGER NOT NULL
                     );",
                )?;
                tx.commit()
            })
            .with_context(|| format!("preparing player history {}", path.display()))?;
        migrate(&conn).with_context(|| format!("upgrading player history {}", path.display()))?;
        let mut h = Self {
            conn,
            blocks: HashMap::new(),
            linked: HashMap::new(),
            ip_blocks: HashMap::new(),
            data_version: 0,
            generation: 0,
        };
        h.reload_blocks()?;
        Ok(h)
    }

    /// A new Steam session with `id` started: count it and return what was
    /// known before (None for a first meeting with no note or tag).
    pub fn begin_session(&self, id: SteamId, t: i128) -> Result<Option<Prior>> {
        let prior = self.prior(id)?;
        self.conn
            .prepare_cached(
                "INSERT INTO player VALUES (?1, ?2, ?2, 1)
             ON CONFLICT (steam_id) DO UPDATE SET last_seen_ns = ?2, times_met = times_met + 1",
            )?
            .execute(params![sql_id(id), t as i64])?;
        Ok(prior)
    }

    /// What is known about `id`: None if never met and neither noted nor
    /// tagged (a player can be noted by SteamID64 before being met again).
    pub fn prior(&self, id: SteamId) -> Result<Option<Prior>> {
        let row: Option<(i64, i64)> = self
            .conn
            .prepare_cached("SELECT times_met, last_seen_ns FROM player WHERE steam_id = ?1")?
            .query_row([sql_id(id)], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let note = self.note(id)?;
        let tags = self.tags(id)?;
        if row.is_none() && note.is_none() && tags.is_empty() {
            return Ok(None);
        }
        let (times_met, last) = row.unwrap_or((0, 0));
        Ok(Some(Prior {
            times_met,
            last_seen_ns: last as i128,
            steam_names: self.values(id, STEAM_NAME)?,
            char_names: self.values(id, CHAR_NAME)?,
            id_altered: self.sessions_with(id, ID_ALTERED)?,
            note,
            tags,
        }))
    }

    /// For a kind written once per session: the sessions it was written in
    /// (its counts summed over values) and the last time; `None` if never.
    pub fn sessions_with(&self, id: SteamId, kind: &str) -> Result<Option<(i64, i128)>> {
        let (n, last): (i64, Option<i64>) = self.conn.query_row(
            "SELECT coalesce(sum(count), 0), max(last_seen_ns) FROM seen
             WHERE steam_id = ?1 AND kind = ?2",
            params![sql_id(id), kind],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(last.filter(|_| n > 0).map(|l| (n, l as i128)))
    }

    /// Every value of one kind seen for `id`, most recent first.
    pub fn values(&self, id: SteamId, kind: &str) -> Result<Vec<String>> {
        let mut q = self.conn.prepare_cached(
            "SELECT value FROM seen WHERE steam_id = ?1 AND kind = ?2 ORDER BY last_seen_ns DESC",
        )?;
        let v = q
            .query_map(params![sql_id(id), kind], |r| r.get(0))?
            .collect::<std::result::Result<Vec<String>, _>>()?;
        Ok(v)
    }

    /// Record a value seen for `id` (insert, or bump its last time and count).
    pub fn record(&self, id: SteamId, kind: &str, value: &str, t: i128) -> Result<()> {
        if value.is_empty() {
            return Ok(());
        }
        self.conn
            .prepare_cached(
                "INSERT INTO seen VALUES (?1, ?2, ?3, ?4, ?4, 1)
             ON CONFLICT (steam_id, kind, value) DO UPDATE SET last_seen_ns = ?4, count = count + 1",
            )?
            .execute(params![sql_id(id), kind, value, t as i64])?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Block caches
    // -----------------------------------------------------------------------

    /// Re-read the block list, the link groups with a blocked member and the
    /// blocked address hashes from the file.
    pub fn reload_blocks(&mut self) -> Result<()> {
        // Read first: a commit during the reload then triggers another one.
        self.data_version = self
            .conn
            .query_row("PRAGMA data_version", [], |r| r.get(0))?;
        self.blocks = self
            .block_list()?
            .into_iter()
            .map(|b| (b.steam_id, b))
            .collect();
        self.ip_blocks = self
            .ip_block_list()?
            .into_iter()
            .map(|b| (b.hash, b.added_ns))
            .collect();
        // Every member of a group with a blocked member (other than
        // itself), with the lowest blocked member and its own link source.
        let mut q = self.conn.prepare(
            "SELECT l.steam_id, l.source, min(m.steam_id)
             FROM link l
             JOIN link m ON m.group_id = l.group_id AND m.steam_id <> l.steam_id
             JOIN block b ON b.steam_id = m.steam_id
             GROUP BY l.steam_id",
        )?;
        let lender = LinkSource::Lender.as_str();
        self.linked = q
            .query_map([], |r| {
                let source: String = r.get(1)?;
                Ok((steam_id(r.get(0)?), (steam_id(r.get(2)?), source == lender)))
            })?
            .collect::<std::result::Result<HashMap<_, _>, _>>()?;
        self.generation += 1;
        Ok(())
    }

    /// Changes after every cache reload: at start, after this handle's own
    /// block changes, and when another process changed the file.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Reload the caches if another process changed the file since the last
    /// load (one `PRAGMA` otherwise). Returns whether it reloaded.
    pub fn refresh(&mut self) -> Result<bool> {
        let v: i64 = self
            .conn
            .query_row("PRAGMA data_version", [], |r| r.get(0))?;
        if v == self.data_version {
            return Ok(false);
        }
        self.reload_blocks()?;
        Ok(true)
    }

    /// The cached entry for `id`, if it is on the local block list.
    pub fn blocked(&self, id: SteamId) -> Option<&Block> {
        self.blocks.get(&id)
    }

    /// Why ds3sm's own lists block `id`, from the caches (no query): the
    /// local list first, then a blocked member of its link group. Never
    /// [`BlockReason::Ip`]: that needs the live address (see `ip_blocked`).
    pub fn block_reason(&self, id: SteamId) -> Option<BlockReason> {
        if let Some(b) = self.blocks.get(&id) {
            return Some(BlockReason::Local {
                note: b.note.clone(),
            });
        }
        self.linked.get(&id).map(|&(via, lender)| {
            if lender {
                BlockReason::Lender { via }
            } else {
                BlockReason::Group { via }
            }
        })
    }

    /// The blocked account `id` is linked to, if any, and whether its own
    /// link came from a lender (cached; no query). Also for an account that
    /// is on the list itself.
    pub fn linked_to_blocked(&self, id: SteamId) -> Option<(SteamId, bool)> {
        self.linked.get(&id).copied()
    }

    /// Whether ds3sm's own lists block `id` ([`History::block_reason`]
    /// without building the reason).
    pub fn is_blocked(&self, id: SteamId) -> bool {
        self.blocks.contains_key(&id) || self.linked.contains_key(&id)
    }

    /// Whether an address hash is blocked (cached; no query).
    pub fn ip_blocked(&self, hash: &[u8; 16]) -> bool {
        self.ip_blocks.contains_key(hash)
    }

    /// When a blocked address hash was blocked (cached; no query).
    pub fn ip_blocked_at(&self, hash: &[u8; 16]) -> Option<i128> {
        self.ip_blocks.get(hash).copied()
    }

    /// Whether any address hash is blocked.
    pub fn has_ip_blocks(&self) -> bool {
        !self.ip_blocks.is_empty()
    }

    /// The accounts the monitor asks Steam about directly: every account on
    /// the list and every member of a link group with a blocked member.
    pub fn watch_ids(&self) -> Vec<SteamId> {
        let mut v: Vec<SteamId> = self
            .blocks
            .keys()
            .chain(self.linked.keys())
            .copied()
            .collect();
        v.sort();
        v.dedup();
        v
    }

    /// Everyone the history knows: met, noted or tagged. Most recently met
    /// first. A handful of whole-table reads, for a page that lists them
    /// all; never called from the monitor's poll.
    #[cfg(feature = "gui")]
    pub fn players(&self) -> Result<Vec<Known>> {
        // The newest value of a kind per player: read oldest first, so a
        // later row replaces an earlier one.
        let latest = |kind: &str| -> Result<HashMap<SteamId, String>> {
            let mut q = self.conn.prepare(
                "SELECT steam_id, value FROM seen WHERE kind = ?1 ORDER BY last_seen_ns",
            )?;
            let v = q
                .query_map([kind], |r| {
                    Ok((steam_id(r.get(0)?), r.get::<_, String>(1)?))
                })?
                .collect::<std::result::Result<HashMap<_, _>, _>>()?;
            Ok(v)
        };
        let mut steam_names = latest(STEAM_NAME)?;
        let mut char_names = latest(CHAR_NAME)?;
        let mut notes: HashMap<SteamId, String> = {
            let mut q = self.conn.prepare("SELECT steam_id, text FROM note")?;
            q.query_map([], |r| Ok((steam_id(r.get(0)?), r.get(1)?)))?
                .collect::<std::result::Result<_, _>>()?
        };
        let mut tags: HashMap<SteamId, Vec<String>> = HashMap::new();
        {
            let mut q = self
                .conn
                .prepare("SELECT steam_id, tag FROM tag ORDER BY added_ns, tag")?;
            let rows = q.query_map([], |r| Ok((steam_id(r.get(0)?), r.get::<_, String>(1)?)))?;
            for row in rows {
                let (id, tag) = row?;
                tags.entry(id).or_default().push(tag);
            }
        }
        // Each linked account's group, and each group's members, sorted.
        let groups: HashMap<SteamId, i64> = {
            let mut q = self.conn.prepare("SELECT steam_id, group_id FROM link")?;
            q.query_map([], |r| Ok((steam_id(r.get(0)?), r.get(1)?)))?
                .collect::<std::result::Result<_, _>>()?
        };
        let mut members: HashMap<i64, Vec<SteamId>> = HashMap::new();
        for (id, g) in &groups {
            members.entry(*g).or_default().push(*id);
        }
        for m in members.values_mut() {
            m.sort();
        }
        let mut met: HashMap<SteamId, (i64, i128)> = {
            let mut q = self
                .conn
                .prepare("SELECT steam_id, times_met, last_seen_ns FROM player")?;
            q.query_map([], |r| {
                Ok((
                    steam_id(r.get(0)?),
                    (r.get(1)?, r.get::<_, i64>(2)? as i128),
                ))
            })?
            .collect::<std::result::Result<_, _>>()?
        };
        let mut invalid: HashMap<SteamId, (i64, i128)> = {
            let mut q = self.conn.prepare(
                "SELECT steam_id, sum(count), max(last_seen_ns) FROM seen
                 WHERE kind = ?1 GROUP BY steam_id",
            )?;
            q.query_map([INVALID_STATS], |r| {
                Ok((
                    steam_id(r.get(0)?),
                    (r.get(1)?, r.get::<_, i64>(2)? as i128),
                ))
            })?
            .collect::<std::result::Result<_, _>>()?
        };
        let mut ids: Vec<SteamId> = met
            .keys()
            .chain(notes.keys())
            .chain(tags.keys())
            .copied()
            .collect();
        ids.sort();
        ids.dedup();
        let mut out: Vec<Known> = ids
            .into_iter()
            .map(|id| {
                let (times_met, last_seen_ns) = met.remove(&id).unwrap_or((0, 0));
                Known {
                    steam_id: id,
                    steam_name: steam_names.remove(&id),
                    char_name: char_names.remove(&id),
                    times_met,
                    last_seen_ns,
                    note: notes.remove(&id),
                    tags: tags.remove(&id).unwrap_or_default(),
                    linked: groups.contains_key(&id),
                    linked_to: groups
                        .get(&id)
                        .and_then(|g| members.get(g))
                        .map(|m| m.iter().copied().filter(|o| *o != id).collect())
                        .unwrap_or_default(),
                    invalid_stats: invalid.remove(&id),
                }
            })
            .collect();
        out.sort_by(|a, b| {
            b.last_seen_ns
                .cmp(&a.last_seen_ns)
                .then(a.steam_id.cmp(&b.steam_id))
        });
        Ok(out)
    }

    /// Every value of one kind seen for `id` with the times it was written
    /// and the last of them, most recent first.
    #[cfg(feature = "gui")]
    pub fn counted(&self, id: SteamId, kind: &str) -> Result<Vec<(String, i64, i128)>> {
        let mut q = self.conn.prepare(
            "SELECT value, count, last_seen_ns FROM seen
             WHERE steam_id = ?1 AND kind = ?2 ORDER BY last_seen_ns DESC",
        )?;
        let v = q
            .query_map(params![sql_id(id), kind], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? as i128))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(v)
    }

    /// The other accounts of `id`'s link group, each with how it joined
    /// the group (the source stored with it), by Steam ID. Empty when `id`
    /// isn't linked.
    #[cfg(feature = "gui")]
    pub fn group_sources(&self, id: SteamId) -> Result<Vec<(SteamId, LinkSource)>> {
        let Some(g) = self.group_id(id)? else {
            return Ok(Vec::new());
        };
        let mut q = self.conn.prepare(
            "SELECT steam_id, source FROM link WHERE group_id = ?1 AND steam_id <> ?2
             ORDER BY steam_id",
        )?;
        let lender = LinkSource::Lender.as_str();
        let v = q
            .query_map(params![g, sql_id(id)], |r| {
                let source: String = r.get(1)?;
                Ok((
                    steam_id(r.get(0)?),
                    if source == lender {
                        LinkSource::Lender
                    } else {
                        LinkSource::Confirmed
                    },
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(v)
    }

    /// Every tag in use, the most used (by players carrying it) first,
    /// then by name.
    #[cfg(feature = "gui")]
    pub fn tags_by_use(&self) -> Result<Vec<String>> {
        let mut q = self
            .conn
            .prepare("SELECT tag FROM tag GROUP BY tag ORDER BY count(*) DESC, tag")?;
        let v = q
            .query_map([], |r| r.get(0))?
            .collect::<std::result::Result<Vec<String>, _>>()?;
        Ok(v)
    }

    /// The accounts blocked only through a link: (account, the blocked
    /// account it is linked to, whether the link came from a lender), by
    /// Steam ID. From the cache; no query.
    #[cfg(feature = "gui")]
    pub fn linked_blocks(&self) -> Vec<(SteamId, SteamId, bool)> {
        let mut v: Vec<(SteamId, SteamId, bool)> = self
            .linked
            .iter()
            .filter(|(id, _)| !self.blocks.contains_key(id))
            .map(|(id, (via, lender))| (*id, *via, *lender))
            .collect();
        v.sort();
        v
    }

    pub fn block_list(&self) -> Result<Vec<Block>> {
        let mut q = self
            .conn
            .prepare("SELECT steam_id, note, added_ns FROM block ORDER BY added_ns")?;
        let v = q
            .query_map([], |r| {
                Ok(Block {
                    steam_id: steam_id(r.get(0)?),
                    note: r.get(1)?,
                    added_ns: r.get::<_, i64>(2)? as i128,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(v)
    }

    /// Add (or update the note of) a block. Returns false if it was already
    /// there.
    pub fn add_block(&mut self, id: SteamId, note: &str, t: i128) -> Result<bool> {
        // One statement decides whether the entry is new, so another
        // process adding the same ID meanwhile is no error.
        let new = self.conn.execute(
            "INSERT OR IGNORE INTO block VALUES (?1, ?2, ?3)",
            params![sql_id(id), note, t as i64],
        )? > 0;
        if !new && !note.is_empty() {
            self.conn.execute(
                "UPDATE block SET note = ?2 WHERE steam_id = ?1",
                params![sql_id(id), note],
            )?;
        }
        self.reload_blocks()?;
        Ok(new)
    }

    /// Remove a block. Returns false if there was none.
    pub fn remove_block(&mut self, id: SteamId) -> Result<bool> {
        let n = self
            .conn
            .execute("DELETE FROM block WHERE steam_id = ?1", [sql_id(id)])?;
        self.reload_blocks()?;
        Ok(n > 0)
    }

    // -----------------------------------------------------------------------
    // Address blocks (salted hashes only)
    // -----------------------------------------------------------------------

    pub fn ip_block_list(&self) -> Result<Vec<IpBlock>> {
        let mut q = self
            .conn
            .prepare("SELECT ip_hash, note, added_ns FROM ip_block ORDER BY added_ns")?;
        let rows = q
            .query_map([], |r| {
                let raw: Vec<u8> = r.get(0)?;
                Ok((
                    raw,
                    IpBlock {
                        hash: [0; 16],
                        note: r.get(1)?,
                        added_ns: r.get::<_, i64>(2)? as i128,
                    },
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        // A hash of another length can't come from this build: skipped.
        Ok(rows
            .into_iter()
            .filter_map(|(raw, mut b)| {
                b.hash = raw.try_into().ok()?;
                Some(b)
            })
            .collect())
    }

    /// Block an address hash. Returns false if it was already blocked (the
    /// note is updated if given).
    pub fn add_ip_block(&mut self, hash: &[u8; 16], note: &str, t: i128) -> Result<bool> {
        let n = self.conn.execute(
            "INSERT OR IGNORE INTO ip_block (ip_hash, note, added_ns) VALUES (?1, ?2, ?3)",
            params![&hash[..], note, t as i64],
        )?;
        if n == 0 && !note.is_empty() {
            self.conn.execute(
                "UPDATE ip_block SET note = ?2 WHERE ip_hash = ?1",
                params![&hash[..], note],
            )?;
        }
        self.reload_blocks()?;
        Ok(n > 0)
    }

    /// Remove an address block. Returns false if there was none.
    pub fn remove_ip_block(&mut self, hash: &[u8; 16]) -> Result<bool> {
        let n = self
            .conn
            .execute("DELETE FROM ip_block WHERE ip_hash = ?1", [&hash[..]])?;
        self.reload_blocks()?;
        Ok(n > 0)
    }

    /// The players an address hash (hex) has been recorded for.
    pub fn hash_carriers(&self, hash_hex: &str) -> Result<Vec<SteamId>> {
        let mut q = self.conn.prepare(
            "SELECT steam_id FROM seen WHERE kind = ?1 AND value = ?2 ORDER BY last_seen_ns DESC",
        )?;
        let v = q
            .query_map(params![IP_HASH, hash_hex], |r| Ok(steam_id(r.get(0)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(v)
    }

    /// Whether an address hash looks like a VPN, datacenter or satellite
    /// exit: a player carrying it had a place with that label at an
    /// overlapping time, or `id`'s newest place has it.
    pub fn hash_on_exit_network(&self, id: SteamId, hash_hex: &str) -> Result<bool> {
        let overlap: bool = self.conn.query_row(
            &format!(
                "SELECT EXISTS (
                     SELECT 1 FROM seen h JOIN seen p
                       ON p.steam_id = h.steam_id AND p.kind = ?3 AND {PLACE_IS_EXIT}
                      AND p.first_seen_ns <= h.last_seen_ns AND p.last_seen_ns >= h.first_seen_ns
                     WHERE h.kind = ?1 AND h.value = ?2)"
            ),
            params![IP_HASH, hash_hex, PLACE],
            |r| r.get(0),
        )?;
        let newest: bool = self.conn.query_row(
            &format!(
                "SELECT EXISTS (
                     SELECT 1 FROM (SELECT value FROM seen WHERE steam_id = ?1 AND kind = ?2
                                    ORDER BY last_seen_ns DESC LIMIT 1) p
                     WHERE {PLACE_IS_EXIT})"
            ),
            params![sql_id(id), PLACE],
            |r| r.get(0),
        )?;
        Ok(overlap || newest)
    }

    // -----------------------------------------------------------------------
    // Kept "probably blocked you" marks (`blocked_me_keep` only)
    // -----------------------------------------------------------------------

    /// Every kept mark, by Steam ID.
    pub fn blocked_me_marks(&self) -> Result<Vec<(SteamId, crate::blockedme::Mark)>> {
        let mut q = self.conn.prepare(
            "SELECT steam_id, attempts, first_ns, last_ns FROM blocked_me ORDER BY steam_id",
        )?;
        let v = q
            .query_map([], |r| {
                Ok((
                    steam_id(r.get(0)?),
                    crate::blockedme::Mark {
                        attempts: r.get::<_, i64>(1)?.clamp(0, i64::from(u32::MAX)) as u32,
                        first_ns: r.get::<_, i64>(2)? as i128,
                        last_ns: r.get::<_, i64>(3)? as i128,
                    },
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(v)
    }

    /// Keep (or update) the mark for `id`.
    pub fn save_blocked_me(&self, id: SteamId, m: &crate::blockedme::Mark) -> Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO blocked_me VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (steam_id) DO UPDATE SET attempts = ?2, first_ns = ?3, last_ns = ?4",
            )?
            .execute(params![
                sql_id(id),
                i64::from(m.attempts),
                m.first_ns as i64,
                m.last_ns as i64
            ])?;
        Ok(())
    }

    /// Forget the kept mark for `id`. Returns false if there was none.
    pub fn delete_blocked_me(&self, id: SteamId) -> Result<bool> {
        let n = self
            .conn
            .execute("DELETE FROM blocked_me WHERE steam_id = ?1", [sql_id(id)])?;
        Ok(n > 0)
    }

    /// Forget every kept mark. Returns how many there were.
    pub fn clear_blocked_me(&self) -> Result<usize> {
        Ok(self.conn.execute("DELETE FROM blocked_me", [])?)
    }

    // -----------------------------------------------------------------------
    // Temporary Steam blocks (`tempblock.rs`)
    // -----------------------------------------------------------------------

    /// Every temporary block, by Steam ID: (id, state, reason). A row whose
    /// state this build doesn't know is skipped. `OnSteam { seen }` comes
    /// from `seen_ns`, the first time seen on Steam, when known.
    pub fn temp_blocks(&self) -> Result<Vec<(SteamId, crate::tempblock::State, String)>> {
        let mut q = self.conn.prepare(
            "SELECT steam_id, state,
                    CASE WHEN state = 'on_steam' THEN coalesce(seen_ns, since_ns) ELSE since_ns END,
                    reason
             FROM temp_block ORDER BY steam_id",
        )?;
        let rows = q
            .query_map([], |r| {
                Ok((
                    steam_id(r.get(0)?),
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)? as i128,
                    r.get::<_, String>(3)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows
            .into_iter()
            .filter_map(|(id, stage, at, reason)| {
                let stage = crate::tempblock::Stage::parse(&stage)?;
                Some((id, crate::tempblock::State::from_stage(stage, at), reason))
            })
            .collect())
    }

    /// Keep (or update) a temporary block: a new request. The time it was
    /// first seen on Steam is kept once known.
    pub fn save_temp_block(
        &self,
        id: SteamId,
        state: &crate::tempblock::State,
        reason: &str,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO temp_block VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (steam_id) DO UPDATE SET state = ?2, since_ns = ?3,
                 seen_ns = coalesce(temp_block.seen_ns, ?4), reason = ?5",
            params![
                sql_id(id),
                state.stage().as_str(),
                state.since_ns() as i64,
                seen_of(state),
                clean_note(reason)
            ],
        )?;
        Ok(())
    }

    /// Update a temporary block that is still kept; false (nothing written)
    /// when its row is gone: `ds3sm-cli block keep` from another process, say,
    /// which a step must not undo.
    pub fn update_temp_block(
        &self,
        id: SteamId,
        state: &crate::tempblock::State,
        reason: &str,
    ) -> Result<bool> {
        let n = self
            .conn
            .prepare_cached(
                "UPDATE temp_block SET state = ?2, since_ns = ?3,
                 seen_ns = coalesce(seen_ns, ?4), reason = ?5
             WHERE steam_id = ?1",
            )?
            .execute(params![
                sql_id(id),
                state.stage().as_str(),
                state.since_ns() as i64,
                seen_of(state),
                clean_note(reason)
            ])?;
        Ok(n > 0)
    }

    /// Forget the temporary block of `id`. Returns false if there was none.
    pub fn delete_temp_block(&self, id: SteamId) -> Result<bool> {
        let n = self
            .conn
            .prepare_cached("DELETE FROM temp_block WHERE steam_id = ?1")?
            .execute([sql_id(id)])?;
        Ok(n > 0)
    }

    /// A tracker holding every kept temporary block.
    pub fn temp_tracker(&self) -> Result<crate::tempblock::Tracker> {
        let mut t = crate::tempblock::Tracker::new();
        for (id, state, reason) in self.temp_blocks()? {
            t.restore(id, state, &reason);
        }
        Ok(t)
    }

    /// Write what `changes` (from [`Tracker::step`]: never a new request)
    /// did to `t`'s blocks: a finished block is deleted, any other is
    /// updated as it now is, but only while its row still exists. A block
    /// whose row is gone (kept or removed by another process meanwhile) is
    /// dropped from `t` instead; those IDs are returned.
    pub fn save_temp_changes(
        &self,
        t: &mut crate::tempblock::Tracker,
        changes: &[(SteamId, crate::tempblock::Change)],
    ) -> Result<Vec<SteamId>> {
        let mut gone = Vec::new();
        for (id, change) in changes {
            match t.get(*id) {
                Some(e) if !change.removes() => {
                    if !self.update_temp_block(*id, &e.state, &e.reason)? && !gone.contains(id) {
                        gone.push(*id);
                    }
                }
                _ => {
                    self.delete_temp_block(*id)?;
                }
            }
        }
        for id in &gone {
            t.forget(*id);
        }
        Ok(gone)
    }

    // -----------------------------------------------------------------------
    // Notes and tags
    // -----------------------------------------------------------------------

    /// Set the note for `id`; an empty note (after cleaning) removes it.
    pub fn set_note(&self, id: SteamId, text: &str, t: i128) -> Result<()> {
        let text = clean_note(text);
        if text.is_empty() {
            self.conn
                .execute("DELETE FROM note WHERE steam_id = ?1", [sql_id(id)])?;
        } else {
            self.conn.execute(
                "INSERT INTO note VALUES (?1, ?2, ?3)
                 ON CONFLICT (steam_id) DO UPDATE SET text = ?2, updated_ns = ?3",
                params![sql_id(id), text, t as i64],
            )?;
        }
        Ok(())
    }

    /// The note for `id`, if any.
    pub fn note(&self, id: SteamId) -> Result<Option<String>> {
        Ok(self
            .conn
            .prepare_cached("SELECT text FROM note WHERE steam_id = ?1")?
            .query_row([sql_id(id)], |r| r.get(0))
            .optional()?)
    }

    /// Add a tag (cleaned by [`clean_tag`]). Returns false if `id` had it.
    pub fn add_tag(&self, id: SteamId, tag: &str, t: i128) -> Result<bool> {
        let tag = clean_tag(tag)?;
        let n = self.conn.execute(
            "INSERT OR IGNORE INTO tag VALUES (?1, ?2, ?3)",
            params![sql_id(id), tag, t as i64],
        )?;
        Ok(n > 0)
    }

    /// Remove a tag. Returns false if `id` didn't have it.
    pub fn remove_tag(&self, id: SteamId, tag: &str) -> Result<bool> {
        let tag = clean_tag(tag)?;
        let n = self.conn.execute(
            "DELETE FROM tag WHERE steam_id = ?1 AND tag = ?2",
            params![sql_id(id), tag],
        )?;
        Ok(n > 0)
    }

    /// The tags of `id`, oldest first.
    pub fn tags(&self, id: SteamId) -> Result<Vec<String>> {
        let mut q = self
            .conn
            .prepare_cached("SELECT tag FROM tag WHERE steam_id = ?1 ORDER BY added_ns, tag")?;
        let v = q
            .query_map([sql_id(id)], |r| r.get(0))?
            .collect::<std::result::Result<Vec<String>, _>>()?;
        Ok(v)
    }

    /// Tags to offer: the built-in ones, then every other tag in use.
    pub fn known_tags(&self) -> Result<Vec<String>> {
        let mut out: Vec<String> = SUGGESTED_TAGS.iter().map(|s| s.to_string()).collect();
        let mut q = self
            .conn
            .prepare("SELECT DISTINCT tag FROM tag ORDER BY tag")?;
        for tag in q.query_map([], |r| r.get::<_, String>(0))? {
            let tag = tag?;
            if !out.contains(&tag) {
                out.push(tag);
            }
        }
        Ok(out)
    }

    // -----------------------------------------------------------------------
    // Links: accounts of one person
    // -----------------------------------------------------------------------

    fn group_id(&self, id: SteamId) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row(
                "SELECT group_id FROM link WHERE steam_id = ?1",
                [sql_id(id)],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Whether the user rejected the pair (`dismiss`, or an `unlink`).
    pub fn dismissed(&self, a: SteamId, b: SteamId) -> Result<bool> {
        let (lo, hi) = (a.min(b), a.max(b));
        Ok(self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM link_dismissed WHERE a = ?1 AND b = ?2)",
            params![sql_id(lo), sql_id(hi)],
            |r| r.get(0),
        )?)
    }

    /// Put `a` and `b` in one group (merging their groups), without
    /// reloading the caches. Returns false if they already were.
    fn link_rows(&self, a: SteamId, b: SteamId, source: LinkSource) -> Result<bool> {
        if a == b {
            bail!("an account can't be linked to itself");
        }
        // A write lock from the start, as in `unlink`.
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let (ga, gb) = (self.group_id(a)?, self.group_id(b)?);
        let insert = |id: SteamId, g: i64| {
            tx.execute(
                "INSERT INTO link VALUES (?1, ?2, ?3)",
                params![sql_id(id), g, source.as_str()],
            )
        };
        let changed = match (ga, gb) {
            (Some(x), Some(y)) if x == y => false,
            (Some(x), Some(y)) => {
                tx.execute(
                    "UPDATE link SET group_id = ?1 WHERE group_id = ?2",
                    params![x, y],
                )?;
                true
            }
            (Some(x), None) => {
                insert(b, x)?;
                true
            }
            (None, Some(y)) => {
                insert(a, y)?;
                true
            }
            (None, None) => {
                let g: i64 =
                    tx.query_row("SELECT coalesce(max(group_id), 0) + 1 FROM link", [], |r| {
                        r.get(0)
                    })?;
                insert(a, g)?;
                insert(b, g)?;
                true
            }
        };
        if source == LinkSource::Confirmed {
            // The user's word outranks a lender link, and lifts an earlier
            // dismissal of the pair.
            tx.execute(
                "UPDATE link SET source = ?3 WHERE steam_id IN (?1, ?2)",
                params![sql_id(a), sql_id(b), source.as_str()],
            )?;
            tx.execute(
                "DELETE FROM link_dismissed WHERE a = ?1 AND b = ?2",
                params![sql_id(a.min(b)), sql_id(a.max(b))],
            )?;
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Link `a` and `b` as one person (merging their groups). Returns false
    /// if they were already in one group.
    pub fn link(&mut self, a: SteamId, b: SteamId, source: LinkSource) -> Result<bool> {
        let changed = self.link_rows(a, b, source)?;
        self.reload_blocks()?;
        Ok(changed)
    }

    /// Take `id` out of its group. Each former member is dismissed as a
    /// pair with it, so a lender link doesn't bring it back (an explicit
    /// `link` still does). A group left with one member is removed.
    /// Returns false if `id` wasn't linked.
    pub fn unlink(&mut self, id: SteamId) -> Result<bool> {
        // Read and written under one write lock: a deferred transaction
        // that reads first fails at once (busy) when another process
        // wrote meanwhile, and the group could change between the reads
        // and the writes.
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let Some(g) = self.group_id(id)? else {
            return Ok(false);
        };
        let others: Vec<SteamId> = self
            .group_of(id)?
            .into_iter()
            .filter(|m| *m != id)
            .collect();
        tx.execute("DELETE FROM link WHERE steam_id = ?1", [sql_id(id)])?;
        for m in &others {
            tx.execute(
                "INSERT OR IGNORE INTO link_dismissed VALUES (?1, ?2)",
                params![sql_id(id.min(*m)), sql_id(id.max(*m))],
            )?;
        }
        if others.len() == 1 {
            tx.execute("DELETE FROM link WHERE group_id = ?1", [g])?;
        }
        tx.commit()?;
        self.reload_blocks()?;
        Ok(true)
    }

    /// Every account in `id`'s group, `id` included, sorted (just `id` when
    /// it isn't linked).
    pub fn group_of(&self, id: SteamId) -> Result<Vec<SteamId>> {
        let Some(g) = self.group_id(id)? else {
            return Ok(vec![id]);
        };
        let mut q = self
            .conn
            .prepare("SELECT steam_id FROM link WHERE group_id = ?1 ORDER BY steam_id")?;
        let v = q
            .query_map([g], |r| Ok(steam_id(r.get(0)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(v)
    }

    /// Never suggest the pair again.
    pub fn dismiss(&self, a: SteamId, b: SteamId) -> Result<()> {
        if a == b {
            bail!("a pair needs two different accounts");
        }
        self.conn.execute(
            "INSERT OR IGNORE INTO link_dismissed VALUES (?1, ?2)",
            params![sql_id(a.min(b)), sql_id(a.max(b))],
        )?;
        Ok(())
    }

    /// Record that `id` plays on a copy lent by `lender`, and link `id`,
    /// `lender` and every other player recorded with that lender into one
    /// group (source `lender`), except pairs the user dismissed.
    // Called by the monitor for each lender Steam names (shared copies,
    // `monitor/shared_copies.rs`).
    pub fn note_lender(&mut self, id: SteamId, lender: SteamId, t: i128) -> Result<()> {
        if lender == id || lender.0 == 0 {
            return Ok(());
        }
        self.record(id, LENDER, &lender.to_string(), t)?;
        let mut q = self
            .conn
            .prepare("SELECT steam_id FROM seen WHERE kind = ?1 AND value = ?2")?;
        let players = q
            .query_map(params![LENDER, lender.to_string()], |r| {
                Ok(steam_id(r.get(0)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(q);
        let mut changed = false;
        for p in players {
            if p != lender && !self.dismissed(p, lender)? {
                changed |= self.link_rows(p, lender, LinkSource::Lender)?;
            }
        }
        // Only a link row bears on the caches (the `seen` row doesn't).
        if changed {
            self.reload_blocks()?;
        }
        Ok(())
    }

    /// Pairs that may be one person, with the evidence: the same address
    /// hash, or the exact same Steam name (case-sensitive, at least
    /// [`SUGGEST_MIN_NAME`] characters). Skips values carried by more than
    /// [`SUGGEST_MAX_CARRIERS`] players, address hashes seen while a player's
    /// place was a VPN, datacenter or satellite network, pairs already in
    /// one group, and dismissed pairs. Character names are never evidence.
    /// One query per kind of evidence, on the `seen_by_value` index; run on
    /// demand only, never from the monitor's poll.
    pub fn suggest(&self) -> Result<Vec<Suggestion>> {
        let mut pairs: BTreeMap<(SteamId, SteamId), Vec<LinkEvidence>> = BTreeMap::new();
        let pair_query = |extra: &str| {
            format!(
                "SELECT a.steam_id, b.steam_id, a.value
                 FROM seen a
                 JOIN seen b ON b.kind = a.kind AND b.value = a.value AND b.steam_id > a.steam_id
                 WHERE a.kind = ?1
                   AND (SELECT count(*) FROM seen c WHERE c.kind = ?1 AND c.value = a.value) <= ?2
                   {extra}"
            )
        };
        let mut run = |sql: String,
                       args: &[&dyn rusqlite::ToSql],
                       make: fn(String) -> LinkEvidence|
         -> Result<()> {
            let mut q = self.conn.prepare(&sql)?;
            let rows = q.query_map(args, |r| {
                Ok((steam_id(r.get(0)?), steam_id(r.get(1)?), r.get(2)?))
            })?;
            for row in rows {
                let (a, b, value) = row?;
                pairs.entry((a, b)).or_default().push(make(value));
            }
            Ok(())
        };
        // The same address hash, unless either player's place was an exit
        // network while that hash was recorded.
        run(
            pair_query(&format!(
                "AND NOT EXISTS (
                     SELECT 1 FROM seen p WHERE p.kind = ?3 AND {PLACE_IS_EXIT} AND (
                         (p.steam_id = a.steam_id
                          AND p.first_seen_ns <= a.last_seen_ns AND p.last_seen_ns >= a.first_seen_ns)
                      OR (p.steam_id = b.steam_id
                          AND p.first_seen_ns <= b.last_seen_ns AND p.last_seen_ns >= b.first_seen_ns)))"
            )),
            &[&IP_HASH, &SUGGEST_MAX_CARRIERS, &PLACE],
            LinkEvidence::SameAddress,
        )?;
        // The exact same Steam name (`=` compares case-sensitively).
        run(
            pair_query("AND length(a.value) >= ?3"),
            &[&STEAM_NAME, &SUGGEST_MAX_CARRIERS, &SUGGEST_MIN_NAME],
            LinkEvidence::SameSteamName,
        )?;
        if pairs.is_empty() {
            return Ok(Vec::new());
        }
        let mut q = self.conn.prepare("SELECT steam_id, group_id FROM link")?;
        let groups: HashMap<SteamId, i64> = q
            .query_map([], |r| Ok((steam_id(r.get(0)?), r.get(1)?)))?
            .collect::<std::result::Result<_, _>>()?;
        let mut q = self.conn.prepare("SELECT a, b FROM link_dismissed")?;
        let dismissed: HashSet<(SteamId, SteamId)> = q
            .query_map([], |r| Ok((steam_id(r.get(0)?), steam_id(r.get(1)?))))?
            .collect::<std::result::Result<_, _>>()?;
        Ok(pairs
            .into_iter()
            .filter(|((a, b), _)| {
                let same_group = groups.get(a).is_some_and(|g| groups.get(b) == Some(g));
                // SteamID64s are below 2^63, so the signed order SQLite
                // kept (`a < b`) is the unsigned order too.
                !same_group && !dismissed.contains(&(*a, *b))
            })
            .map(|((a, b), evidence)| Suggestion { a, b, evidence })
            .collect())
    }

    // -----------------------------------------------------------------------
    // Finding players
    // -----------------------------------------------------------------------

    /// Resolve what the user typed to Steam IDs: a SteamID64, else Steam or
    /// character names seen before (exact, case-insensitive; else a
    /// substring match).
    pub fn find(&self, who: &str) -> Result<Vec<SteamId>> {
        if let Ok(n) = who.parse::<u64>()
            && n > 76_561_197_960_265_728
        {
            return Ok(vec![SteamId(n)]);
        }
        // The name kinds searched (constants, so safe to put in the SQL).
        let kinds = format!("'{STEAM_NAME}', '{CHAR_NAME}'");
        let run = |cond: &str, arg: String| -> Result<Vec<SteamId>> {
            let mut q = self.conn.prepare(&format!(
                "SELECT DISTINCT steam_id FROM seen WHERE kind IN ({kinds}) AND {cond}
                 ORDER BY steam_id"
            ))?;
            let v = q
                .query_map(params![arg], |r| Ok(steam_id(r.get(0)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(v)
        };
        let exact = run("lower(value) = lower(?1)", who.to_string())?;
        if !exact.is_empty() {
            return Ok(exact);
        }
        // A plain substring (ASCII case-insensitive, as LIKE was): `_` and
        // `%` in a typed name are characters, not wildcards.
        run("instr(lower(value), lower(?1)) > 0", who.to_string())
    }

    /// Exactly one player for `who`, or an error listing the candidates.
    pub fn find_one(&self, who: &str) -> Result<SteamId> {
        let ids = self.find(who)?;
        match ids.as_slice() {
            [id] => Ok(*id),
            [] => bail!("no player matches {who:?} (give a SteamID64, or a name seen before)"),
            many => {
                let list: Vec<String> = many
                    .iter()
                    .map(|id| {
                        let names = self.values(*id, STEAM_NAME).unwrap_or_default();
                        format!("{id} ({})", names.join(", "))
                    })
                    .collect();
                bail!(
                    "{who:?} matches several players; use the SteamID64:\n  {}",
                    list.join("\n  ")
                )
            }
        }
    }

    /// Every (kind, value, first, last, count) for `id`, for `ds3sm-cli player`.
    pub fn all_seen(&self, id: SteamId) -> Result<Vec<SeenRow>> {
        let mut q = self.conn.prepare(
            "SELECT kind, value, first_seen_ns, last_seen_ns, count FROM seen WHERE steam_id = ?1
             ORDER BY kind, last_seen_ns DESC",
        )?;
        let v = q
            .query_map([sql_id(id)], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get::<_, i64>(2)? as i128,
                    r.get::<_, i64>(3)? as i128,
                    r.get(4)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(v)
    }
}

/// A tag as stored: trimmed and lowercased; refused when empty, longer than
/// [`TAG_MAX`] characters, or holding a control character.
pub fn clean_tag(tag: &str) -> Result<String> {
    let t = tag.trim().to_lowercase();
    if t.is_empty() {
        bail!("empty tag");
    }
    if t.chars().count() > TAG_MAX {
        bail!("tag {t:?} is longer than {TAG_MAX} characters");
    }
    if t.chars().any(char::is_control) {
        bail!("tag {t:?} holds a control character");
    }
    Ok(t)
}

/// A note as stored: control characters (which could steer the terminal)
/// become spaces, then trimmed and cut to [`NOTE_MAX`] characters.
pub fn clean_note(text: &str) -> String {
    let t: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    t.trim().chars().take(NOTE_MAX).collect()
}

/// Bytes as lowercase hex.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 32 hex digits back to a 16-byte hash.
pub fn unhex16(s: &str) -> Option<[u8; 16]> {
    if s.len() != 32 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

/// A Unix time in ns as a UTC date, `YYYY-MM-DD` (civil-from-days).
pub fn date(t_ns: i128) -> String {
    let days = (t_ns / 1_000_000_000).div_euclid(86_400) as i64;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// The line the monitor shows for a returning player, or for a new one the
/// user has noted or tagged.
pub fn prior_line(name: &str, p: &Prior, current_steam_name: Option<&str>) -> String {
    let mut s = if p.times_met > 0 {
        format!(
            "{name}: met before {}x, last {}",
            p.times_met,
            date(p.last_seen_ns)
        )
    } else {
        format!("{name}: not met before")
    };
    let other: Vec<&str> = p
        .steam_names
        .iter()
        .map(String::as_str)
        .filter(|n| Some(*n) != current_steam_name)
        .take(4)
        .collect();
    if !other.is_empty() {
        s.push_str(&format!("; also known as {}", other.join(", ")));
    }
    if !p.char_names.is_empty() {
        let c: Vec<&str> = p.char_names.iter().map(String::as_str).take(4).collect();
        s.push_str(&format!("; characters {}", c.join(", ")));
    }
    if let Some((n, last)) = p.id_altered {
        s.push_str(&format!(
            "; their game reported another ID in {n} session(s), last {}",
            date(last)
        ));
    }
    if !p.tags.is_empty() {
        s.push_str(&format!("; tags {}", p.tags.join(", ")));
    }
    if let Some(n) = &p.note {
        s.push_str(&format!("; note: {n}"));
    }
    s
}

// ---------------------------------------------------------------------------
// `ds3sm-cli block` and `ds3sm-cli player`
// ---------------------------------------------------------------------------

/// `ds3sm-cli block ...`
#[derive(clap::Subcommand, Clone, Debug)]
pub enum BlockCmd {
    /// Add a player (SteamID64, or a Steam or character name seen before).
    Add {
        who: String,
        /// Why (shown in the monitor).
        #[arg(long, default_value = "")]
        note: String,
    },
    /// Remove a player from the list.
    Remove { who: String },
    /// Block the address a player was last seen on (kept as a salted hash):
    /// any account playing from it is blocked too.
    Ip {
        who: String,
        /// Why (shown by `block list`).
        #[arg(long, default_value = "")]
        note: String,
        /// Block even when the address looks shared (several players, or a
        /// VPN, datacenter or satellite network).
        #[arg(long)]
        force: bool,
    },
    /// Remove an address block: a player it was recorded for, or the start
    /// of its hash as `block list` shows it.
    RemoveIp { who: String },
    /// Show the list, the temporary blocks and (with Steam running) the
    /// accounts blocked on Steam.
    List,
    /// Block a player on Steam and keep track of it, so you remember to
    /// remove it later: opens their Steam profile, where you block them
    /// (More > Block All Communication). The block takes effect in the game
    /// within 5 minutes of blocking on Steam and lasts until you unblock on
    /// Steam (plus up to 5 minutes).
    Temp {
        who: String,
        /// Why (shown by `block review`).
        #[arg(long, default_value = "")]
        reason: String,
    },
    /// List the temporary blocks still on Steam, with the command that
    /// opens each profile. Reads Steam's block list when Steam is running.
    Review {
        /// Also open Steam's own blocked-players page
        /// (steam://openurl/https://steamcommunity.com/my/friends/blocked).
        #[arg(long)]
        open: bool,
    },
    /// Keep a temporary block as a normal Steam block: ds3sm stops
    /// reminding you about it (the Steam block stays).
    Keep { who: String },
}

/// `ds3sm-cli player ...` (without a subcommand: show one player).
#[derive(clap::Subcommand, Clone, Debug)]
pub enum PlayerCmd {
    /// Show what the history knows about a player (also `ds3sm-cli player <who>`).
    Show { who: String },
    /// Set the note for a player; no text clears it. Everything after the
    /// player is the note, so options go before `note`.
    Note {
        who: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        text: Vec<String>,
    },
    /// Add (+tag) or remove (-tag) tags; with none, list the player's tags
    /// and the tags in use. Options go before `tag`.
    Tag {
        who: String,
        #[arg(allow_hyphen_values = true)]
        changes: Vec<String>,
    },
    /// List pairs of accounts that may be one person, with the evidence.
    Suggest,
    /// Link two accounts as one person: a block on one covers both.
    Link { a: String, b: String },
    /// Take an account out of its link group.
    Unlink { who: String },
    /// Never suggest this pair again.
    Dismiss { a: String, b: String },
    /// Open the player's Steam profile in Steam, where you can block them
    /// (More > Block All Communication). ds3sm cannot set a Steam block
    /// itself: Steam offers programs no way to do that.
    Profile { who: String },
}

/// Where the history lives unless `--players-db` says otherwise.
pub const DEFAULT_PATH: &str = "runs/players.sqlite";

fn now_ns() -> i128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i128)
}

fn label(h: &History, id: SteamId) -> String {
    let names = h.values(id, STEAM_NAME).unwrap_or_default();
    match names.first() {
        Some(n) => format!("{id} ({n})"),
        None => id.to_string(),
    }
}

/// How `block list` names an address hash: its first 8 hex digits.
fn short_hash(hash: &[u8; 16]) -> String {
    hex(&hash[..4])
}

/// Everyone an address hash was recorded for, as labels.
fn carriers_label(h: &History, hash: &[u8; 16]) -> String {
    let ids = h.hash_carriers(&hex(hash)).unwrap_or_default();
    if ids.is_empty() {
        return "a player no longer in the history".into();
    }
    ids.iter()
        .map(|id| label(h, *id))
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn run_block(cmd: BlockCmd, path: &Path) -> Result<()> {
    let mut h = History::open(path)?;
    match cmd {
        BlockCmd::Add { who, note } => {
            let id = h.find_one(&who)?;
            if h.add_block(id, &note, now_ns())? {
                println!(
                    "blocked {}; a running monitor enforces it within a few seconds",
                    label(&h, id)
                );
            } else {
                println!(
                    "{} was already on the list (note updated if given)",
                    label(&h, id)
                );
            }
        }
        BlockCmd::Remove { who } => {
            let id = h.find_one(&who)?;
            if h.remove_block(id)? {
                println!("removed {}", label(&h, id));
            } else {
                println!("{} isn't on the list", label(&h, id));
            }
        }
        BlockCmd::Ip { who, note, force } => {
            let id = h.find_one(&who)?;
            let Some(hash_hex) = h.values(id, IP_HASH)?.into_iter().next() else {
                bail!(
                    "no address recorded for {} (the monitor records one once it has seen the player's address, with the shared-exit index on)",
                    label(&h, id)
                );
            };
            let Some(hash) = unhex16(&hash_hex) else {
                bail!("the recorded address hash for {} is damaged", label(&h, id));
            };
            let carriers = h.hash_carriers(&hash_hex)?.len();
            let why = if carriers >= SHARED_HASH_PLAYERS {
                Some(format!(
                    "this address has carried {carriers} different players (a shared exit, a household or a mobile carrier)"
                ))
            } else if h.hash_on_exit_network(id, &hash_hex)? {
                Some("this address is on a VPN, datacenter or satellite network, which many players share".into())
            } else {
                None
            };
            if let Some(why) = why
                && !force
            {
                bail!("not blocked: {why}; add --force to block it anyway");
            }
            let new = h.add_ip_block(&hash, &note, now_ns())?;
            if new {
                println!(
                    "blocked the address of {} (hash {}); a running monitor enforces it within a few seconds",
                    label(&h, id),
                    short_hash(&hash)
                );
            } else {
                println!(
                    "the address of {} (hash {}) was already blocked (note updated if given)",
                    label(&h, id),
                    short_hash(&hash)
                );
            }
        }
        BlockCmd::RemoveIp { who } => {
            let blocks = h.ip_block_list()?;
            let prefix = who.trim().to_ascii_lowercase();
            let by_prefix: Vec<[u8; 16]> =
                if prefix.len() >= 4 && prefix.chars().all(|c| c.is_ascii_hexdigit()) {
                    blocks
                        .iter()
                        .filter(|b| hex(&b.hash).starts_with(&prefix))
                        .map(|b| b.hash)
                        .collect()
                } else {
                    Vec::new()
                };
            let gone: Vec<[u8; 16]> = match by_prefix.as_slice() {
                [one] => vec![*one],
                [_, _, ..] => bail!("{who:?} starts several address hashes; give more digits"),
                [] => {
                    let id = h.find_one(&who)?;
                    let mine = h.values(id, IP_HASH)?;
                    blocks
                        .iter()
                        .filter(|b| mine.contains(&hex(&b.hash)))
                        .map(|b| b.hash)
                        .collect()
                }
            };
            if gone.is_empty() {
                println!("no address block matches {who:?}");
            }
            for hash in gone {
                if h.remove_ip_block(&hash)? {
                    println!("removed address block (hash {})", short_hash(&hash));
                }
            }
        }
        BlockCmd::List => {
            let list = h.block_list()?;
            let ips = h.ip_block_list()?;
            if list.is_empty() && ips.is_empty() {
                println!("local block list is empty");
            }
            for b in list {
                println!(
                    "{}  added {}  {}",
                    label(&h, b.steam_id),
                    date(b.added_ns),
                    b.note
                );
            }
            for b in ips {
                let addr = "";
                println!(
                    "address block{addr} (hash {}) for {}  added {}  {}",
                    short_hash(&b.hash),
                    carriers_label(&h, &b.hash),
                    date(b.added_ns),
                    b.note
                );
            }
            let steam = steam_blocks();
            let temp = sync_temp(&h, steam.as_ref().map(|(_, l)| l))?;
            if !temp.is_empty() {
                println!("Temporary blocks:");
                print_temp(&h, &temp, now_ns(), false);
            }
            match steam {
                Some((mut s, list)) => {
                    println!("Blocked on Steam: {}", list.len());
                    let names = steam_names(&mut s, &h, &list);
                    if !names.is_empty() {
                        println!("  {}", names.join(", "));
                    }
                }
                None => println!("Blocked on Steam: unknown (Steam is not running)"),
            }
        }
        BlockCmd::Temp { who, reason } => {
            let id = h.find_one(&who)?;
            let steam = steam_blocks();
            let on_steam = steam.as_ref().is_some_and(|(_, l)| l.contains(&id));
            let mut t = sync_temp(&h, steam.as_ref().map(|(_, l)| l))?;
            let reason = clean_note(&reason);
            let change = request_temp(&h, &mut t, id, now_ns(), on_steam, &reason, |sid| {
                crate::win::open_steam_profile(sid)
            })?;
            match change {
                Some(Change::Requested) => {
                    println!(
                        "opened the Steam profile of {}: block them there (More > Block All Communication).",
                        label(&h, id)
                    );
                    println!("{TEMP_LASTS}");
                }
                Some(_) => {
                    println!(
                        "{} is already blocked on Steam: kept as a temporary block.",
                        label(&h, id)
                    );
                    println!("{TEMP_LASTS}");
                }
                None => {
                    let stage = t.get(id).map_or("", |e| e.state.stage().describe());
                    println!("{} already has a temporary block: {stage}", label(&h, id));
                }
            }
            if steam.is_none() {
                println!(
                    "note: Steam is not running, so whether the account is already blocked there is unknown"
                );
            }
        }
        BlockCmd::Review { open } => {
            let steam = steam_blocks();
            let temp = sync_temp(&h, steam.as_ref().map(|(_, l)| l))?;
            if steam.is_none() {
                println!(
                    "Steam is not running: these states come from the player history and may be out of date"
                );
            }
            if temp.is_empty() {
                println!("no temporary blocks");
            } else {
                print_temp(&h, &temp, now_ns(), true);
            }
            if let Some(line) = crate::tempblock::still_on_steam_line(temp.on_steam()) {
                println!("{line}");
            }
            if open {
                crate::win::open_steam_blocked_page()?;
                println!("opened Steam's blocked-players page");
            }
        }
        BlockCmd::Keep { who } => {
            let id = h.find_one(&who)?;
            if h.delete_temp_block(id)? {
                println!(
                    "{}: kept as a normal Steam block; ds3sm no longer reminds you about it",
                    label(&h, id)
                );
            } else {
                println!("{} has no temporary block", label(&h, id));
            }
        }
    }
    Ok(())
}

/// `block temp`'s record: the request in `t`, the profile opened (`open`,
/// given the SteamID64) when the change is a new request, then the record
/// saved. The profile comes first: if it can't be opened, the error is
/// returned and nothing is recorded (as `Command::TempBlock` in the
/// monitor).
fn request_temp(
    h: &History,
    t: &mut Tracker,
    id: SteamId,
    now: i128,
    on_steam: bool,
    reason: &str,
    open: impl FnOnce(u64) -> Result<()>,
) -> Result<Option<Change>> {
    let change = t.request(id, now, on_steam, reason);
    if change == Some(Change::Requested) {
        open(id.0)?;
    }
    if let Some(e) = t.get(id) {
        h.save_temp_block(id, &e.state, &e.reason)?;
    }
    Ok(change)
}

/// Steam's block list, when Steam is running (the connection stays open for
/// name lookups); `None` otherwise.
fn steam_blocks() -> Option<(crate::steam::Steam, HashSet<SteamId>)> {
    let s = crate::steam::Steam::init().ok()?;
    s.run_callbacks();
    let list = s.blocked_list().into_iter().collect();
    Some((s, list))
}

/// The kept temporary blocks, brought up to date with Steam's block list
/// when it is known (the game's list is not: the time rule decides). Prints
/// what changed.
fn sync_temp(h: &History, steam_blocked: Option<&HashSet<SteamId>>) -> Result<Tracker> {
    let mut t = h.temp_tracker()?;
    // An empty Steam list while blocks are on it may only mean Steam is
    // not ready: a one-off command leaves the states alone then (the
    // monitor ends them once the list has stayed empty).
    if let Some(list) = steam_blocked.filter(|l| !l.is_empty() || t.on_steam() == 0) {
        let changes = t.step(now_ns(), list, None);
        h.save_temp_changes(&mut t, &changes)?;
        for (id, c) in &changes {
            if let Some(line) = temp_change_line(c) {
                println!("{}: {line}", label(h, *id));
            }
        }
    }
    Ok(t)
}

/// What `ds3sm-cli block temp` says after recording a block.
const TEMP_LASTS: &str = "The block takes effect in the game within 5 minutes of blocking on Steam \
     and lasts until you unblock on Steam (plus up to 5 minutes). \
     ds3sm reminds you while it is still on Steam (a running monitor when it stops, or `ds3sm-cli block review`).";

/// What a change means, for the user (`None`: nothing to say).
fn temp_change_line(c: &Change) -> Option<&'static str> {
    match c {
        Change::Requested => None,
        Change::OnSteam => Some("now blocked on Steam; waiting for the game to pick up the block"),
        Change::Active { .. } => Some(
            "the block is active in the game; it lasts until you unblock on Steam (plus up to 5 minutes)",
        ),
        Change::Done { reached_game: true } => Some(
            "no longer blocked on Steam: the game drops the block at its next refresh, within 5 minutes; \
             the temporary block is finished",
        ),
        Change::Done {
            reached_game: false,
        } => Some(
            "unblocked on Steam before the block reached the game; the temporary block is dropped",
        ),
        Change::Expired => Some("not blocked on Steam within 10 minutes; the request is dropped"),
    }
}

/// One line per temporary block; `commands`: also the command that opens
/// the profile.
fn print_temp(h: &History, t: &Tracker, now: i128, commands: bool) {
    for (id, e) in t.iter() {
        let at = e.state.since_ns();
        let reason = if e.reason.is_empty() {
            String::new()
        } else {
            format!("  {}", e.reason)
        };
        println!(
            "  {}  {}  since {} ({} ago){reason}",
            label(h, id),
            e.state.stage().describe(),
            date(at),
            ago(now, at)
        );
        if commands {
            println!("    ds3sm-cli player profile {id}");
        }
    }
}

/// How long ago `t` was, roughly.
fn ago(now: i128, t: i128) -> String {
    let s = ((now - t) / 1_000_000_000).max(0);
    match s {
        0..=119 => format!("{s} s"),
        120..=7_199 => format!("{} min", s / 60),
        7_200..=172_799 => format!("{} h", s / 3_600),
        _ => format!("{} d", s / 86_400),
    }
}

/// The names of the accounts in `list`, sorted by Steam ID: Steam's
/// persona name, else the last name the history saw, else the Steam ID.
fn steam_names(s: &mut crate::steam::Steam, h: &History, list: &HashSet<SteamId>) -> Vec<String> {
    let mut ids: Vec<SteamId> = list.iter().copied().collect();
    ids.sort();
    let mut names: Vec<Option<String>> = ids.iter().map(|id| s.persona(*id)).collect();
    if names.iter().any(Option::is_none) {
        // Names Steam had to ask for arrive with its callbacks.
        std::thread::sleep(std::time::Duration::from_millis(500));
        s.run_callbacks();
        for (n, id) in names.iter_mut().zip(&ids) {
            if n.is_none() {
                *n = s.persona(*id);
            }
        }
    }
    ids.iter()
        .zip(names)
        .map(|(id, n)| {
            n.or_else(|| h.values(*id, STEAM_NAME).ok()?.into_iter().next())
                .unwrap_or_else(|| id.to_string())
        })
        .collect()
}

/// `ds3sm-cli player [<who> | <subcommand>]`.
pub fn run_player(cmd: Option<PlayerCmd>, who: Option<String>, path: &Path) -> Result<()> {
    let cmd = match (cmd, who) {
        (Some(_), Some(who)) => {
            bail!("give either a player or a subcommand, not both (`{who}` came first)")
        }
        (Some(c), None) => c,
        (None, Some(who)) => PlayerCmd::Show { who },
        (None, None) => {
            bail!(
                "give a player (SteamID64 or a name seen before) or a subcommand; see `ds3sm-cli player --help`"
            )
        }
    };
    let mut h = History::open(path)?;
    match cmd {
        PlayerCmd::Show { who } => show_player(&h, &who)?,
        PlayerCmd::Profile { who } => {
            let id = h.find_one(&who)?;
            crate::win::open_steam_profile(id.0)?;
            println!(
                "opened the Steam profile of {}; a new block takes a few minutes to reach the game",
                label(&h, id)
            );
        }
        PlayerCmd::Note { who, text } => {
            let id = h.find_one(&who)?;
            h.set_note(id, &text.join(" "), now_ns())?;
            match h.note(id)? {
                Some(n) => println!("note for {}: {n}", label(&h, id)),
                None => println!("note for {} cleared", label(&h, id)),
            }
        }
        PlayerCmd::Tag { who, changes } => {
            let id = h.find_one(&who)?;
            let t = now_ns();
            for c in &changes {
                match c.strip_prefix('-') {
                    Some(tag) => {
                        if !h.remove_tag(id, tag)? {
                            println!("{} had no tag {:?}", label(&h, id), clean_tag(tag)?);
                        }
                    }
                    None => {
                        h.add_tag(id, c.strip_prefix('+').unwrap_or(c), t)?;
                    }
                }
            }
            let tags = h.tags(id)?;
            if tags.is_empty() {
                println!("{}: no tags", label(&h, id));
            } else {
                println!("{}: tags {}", label(&h, id), tags.join(", "));
            }
            if changes.is_empty() {
                println!("tags in use: {}", h.known_tags()?.join(", "));
            }
        }
        PlayerCmd::Suggest => {
            let list = h.suggest()?;
            if list.is_empty() {
                println!("no suggested links");
            }
            let seen = |id: SteamId| {
                h.prior(id)
                    .ok()
                    .flatten()
                    .filter(|p| p.times_met > 0)
                    .map_or_else(|| "never met".to_string(), |p| date(p.last_seen_ns))
            };
            for s in &list {
                let why: Vec<String> = s
                    .evidence
                    .iter()
                    .map(|e| match e {
                        LinkEvidence::SameAddress(x) => {
                            format!("same address (hash {})", x.get(..8).unwrap_or(x))
                        }
                        LinkEvidence::SameSteamName(n) => format!("same Steam name {n:?}"),
                    })
                    .collect();
                println!(
                    "{} (last {}) and {} (last {}): {}",
                    label(&h, s.a),
                    seen(s.a),
                    label(&h, s.b),
                    seen(s.b),
                    why.join("; ")
                );
            }
            if !list.is_empty() {
                println!(
                    "link with `ds3sm-cli player link <a> <b>`, or hide with `ds3sm-cli player dismiss <a> <b>`"
                );
            }
        }
        PlayerCmd::Link { a, b } => {
            let (a, b) = (h.find_one(&a)?, h.find_one(&b)?);
            if h.link(a, b, LinkSource::Confirmed)? {
                let group: Vec<String> = h.group_of(a)?.iter().map(|id| label(&h, *id)).collect();
                println!("linked; one person: {}", group.join(", "));
            } else {
                println!("{} and {} were already linked", label(&h, a), label(&h, b));
            }
        }
        PlayerCmd::Unlink { who } => {
            let id = h.find_one(&who)?;
            if h.unlink(id)? {
                println!("{} is no longer linked", label(&h, id));
            } else {
                println!("{} wasn't linked", label(&h, id));
            }
        }
        PlayerCmd::Dismiss { a, b } => {
            let (a, b) = (h.find_one(&a)?, h.find_one(&b)?);
            h.dismiss(a, b)?;
            println!(
                "{} and {} won't be suggested again",
                label(&h, a),
                label(&h, b)
            );
        }
    }
    Ok(())
}

fn show_player(h: &History, who: &str) -> Result<()> {
    let id = h.find_one(who)?;
    match h.prior(id)? {
        Some(p) if p.times_met > 0 => {
            println!("{id}: met {}x, last {}", p.times_met, date(p.last_seen_ns))
        }
        _ => println!("{id}: never met in a monitor run"),
    }
    if let Some(n) = h.note(id)? {
        println!("  note: {n}");
    }
    let tags = h.tags(id)?;
    if !tags.is_empty() {
        println!("  tags: {}", tags.join(", "));
    }
    let group = h.group_of(id)?;
    if group.len() > 1 {
        let others: Vec<String> = group
            .iter()
            .filter(|m| **m != id)
            .map(|m| label(h, *m))
            .collect();
        println!("  linked (one person): {}", others.join(", "));
    }
    match h.block_reason(id) {
        Some(BlockReason::Local { .. }) => {
            if let Some(b) = h.blocked(id) {
                println!(
                    "  BLOCKED (local list) since {}: {}",
                    date(b.added_ns),
                    b.note
                );
            }
        }
        Some(BlockReason::Group { via }) => {
            println!("  BLOCKED (linked to blocked account {})", label(h, via));
        }
        Some(BlockReason::Lender { via }) => println!(
            "  BLOCKED (shares a lender with blocked account {})",
            label(h, via)
        ),
        Some(BlockReason::Ip) | None => {}
    }
    for (kind, value, first, last, count) in h.all_seen(id)? {
        // Addresses are never printed.
        if kind == "ip" {
            continue;
        }
        println!(
            "  {kind:<10} {value:<32} {} .. {}  ({count}x)",
            date(first),
            date(last)
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> (std::path::PathBuf, History) {
        let dir = std::env::temp_dir().join(format!("ds3sm-hist-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = dir.join("players.sqlite");
        let h = History::open(&p).unwrap();
        (dir, h)
    }

    const A: SteamId = SteamId(76561198000000001);
    const B: SteamId = SteamId(76561198000000002);
    const C: SteamId = SteamId(76561198000000003);
    // Small synthetic IDs for players never typed as a SteamID64.
    const D: SteamId = SteamId(11);
    const L: SteamId = SteamId(12);
    const H1: &str = "00112233445566778899aabbccddeeff";
    const H2: &str = "ffeeddccbbaa99887766554433221100";

    #[test]
    fn sessions_are_counted_and_prior_is_returned() {
        let (dir, h) = tmp("prior");
        assert_eq!(h.begin_session(A, 10).unwrap(), None);
        h.record(A, STEAM_NAME, "Solaire", 10).unwrap();
        h.record(A, CHAR_NAME, "Sun Knight", 11).unwrap();
        let p = h.begin_session(A, 20).unwrap().unwrap();
        assert_eq!(p.times_met, 1);
        assert_eq!(p.last_seen_ns, 10);
        assert_eq!(p.steam_names, vec!["Solaire"]);
        assert_eq!(p.char_names, vec!["Sun Knight"]);
        assert_eq!(h.prior(A).unwrap().unwrap().times_met, 2);
        drop(h);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The "game reported another ID" fact: once per session under the
    /// real account, counted and dated, shown with the met-before line; a
    /// file without it (an old file, or a player never seen so) loads and
    /// shows nothing.
    #[test]
    fn an_altered_id_is_remembered_per_session() {
        let (dir, h) = tmp("altered");
        h.begin_session(A, 10).unwrap();
        h.record(A, ID_ALTERED, "nonstandard", 10).unwrap();
        h.begin_session(A, 20).unwrap();
        h.record(A, ID_ALTERED, "standard", 20).unwrap();
        h.begin_session(A, 30 * 86_400_000_000_000).unwrap();
        h.record(A, ID_ALTERED, "nonstandard", 30 * 86_400_000_000_000)
            .unwrap();
        let p = h
            .begin_session(A, 40 * 86_400_000_000_000)
            .unwrap()
            .unwrap();
        assert_eq!(p.id_altered, Some((3, 30 * 86_400_000_000_000)));
        assert!(
            prior_line("Alpha", &p, None)
                .contains("; their game reported another ID in 3 session(s), last 1970-01-31"),
            "{}",
            prior_line("Alpha", &p, None)
        );
        h.begin_session(B, 10).unwrap();
        let q = h.begin_session(B, 20).unwrap().unwrap();
        assert_eq!(q.id_altered, None);
        assert!(!prior_line("Beta", &q, None).contains("another ID"));
        drop(h);
        let _ = std::fs::remove_dir_all(&dir);

        // A version-0 file with a player and a name: migrated, loads.
        let dir = std::env::temp_dir().join(format!("ds3sm-hist-old-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("players.sqlite");
        let c = Connection::open(&path).unwrap();
        c.execute_batch(
            "CREATE TABLE player (steam_id INTEGER PRIMARY KEY, first_seen_ns INTEGER NOT NULL,
                 last_seen_ns INTEGER NOT NULL, times_met INTEGER NOT NULL);
             CREATE TABLE seen (steam_id INTEGER NOT NULL, kind TEXT NOT NULL, value TEXT NOT NULL,
                 first_seen_ns INTEGER NOT NULL, last_seen_ns INTEGER NOT NULL,
                 count INTEGER NOT NULL, PRIMARY KEY (steam_id, kind, value));
             CREATE TABLE block (steam_id INTEGER PRIMARY KEY, note TEXT NOT NULL,
                 added_ns INTEGER NOT NULL);
             INSERT INTO player VALUES (76561198000000001, 1, 1, 2);
             INSERT INTO seen VALUES (76561198000000001, 'steam_name', 'Solaire', 1, 1, 2);",
        )
        .unwrap();
        drop(c);
        let h = History::open(&path).unwrap();
        let p = h.prior(A).unwrap().unwrap();
        assert_eq!((p.times_met, p.id_altered), (2, None));
        assert_eq!(p.steam_names, vec!["Solaire"]);
        drop(h);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn values_are_counted_newest_first() {
        let (dir, h) = tmp("values");
        h.record(A, STEAM_NAME, "old", 1).unwrap();
        h.record(A, STEAM_NAME, "new", 2).unwrap();
        h.record(A, STEAM_NAME, "old", 0).unwrap();
        assert_eq!(h.values(A, STEAM_NAME).unwrap(), vec!["new", "old"]);
        let all = h.all_seen(A).unwrap();
        assert_eq!(all.iter().find(|r| r.1 == "old").unwrap().4, 2);
        drop(h);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn find_by_id_exact_name_or_substring() {
        let (dir, h) = tmp("find");
        h.record(A, STEAM_NAME, "Solaire", 1).unwrap();
        h.record(B, CHAR_NAME, "Solaire of Astora", 1).unwrap();
        assert_eq!(h.find("76561198000000002").unwrap(), vec![B]);
        assert_eq!(h.find("solaire").unwrap(), vec![A], "exact match wins");
        assert_eq!(h.find("Astora").unwrap(), vec![B]);
        assert!(h.find("nobody").unwrap().is_empty());
        h.record(B, STEAM_NAME, "solaire", 2).unwrap();
        let err = h.find_one("Solaire").unwrap_err().to_string();
        assert!(err.contains("several"), "{err}");
        drop(h);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn block_list_add_remove_and_reload() {
        let (dir, mut h) = tmp("block");
        assert!(h.add_block(A, "cheater", 5).unwrap());
        assert!(!h.add_block(A, "cheater", 6).unwrap());
        assert_eq!(h.blocked(A).unwrap().note, "cheater");
        // A second handle (the CLI) changes the list; the first reloads.
        let path = dir.join("players.sqlite");
        let mut cli = History::open(&path).unwrap();
        cli.add_block(B, "", 7).unwrap();
        assert!(h.blocked(B).is_none());
        h.reload_blocks().unwrap();
        assert!(h.blocked(B).is_some());
        assert!(h.remove_block(A).unwrap());
        assert!(!h.remove_block(A).unwrap());
        assert!(h.blocked(A).is_none());
        drop((h, cli));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `refresh` reloads only after another connection committed.
    #[test]
    fn refresh_follows_other_processes_only() {
        let (dir, mut h) = tmp("refresh");
        assert!(!h.refresh().unwrap(), "nothing changed");
        let mut cli = History::open(&dir.join("players.sqlite")).unwrap();
        cli.add_block(A, "", 1).unwrap();
        assert!(h.block_reason(A).is_none(), "cache not reloaded yet");
        assert!(h.refresh().unwrap());
        assert!(h.block_reason(A).is_some());
        assert!(!h.refresh().unwrap());
        // Its own writes don't need a reload of the caches.
        h.record(B, STEAM_NAME, "Siegward", 2).unwrap();
        assert!(!h.refresh().unwrap());
        drop((h, cli));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file with the first layout (no `user_version`) opens, upgrades in
    /// place and keeps its rows.
    #[test]
    fn an_old_file_is_upgraded_in_place() {
        let dir = std::env::temp_dir().join(format!("ds3sm-hist-migrate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("players.sqlite");
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE player (steam_id INTEGER PRIMARY KEY, first_seen_ns INTEGER NOT NULL,
                     last_seen_ns INTEGER NOT NULL, times_met INTEGER NOT NULL);
                 CREATE TABLE seen (steam_id INTEGER NOT NULL, kind TEXT NOT NULL, value TEXT NOT NULL,
                     first_seen_ns INTEGER NOT NULL, last_seen_ns INTEGER NOT NULL, count INTEGER NOT NULL,
                     PRIMARY KEY (steam_id, kind, value));
                 CREATE INDEX seen_by_value ON seen (kind, value);
                 CREATE TABLE block (steam_id INTEGER PRIMARY KEY, note TEXT NOT NULL,
                     added_ns INTEGER NOT NULL);
                 INSERT INTO player VALUES (76561198000000001, 1, 5, 3);
                 INSERT INTO seen VALUES (76561198000000001, 'steam_name', 'Solaire', 1, 5, 3);
                 INSERT INTO block VALUES (76561198000000002, 'invader', 4);",
            )
            .unwrap();
            let v: i64 = c
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap();
            assert_eq!(v, 0);
        }
        let mut h = History::open(&path).unwrap();
        let v: i64 = h
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        assert_eq!(h.prior(A).unwrap().unwrap().times_met, 3);
        assert_eq!(h.blocked(B).unwrap().note, "invader");
        // The new tables work.
        h.set_note(A, "parries everything", 6).unwrap();
        h.add_tag(A, "Friend", 6).unwrap();
        assert!(h.link(A, C, LinkSource::Confirmed).unwrap());
        assert!(
            h.add_ip_block(&unhex16(H1).unwrap(), "", 6).unwrap(),
            "ip_block exists"
        );
        drop(h);
        // A second open of the upgraded file changes nothing.
        let h = History::open(&path).unwrap();
        assert_eq!(h.note(A).unwrap().as_deref(), Some("parries everything"));
        assert_eq!(h.tags(A).unwrap(), vec!["friend"]);
        drop(h);
        // A file from a newer schema is refused, not damaged.
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch("PRAGMA user_version = 99").unwrap();
        }
        let err = History::open(&path).err().unwrap();
        assert!(format!("{err:#}").contains("newer"), "{err:#}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A version 1 file (no `blocked_me`) upgrades in place to version 2
    /// and keeps its rows; kept marks then save, update, load and delete.
    #[test]
    fn version_1_upgrades_to_2_and_keeps_marks() {
        use crate::blockedme::Mark;
        let (dir, h) = tmp("v1-to-v2");
        let path = dir.join("players.sqlite");
        h.set_note(A, "parries everything", 1).unwrap();
        drop(h);
        // Turn the fresh file back into version 1.
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch("DROP TABLE blocked_me; PRAGMA user_version = 1")
                .unwrap();
        }
        let h = History::open(&path).unwrap();
        let v: i64 = h
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        assert_eq!(h.note(A).unwrap().as_deref(), Some("parries everything"));
        assert!(h.blocked_me_marks().unwrap().is_empty());
        let m = Mark {
            attempts: 2,
            first_ns: 1_000,
            last_ns: 2_000,
        };
        h.save_blocked_me(A, &m).unwrap();
        h.save_blocked_me(B, &m).unwrap();
        let later = Mark {
            attempts: 3,
            last_ns: 3_000,
            ..m
        };
        h.save_blocked_me(A, &later).unwrap();
        assert_eq!(h.blocked_me_marks().unwrap(), vec![(A, later), (B, m)]);
        assert!(h.delete_blocked_me(B).unwrap());
        assert!(!h.delete_blocked_me(B).unwrap());
        assert_eq!(h.clear_blocked_me().unwrap(), 1);
        assert!(h.blocked_me_marks().unwrap().is_empty());
        drop(h);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A version 2 file (no `temp_block`) upgrades in place to version 3
    /// and keeps its rows; temporary blocks then save, update, load and
    /// delete, keeping the time first seen on Steam.
    #[test]
    fn version_2_upgrades_to_3_and_keeps_temp_blocks() {
        use crate::tempblock::{Change, State};
        let (dir, h) = tmp("v2-to-v3");
        let path = dir.join("players.sqlite");
        h.set_note(A, "parries everything", 1).unwrap();
        drop(h);
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch("DROP TABLE temp_block; PRAGMA user_version = 2")
                .unwrap();
        }
        let h = History::open(&path).unwrap();
        let v: i64 = h
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, 3);
        assert_eq!(h.note(A).unwrap().as_deref(), Some("parries everything"));
        assert!(h.temp_blocks().unwrap().is_empty());

        h.save_temp_block(A, &State::Requested { since: 10 }, "griefer")
            .unwrap();
        h.save_temp_block(B, &State::OnSteam { seen: 20 }, "")
            .unwrap();
        h.save_temp_block(B, &State::Active { since: 30 }, "")
            .unwrap();
        let seen: Option<i64> = h
            .conn
            .query_row(
                "SELECT seen_ns FROM temp_block WHERE steam_id = ?1",
                [sql_id(B)],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(seen, Some(20), "kept once known");
        drop(h);
        // Survives a restart; Active stays Active.
        let h = History::open(&path).unwrap();
        assert_eq!(
            h.temp_blocks().unwrap(),
            vec![
                (A, State::Requested { since: 10 }, "griefer".to_string()),
                (B, State::Active { since: 30 }, String::new()),
            ]
        );
        let mut t = h.temp_tracker().unwrap();
        assert_eq!(t.get(B).unwrap().state, State::Active { since: 30 });
        // A finished block is deleted; an unknown state is skipped.
        h.save_temp_changes(&mut t, &[(A, Change::Expired)])
            .unwrap();
        h.conn
            .execute(
                "INSERT INTO temp_block VALUES (?1, 'paused', 1, NULL, '')",
                [sql_id(C)],
            )
            .unwrap();
        assert_eq!(h.temp_blocks().unwrap().len(), 1);
        assert!(h.delete_temp_block(B).unwrap());
        assert!(!h.delete_temp_block(B).unwrap());
        drop(h);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An `OnSteam` block loads with the time first seen on Steam from
    /// `seen_ns`, even when `since_ns` says otherwise.
    #[test]
    fn on_steam_loads_its_first_seen_time() {
        use crate::tempblock::State;
        let (dir, h) = tmp("seen-ns");
        h.save_temp_block(A, &State::OnSteam { seen: 20 }, "")
            .unwrap();
        h.conn
            .execute("UPDATE temp_block SET since_ns = 25", [])
            .unwrap();
        assert_eq!(
            h.temp_blocks().unwrap(),
            vec![(A, State::OnSteam { seen: 20 }, String::new())]
        );
        // No `seen_ns` (a row from elsewhere): `since_ns` stands in.
        h.conn
            .execute("UPDATE temp_block SET seen_ns = NULL", [])
            .unwrap();
        assert_eq!(h.temp_blocks().unwrap()[0].1, State::OnSteam { seen: 25 });
        drop(h);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `ds3sm-cli block keep` from another process between the monitor's load
    /// and its next step: the step's change does not bring the row back, and
    /// the block is dropped from the tracker.
    #[test]
    fn a_step_never_brings_back_a_kept_block() {
        use crate::tempblock::{Change, State};
        let (dir, h) = tmp("keep-race");
        h.save_temp_block(A, &State::OnSteam { seen: 1 }, "")
            .unwrap();
        h.save_temp_block(B, &State::OnSteam { seen: 1 }, "")
            .unwrap();
        let mut t = h.temp_tracker().unwrap();
        let cli = History::open(&dir.join("players.sqlite")).unwrap();
        assert!(cli.delete_temp_block(A).unwrap());
        drop(cli);
        let steam: HashSet<SteamId> = [A, B].into_iter().collect();
        let at = 1 + crate::tempblock::GAME_PICKUP_NS;
        let changes = t.step(at, &steam, None);
        assert_eq!(changes.len(), 2);
        assert!(matches!(changes[0].1, Change::Active { .. }));
        assert_eq!(h.save_temp_changes(&mut t, &changes).unwrap(), vec![A]);
        assert!(t.get(A).is_none(), "dropped from the tracker");
        assert_eq!(
            h.temp_blocks().unwrap(),
            vec![(B, State::Active { since: at }, String::new())]
        );
        drop(h);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `block temp`: when the profile can't be opened, the command fails
    /// and no request is recorded; a block already on Steam opens nothing.
    #[test]
    fn a_temp_request_is_recorded_only_after_the_profile_opened() {
        let (dir, h) = tmp("temp-open");
        let mut t = Tracker::new();
        let refused = request_temp(&h, &mut t, A, 1, false, "", |_| anyhow::bail!("no Steam"));
        assert!(refused.is_err());
        assert!(h.temp_blocks().unwrap().is_empty());
        let mut t = Tracker::new();
        let mut opened = Vec::new();
        let c = request_temp(&h, &mut t, A, 1, false, "x", |id| {
            opened.push(id);
            Ok(())
        })
        .unwrap();
        assert_eq!(c, Some(Change::Requested));
        assert_eq!(opened, vec![A.0]);
        assert_eq!(h.temp_blocks().unwrap().len(), 1);
        let c = request_temp(&h, &mut t, B, 2, true, "", |_| {
            panic!("not opened when already on Steam")
        })
        .unwrap();
        assert_eq!(c, Some(Change::OnSteam));
        assert_eq!(h.temp_blocks().unwrap().len(), 2);
        drop(h);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `_` and `%` in a typed name are plain characters: `dark_k` must not
    /// match "darkXknight", nor `100%` match "1000".
    #[test]
    fn find_takes_wildcards_literally() {
        let (dir, h) = tmp("find-literal");
        h.record(A, STEAM_NAME, "darkXknight", 1).unwrap();
        h.record(B, STEAM_NAME, "the dark_knight", 1).unwrap();
        h.record(C, STEAM_NAME, "1000 souls", 1).unwrap();
        h.record(D, STEAM_NAME, "100% Solaire", 1).unwrap();
        assert_eq!(h.find("dark_k").unwrap(), vec![B]);
        assert_eq!(h.find("DARK_K").unwrap(), vec![B], "case-insensitive");
        assert_eq!(h.find("100%").unwrap(), vec![D]);
        assert!(h.find("%").unwrap().iter().all(|id| *id == D));
        assert!(h.find("_").unwrap().iter().all(|id| *id == B));
        assert_eq!(h.find("knight").unwrap(), vec![A, B]);
        drop(h);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What the commands print for each change: a block lasts as long as
    /// the Steam block, and an unblock reaches the game at its next refresh.
    #[test]
    fn temp_change_lines_follow_the_steam_block() {
        assert_eq!(temp_change_line(&Change::Requested), None);
        assert_eq!(
            temp_change_line(&Change::Active { by_game: true }),
            Some(
                "the block is active in the game; it lasts until you unblock on Steam (plus up to 5 minutes)"
            )
        );
        assert_eq!(
            temp_change_line(&Change::Done { reached_game: true }),
            Some(
                "no longer blocked on Steam: the game drops the block at its next refresh, within 5 minutes; \
                 the temporary block is finished"
            )
        );
        assert!(
            temp_change_line(&Change::Done {
                reached_game: false
            })
            .unwrap()
            .starts_with("unblocked on Steam before the block reached the game")
        );
    }

    /// The temporary-block commands parse as documented.
    #[test]
    fn temp_block_commands_parse() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(subcommand)]
            cmd: BlockCmd,
        }
        let parse = |args: &[&str]| Cli::try_parse_from(args).map(|c| c.cmd);
        assert!(matches!(
            parse(&["block", "temp", "Patches", "--reason", "griefer"]).unwrap(),
            BlockCmd::Temp { who, reason } if who == "Patches" && reason == "griefer"
        ));
        assert!(matches!(
            parse(&["block", "temp", "76561198000000001"]).unwrap(),
            BlockCmd::Temp { reason, .. } if reason.is_empty()
        ));
        assert!(matches!(
            parse(&["block", "review"]).unwrap(),
            BlockCmd::Review { open: false }
        ));
        assert!(matches!(
            parse(&["block", "review", "--open"]).unwrap(),
            BlockCmd::Review { open: true }
        ));
        assert!(matches!(
            parse(&["block", "keep", "Patches"]).unwrap(),
            BlockCmd::Keep { who } if who == "Patches"
        ));
        assert!(parse(&["block", "temp"]).is_err(), "needs a player");
    }

    #[test]
    fn ages_read_roughly() {
        const S: i128 = 1_000_000_000;
        assert_eq!(ago(100 * S, 40 * S), "60 s");
        assert_eq!(ago(600 * S, 0), "10 min");
        assert_eq!(ago(3 * 3_600 * S, 0), "3 h");
        assert_eq!(ago(3 * 86_400 * S, 0), "3 d");
        assert_eq!(ago(0, S), "0 s");
    }

    #[test]
    fn notes_set_replace_clear_and_stay_clean() {
        let (dir, h) = tmp("note");
        assert_eq!(h.note(A).unwrap(), None);
        h.set_note(A, "  rolls a lot  ", 1).unwrap();
        assert_eq!(h.note(A).unwrap().as_deref(), Some("rolls a lot"));
        h.set_note(A, "red\x1b[31m sign", 2).unwrap();
        assert_eq!(h.note(A).unwrap().as_deref(), Some("red [31m sign"));
        h.set_note(A, &"x".repeat(NOTE_MAX + 10), 3).unwrap();
        assert_eq!(h.note(A).unwrap().unwrap().len(), NOTE_MAX);
        h.set_note(A, "   ", 4).unwrap();
        assert_eq!(h.note(A).unwrap(), None, "empty clears");
        drop(h);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tags_are_cleaned_listed_and_suggested() {
        let (dir, h) = tmp("tag");
        assert!(h.add_tag(A, " Laggy ", 1).unwrap());
        assert!(!h.add_tag(A, "laggy", 2).unwrap(), "already there");
        assert!(h.add_tag(A, "parry god", 3).unwrap());
        assert_eq!(h.tags(A).unwrap(), vec!["laggy", "parry god"]);
        assert!(h.add_tag(A, "", 4).is_err());
        assert!(h.add_tag(A, &"a".repeat(TAG_MAX + 1), 4).is_err());
        assert!(h.add_tag(A, "bad\ttag", 4).is_err());
        assert!(h.remove_tag(A, "LAGGY").unwrap());
        assert!(!h.remove_tag(A, "laggy").unwrap());
        let known = h.known_tags().unwrap();
        assert_eq!(&known[..6], &SUGGESTED_TAGS.map(String::from));
        assert_eq!(known.last().map(String::as_str), Some("parry god"));
        drop(h);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A player noted before ever being met has a prior with no meetings,
    /// and the line says so.
    #[test]
    fn a_noted_player_has_a_prior_before_the_first_meeting() {
        let (dir, h) = tmp("noted");
        h.add_tag(A, "cheater", 1).unwrap();
        h.set_note(A, "seen on stream", 1).unwrap();
        let p = h.begin_session(A, 5).unwrap().unwrap();
        assert_eq!(p.times_met, 0);
        assert_eq!(
            prior_line("Sneaky", &p, None),
            "Sneaky: not met before; tags cheater; note: seen on stream"
        );
        drop(h);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "gui")]
    #[test]
    fn players_lists_everyone_met_noted_or_tagged() {
        let mut h = History::open(Path::new(":memory:")).unwrap();
        let (a, b, c, d) = (SteamId(1), SteamId(2), SteamId(3), SteamId(4));
        for t in [100, 300] {
            h.begin_session(a, t).unwrap();
            h.record(a, STEAM_NAME, "old name", t).unwrap();
        }
        h.record(a, STEAM_NAME, "Ashen Kestrel", 400).unwrap();
        h.begin_session(b, 500).unwrap();
        h.set_note(b, "bows first", 500).unwrap();
        h.add_tag(c, "laggy", 600).unwrap();
        h.add_tag(c, "vpn", 600).unwrap();
        assert!(h.linked_blocks().is_empty());
        h.link(a, d, LinkSource::Confirmed).unwrap();
        h.add_block(a, "", 700).unwrap();

        let players = h.players().unwrap();
        let ids: Vec<SteamId> = players.iter().map(|p| p.steam_id).collect();
        assert_eq!(ids, [b, a, c], "most recently met first, the unmet last");
        let of = |id: SteamId| players.iter().find(|p| p.steam_id == id).unwrap();
        assert_eq!(of(a).steam_name.as_deref(), Some("Ashen Kestrel"));
        assert_eq!((of(a).times_met, of(a).last_seen_ns), (2, 300));
        assert!(of(a).linked && !of(b).linked);
        assert_eq!(of(a).linked_to, [d], "an account never met is listed too");
        assert!(of(b).linked_to.is_empty());
        assert_eq!(of(b).note.as_deref(), Some("bows first"));
        assert_eq!(of(b).steam_name, None);
        assert_eq!(of(c).times_met, 0);
        assert_eq!(of(c).tags, ["laggy", "vpn"]);
        // The account linked to a blocked one is blocked through the link;
        // the blocked account itself is not listed again.
        assert_eq!(h.linked_blocks(), [(d, a, false)]);
        h.unlink(d).unwrap();
        assert!(h.linked_blocks().is_empty());
    }

    #[cfg(feature = "gui")]
    #[test]
    fn link_groups_tell_how_each_account_joined_and_tags_count_by_use() {
        let mut h = History::open(Path::new(":memory:")).unwrap();
        let (a, b, c, l) = (SteamId(1), SteamId(2), SteamId(3), SteamId(9));
        assert!(h.group_sources(a).unwrap().is_empty());
        h.begin_session(a, 1).unwrap();
        h.begin_session(b, 1).unwrap();
        h.note_lender(a, l, 2).unwrap();
        h.link(a, c, LinkSource::Confirmed).unwrap();
        // The user's link marks both of its accounts; the lender keeps its own.
        assert_eq!(
            h.group_sources(a).unwrap(),
            [(c, LinkSource::Confirmed), (l, LinkSource::Lender)]
        );
        assert_eq!(
            h.group_sources(l).unwrap(),
            [(a, LinkSource::Confirmed), (c, LinkSource::Confirmed)]
        );
        let players = h.players().unwrap();
        let of = |id: SteamId| players.iter().find(|p| p.steam_id == id).unwrap();
        assert_eq!(of(a).linked_to, [c, l]);
        assert!(of(b).linked_to.is_empty());

        for (id, tag) in [(a, "laggy"), (b, "laggy"), (b, "vpn"), (c, "cheater")] {
            h.add_tag(id, tag, 3).unwrap();
        }
        assert_eq!(h.tags_by_use().unwrap(), ["laggy", "cheater", "vpn"]);
    }

    #[test]
    fn links_merge_unlink_and_dismiss() {
        let (dir, mut h) = tmp("link");
        assert_eq!(h.group_of(A).unwrap(), vec![A]);
        assert!(h.link(A, B, LinkSource::Confirmed).unwrap());
        assert!(!h.link(B, A, LinkSource::Confirmed).unwrap());
        assert!(h.link(C, D, LinkSource::Confirmed).unwrap());
        // Merging two groups.
        assert!(h.link(B, D, LinkSource::Confirmed).unwrap());
        assert_eq!(h.group_of(C).unwrap(), vec![D, A, B, C]);
        assert!(h.link(A, A, LinkSource::Confirmed).is_err());
        // Unlink: out of the group, and dismissed with each former member.
        assert!(h.unlink(D).unwrap());
        assert!(!h.unlink(D).unwrap());
        assert_eq!(h.group_of(A).unwrap(), vec![A, B, C]);
        assert!(h.dismissed(D, A).unwrap() && h.dismissed(C, D).unwrap());
        // A group of two loses both rows when one leaves.
        h.unlink(A).unwrap();
        h.unlink(B).unwrap();
        assert_eq!(h.group_of(C).unwrap(), vec![C]);
        // An explicit link lifts the dismissal.
        h.link(A, D, LinkSource::Confirmed).unwrap();
        assert!(!h.dismissed(A, D).unwrap());
        h.dismiss(B, C).unwrap();
        h.dismiss(C, B).unwrap();
        assert!(h.dismissed(B, C).unwrap());
        assert!(h.dismiss(B, B).is_err());
        drop(h);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Hold another connection's write lock for a moment, as another
    /// process would, and release it from a thread.
    fn write_elsewhere(path: &Path) -> std::thread::JoinHandle<()> {
        let other = Connection::open(path).unwrap();
        other
            .execute_batch("BEGIN IMMEDIATE; INSERT OR REPLACE INTO note VALUES (1, 'x', 1);")
            .unwrap();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            other.execute_batch("COMMIT").unwrap();
        })
    }

    /// A link and an unlink wait for another process's write instead of
    /// failing busy (a read that must turn into a write lock can't wait).
    #[test]
    fn links_wait_for_another_writer() {
        let (dir, mut h) = tmp("link-busy");
        let path = dir.join("players.sqlite");
        let other = write_elsewhere(&path);
        assert!(h.link(A, B, LinkSource::Confirmed).unwrap());
        other.join().unwrap();
        let other = write_elsewhere(&path);
        assert!(h.unlink(A).unwrap());
        other.join().unwrap();
        assert_eq!(h.group_of(B).unwrap(), vec![B]);
        let other = write_elsewhere(&path);
        assert!(h.add_block(C, "", 1).unwrap());
        other.join().unwrap();
        drop(h);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An entry another process added meanwhile is no error: it was there.
    #[test]
    fn a_block_added_elsewhere_meanwhile_is_not_new() {
        let (dir, mut h) = tmp("block-race");
        let mut cli = History::open(&dir.join("players.sqlite")).unwrap();
        assert!(cli.add_block(A, "", 1).unwrap());
        assert!(!h.add_block(A, "note", 2).unwrap());
        assert_eq!(h.blocked(A).map(|b| b.note.as_str()), Some("note"));
        drop((h, cli));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The block decision: the list first, then a blocked group member; a
    /// lender link names the lender reason. All from the caches.
    #[test]
    fn block_reason_order_and_watch_list() {
        let (dir, mut h) = tmp("reason");
        h.link(A, B, LinkSource::Confirmed).unwrap();
        assert_eq!(h.block_reason(B), None, "nobody blocked yet");
        h.add_block(A, "invader", 1).unwrap();
        assert_eq!(
            h.block_reason(A),
            Some(BlockReason::Local {
                note: "invader".into()
            })
        );
        assert_eq!(h.block_reason(B), Some(BlockReason::Group { via: A }));
        // Lender: D plays on L's copy, L is blocked.
        h.note_lender(D, L, 2).unwrap();
        h.add_block(L, "", 3).unwrap();
        assert_eq!(h.block_reason(D), Some(BlockReason::Lender { via: L }));
        assert_eq!(h.watch_ids(), vec![D, L, A, B]);
        // Unblocking the account frees the group.
        h.remove_block(A).unwrap();
        assert_eq!(h.block_reason(B), None);
        assert_eq!(h.watch_ids(), vec![D, L]);
        drop(h);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Players sharing a lender end up in one group with it; a dismissed
    /// pair stays out; a lender equal to the player is ignored.
    #[test]
    fn note_lender_links_everyone_on_that_lender() {
        let (dir, mut h) = tmp("lender");
        h.note_lender(A, L, 1).unwrap();
        h.note_lender(B, L, 2).unwrap();
        assert_eq!(h.group_of(A).unwrap(), vec![L, A, B]);
        assert_eq!(h.values(A, LENDER).unwrap(), vec![L.to_string()]);
        h.dismiss(C, L).unwrap();
        h.note_lender(C, L, 3).unwrap();
        assert_eq!(h.group_of(C).unwrap(), vec![C]);
        h.note_lender(D, D, 4).unwrap();
        assert_eq!(h.group_of(D).unwrap(), vec![D]);
        // An unlinked player isn't pulled back by the next lender sighting.
        h.unlink(B).unwrap();
        h.note_lender(A, L, 5).unwrap();
        assert_eq!(h.group_of(B).unwrap(), vec![B]);
        drop(h);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn suggestions_from_address_hash_and_exact_steam_name() {
        let (dir, mut h) = tmp("suggest");
        // Same address hash: A and B.
        h.record(A, IP_HASH, H1, 1).unwrap();
        h.record(B, IP_HASH, H1, 2).unwrap();
        // Same exact Steam name: B and C; a case variant and a short name
        // don't count.
        h.record(B, STEAM_NAME, "Siegward", 1).unwrap();
        h.record(C, STEAM_NAME, "Siegward", 1).unwrap();
        h.record(D, STEAM_NAME, "siegward", 1).unwrap();
        h.record(C, STEAM_NAME, "Sun", 1).unwrap();
        h.record(D, STEAM_NAME, "Sun", 1).unwrap();
        // Character names are never evidence.
        h.record(A, CHAR_NAME, "Onion Knight", 1).unwrap();
        h.record(D, CHAR_NAME, "Onion Knight", 1).unwrap();
        let s = h.suggest().unwrap();
        assert_eq!(
            s,
            vec![
                Suggestion {
                    a: A,
                    b: B,
                    evidence: vec![LinkEvidence::SameAddress(H1.into())]
                },
                Suggestion {
                    a: B,
                    b: C,
                    evidence: vec![LinkEvidence::SameSteamName("Siegward".into())]
                },
            ]
        );
        // Linked or dismissed pairs drop out.
        h.link(A, B, LinkSource::Confirmed).unwrap();
        h.dismiss(B, C).unwrap();
        assert!(h.suggest().unwrap().is_empty());
        drop(h);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A hash carried by more than three players, or seen while a player was
    /// on a VPN network, is not evidence.
    #[test]
    fn shared_exits_are_not_suggested() {
        let (dir, h) = tmp("suggest-exit");
        for id in [A, B, C, D] {
            h.record(id, IP_HASH, H1, 1).unwrap();
        }
        assert!(h.suggest().unwrap().is_empty(), "four carriers");
        h.record(A, IP_HASH, H2, 10).unwrap();
        h.record(B, IP_HASH, H2, 10).unwrap();
        h.record(B, PLACE, "NL-NH vpn", 10).unwrap();
        assert!(h.suggest().unwrap().is_empty(), "VPN place at that time");
        assert!(h.hash_on_exit_network(A, H2).unwrap());
        assert!(!h.hash_on_exit_network(C, H1).unwrap());
        drop(h);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ip_blocks_add_list_remove_and_cache() {
        let (dir, mut h) = tmp("ipblock");
        let hash = unhex16(H1).unwrap();
        assert!(!h.ip_blocked(&hash) && !h.has_ip_blocks());
        assert!(h.add_ip_block(&hash, "griefer", 5).unwrap());
        assert!(!h.add_ip_block(&hash, "", 6).unwrap());
        assert!(h.ip_blocked(&hash));
        let list = h.ip_block_list().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!((list[0].hash, list[0].note.as_str()), (hash, "griefer"));
        // Only the hash is stored, never an address.
        let raw: Vec<u8> = h
            .conn
            .query_row("SELECT ip_hash FROM ip_block", [], |r| r.get(0))
            .unwrap();
        assert_eq!(raw.len(), 16);
        assert!(h.remove_ip_block(&hash).unwrap());
        assert!(!h.ip_blocked(&hash));
        drop(h);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hashes_round_trip_as_hex() {
        let b = unhex16(H1).unwrap();
        assert_eq!(hex(&b), H1);
        assert_eq!(unhex16("00"), None);
        assert_eq!(unhex16(&"zz".repeat(16)), None);
    }

    #[test]
    fn dates_are_utc_days() {
        assert_eq!(date(0), "1970-01-01");
        // 2026-11-27 00:00:00 UTC
        assert_eq!(date(1_795_737_600 * 1_000_000_000), "2026-11-27");
        assert_eq!(date(951_782_400 * 1_000_000_000), "2000-02-29");
    }

    #[test]
    fn prior_line_lists_other_names() {
        let mut p = Prior {
            times_met: 3,
            last_seen_ns: 0,
            steam_names: vec!["Now".into(), "Before".into()],
            char_names: vec!["Knight".into()],
            id_altered: None,
            note: None,
            tags: Vec::new(),
        };
        assert_eq!(
            prior_line("Now", &p, Some("Now")),
            "Now: met before 3x, last 1970-01-01; also known as Before; characters Knight"
        );
        p.tags = vec!["laggy".into(), "friend".into()];
        p.note = Some("helped at Abyss Watchers".into());
        assert!(
            prior_line("Now", &p, Some("Now"))
                .ends_with("; tags laggy, friend; note: helped at Abyss Watchers")
        );
    }
}
