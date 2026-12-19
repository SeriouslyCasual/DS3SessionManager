//! Per-run SQLite logging and anonymized CSV export.
//!
//! # Why SQLite?
//!
//! SQLite is a whole database in a single file: no server to install, safe
//! against crashes, and easy to query later from Python (`sqlite3`, `pandas`)
//! to make graphs. The `rusqlite` crate wraps it. With its `bundled` feature,
//! SQLite itself is compiled into the program, so users need nothing extra.
//!
//! # Privacy
//!
//! Each `monitor` run writes one database under `runs/` (git-ignored). The
//! database holds raw identifiers (Steam IDs; addresses: see below) because
//! the live tool needs them, so it stays on the user's PC. Only `export`
//! output (pseudonymized, /24-truncated, distance-rounded) is meant to be
//! shared.
//!
//! # Tables
//!
//! | table       | one row per…                                   |
//! |-------------|------------------------------------------------|
//! | `meta`      | key/value fact about the run (version, label)  |
//! | `peer`      | Steam ID seen (name, first and last seen)      |
//! | `p2p_state` | *change* in a peer's Steam session state       |
//! | `rtt`       | RTT sample                                     |
//! | `geo`       | peer's estimated location                      |
//! | `event`     | notable happening (game restarted, peer left)  |
//! | `traffic`   | endpoint every 5 s (rates, gaps, jitter)       |
//! | `tcp_seg`   | steam.exe TCP segment to a peer (TCP fallback) |
//! | `tcp_estats`| TCP fallback connection stats per poll (TCP fallback)|
//! | `player_seen`| sighting for the location lookup (`playerip.rs`)|
//! | `player_link`| player's link for the location lookup, and its source|
//!
//! `player_seen` and `player_link` are never exported.
//!
//! # Addresses
//!
//! A run file stores no network addresses of other parties, only a token
//! (`h:` and 32 hex digits, a salted hash; meta `addresses` = `hashed`): the
//! same address gives the same token within an install, so rows still join.
//! Valve relay addresses (the built-in list) are kept as they are. A player's
//! city and coordinates are not stored.

use crate::anon;
use crate::model::{P2PState, RttSample, RttSource, SteamId};
use crate::stun::EndpointCounters;
use anyhow::{Context, Result};
use rusqlite::{Connection, Transaction, TransactionBehavior, params};
use std::cell::RefCell;
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::net::SocketAddrV4;
use std::path::Path;

// The database layout, run once when the file is opened.
// `r#"..."#` is a *raw string literal*: backslashes and quotes inside need no
// escaping, which is handy for SQL. `IF NOT EXISTS` makes it safe to run on
// an existing file. `PRAGMA journal_mode = WAL` turns on write-ahead logging,
// which survives crashes well and lets readers work during writes.
// `synchronous = NORMAL` is safe with WAL: a commit no longer waits for the
// disk (only checkpoints do), and a power cut can lose at most the last
// commits, never corrupt the file. `busy_timeout` makes a write wait up to
// 2 s for another process's lock (an `export` of a live run) instead of
// failing at once. The pragmas can't run inside a transaction, so they come
// apart from the tables.
const PRAGMAS: &str = r#"
PRAGMA busy_timeout = 2000;
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
"#;
const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS peer (
    steam_id   INTEGER PRIMARY KEY,
    persona    TEXT,
    first_seen_ns INTEGER NOT NULL,
    last_seen_ns  INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS p2p_state (
    t_ns INTEGER NOT NULL,
    steam_id INTEGER NOT NULL,
    active INTEGER NOT NULL,
    connecting INTEGER NOT NULL,
    error INTEGER NOT NULL,
    using_relay INTEGER NOT NULL,
    bytes_queued INTEGER NOT NULL,
    packets_queued INTEGER NOT NULL,
    remote_ip TEXT,
    remote_port INTEGER
);
CREATE TABLE IF NOT EXISTS rtt (
    t_ns INTEGER NOT NULL,
    steam_id INTEGER,
    remote_ip TEXT NOT NULL,
    remote_port INTEGER NOT NULL,
    rtt_ms REAL NOT NULL,
    source TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS tcp_seg (
    t_ns INTEGER NOT NULL,
    remote_ip TEXT NOT NULL,
    remote_port INTEGER NOT NULL,
    kind TEXT NOT NULL,
    size INTEGER NOT NULL,
    send_start INTEGER,
    send_end INTEGER
);
CREATE TABLE IF NOT EXISTS tcp_estats (
    t_ns INTEGER NOT NULL,
    remote_ip TEXT NOT NULL,
    remote_port INTEGER NOT NULL,
    sample_rtt INTEGER NOT NULL,
    smoothed_rtt INTEGER NOT NULL,
    rtt_var INTEGER NOT NULL,
    min_rtt INTEGER NOT NULL,
    max_rtt INTEGER NOT NULL,
    sum_rtt INTEGER NOT NULL,
    count_rtt INTEGER NOT NULL,
    pkts_retrans INTEGER NOT NULL,
    timeouts INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS geo (
    steam_id INTEGER NOT NULL,
    country TEXT,
    city TEXT,
    lat REAL,
    lon REAL,
    accuracy_km INTEGER,
    distance_km REAL,
    fiber_bound_ms REAL,
    subject TEXT NOT NULL DEFAULT 'peer',
    site TEXT,
    PRIMARY KEY (steam_id, subject)
);
CREATE TABLE IF NOT EXISTS event (
    t_ns INTEGER NOT NULL,
    kind TEXT NOT NULL,
    detail TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS traffic (
    t_ns INTEGER NOT NULL,
    steam_id INTEGER,
    remote_ip TEXT NOT NULL,
    remote_port INTEGER NOT NULL,
    role TEXT NOT NULL,
    pps_in REAL NOT NULL,
    pps_out REAL NOT NULL,
    pkts_in INTEGER NOT NULL,
    pkts_out INTEGER NOT NULL,
    bytes_in INTEGER NOT NULL,
    bytes_out INTEGER NOT NULL,
    payload_in INTEGER,
    payload_out INTEGER,
    max_gap_in_ms REAL NOT NULL,
    jit_in_ms REAL,
    stream_in_size INTEGER,
    period_in_ms REAL,
    jit_out_ms REAL,
    stream_out_size INTEGER,
    period_out_ms REAL,
    stun_req INTEGER,
    stun_matched INTEGER,
    stun_lost INTEGER
);
CREATE TABLE IF NOT EXISTS player_seen (
    t_ns INTEGER NOT NULL,
    ip TEXT NOT NULL,
    port INTEGER NOT NULL,
    source TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS player_link (
    t_ns INTEGER NOT NULL,
    steam_id INTEGER NOT NULL,
    ip TEXT NOT NULL,
    source TEXT NOT NULL,
    by_timing INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS overhead (
    t_ns INTEGER NOT NULL,
    cpu_user_ms REAL,
    cpu_kernel_ms REAL,
    working_set INTEGER,
    private_bytes INTEGER,
    sys_idle_ms REAL,
    sys_kernel_ms REAL,
    sys_user_ms REAL,
    pktmon_events INTEGER,
    header_reading TEXT
);
-- Your own connection (`baseline.rs`): one row per target every 10 s.
CREATE TABLE IF NOT EXISTS baseline (
    t_ns INTEGER NOT NULL,
    target TEXT NOT NULL,
    sent INTEGER NOT NULL,
    lost INTEGER NOT NULL,
    median_ms REAL,
    max_ms REAL
);
CREATE INDEX IF NOT EXISTS traffic_by_ep ON traffic (remote_ip, remote_port, t_ns);
CREATE INDEX IF NOT EXISTS traffic_by_peer ON traffic (steam_id, t_ns);
CREATE INDEX IF NOT EXISTS rtt_by_peer ON rtt (steam_id, t_ns);
CREATE INDEX IF NOT EXISTS state_by_peer ON p2p_state (steam_id, t_ns);
"#;

// The game reader's tables, created in every build (so a run file has the
// same layout whichever build wrote it).
const GAME_SCHEMA: &str = r#"
-- Game snapshots (`game` feature, `gameview.rs`): one row when a player
-- first appears in a session slot, again only if the slot's name or
-- game-side Steam ID changes. Item lists are comma-separated param IDs.
-- `conn_steam_id`: the account the game's connection list names for the
-- slot at that read (NULL: none usable, or a run from before the column).
CREATE TABLE IF NOT EXISTS game_player (
    t_ns INTEGER NOT NULL,
    slot INTEGER NOT NULL,
    steam_id INTEGER,
    steam_id_text TEXT NOT NULL,
    name TEXT NOT NULL,
    identity TEXT NOT NULL,
    character_type INTEGER NOT NULL,
    team_type INTEGER NOT NULL,
    invade_type INTEGER NOT NULL,
    covenant INTEGER NOT NULL,
    soul_level INTEGER NOT NULL,
    reinforce_lv INTEGER NOT NULL,
    max_hp INTEGER NOT NULL,
    max_fp INTEGER NOT NULL,
    max_stamina INTEGER NOT NULL,
    attributes TEXT NOT NULL,
    gender INTEGER NOT NULL,
    nat_type INTEGER NOT NULL,
    right_hand TEXT NOT NULL,
    left_hand TEXT NOT NULL,
    armour TEXT NOT NULL,
    rings TEXT NOT NULL,
    covenant_item INTEGER NOT NULL,
    conn_steam_id INTEGER
);
-- The game's Recently Played With list: one row per entry, when it first
-- appears in a run.
CREATE TABLE IF NOT EXISTS game_recent (
    t_ns INTEGER NOT NULL,
    steam_id INTEGER,
    steam_id_text TEXT NOT NULL,
    name TEXT NOT NULL,
    soul_level INTEGER NOT NULL,
    covenant INTEGER NOT NULL,
    nat_type INTEGER NOT NULL
);
"#;

/// The `meta` key that says how a run file stores addresses
/// ([`Addresses`]); written once per run by the monitor. A run without it
/// is older and stores them as they are.
pub const ADDRESSES_KEY: &str = "addresses";

/// What an address token starts with ([`Store::addr_text`]).
pub const TOKEN_PREFIX: &str = "h:";

/// How a run file stores addresses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Addresses {
    /// As they are.
    Clear,
    /// As tokens (`h:` and hex), never the address.
    Hashed,
}

impl Addresses {
    pub fn as_str(self) -> &'static str {
        match self {
            Addresses::Clear => "clear",
            Addresses::Hashed => "hashed",
        }
    }

    /// What the run file at `conn` says (its `meta` row; older runs, and
    /// anything unreadable, are `Clear`).
    pub fn of(conn: &Connection) -> Addresses {
        let v: Option<String> = conn
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                [ADDRESSES_KEY],
                |r| r.get(0),
            )
            .ok();
        match v.as_deref() {
            Some("hashed") => Addresses::Hashed,
            _ => Addresses::Clear,
        }
    }
}

/// How addresses are written: as tokens.
pub const WRITES: Addresses = Addresses::Hashed;

/// Tokens kept for reuse before the cache starts again (a run meets far
/// fewer addresses).
const TOKEN_CACHE_MAX: usize = 4096;

/// An open run database.
///
/// It owns one `rusqlite::Connection`. When the `Store` is dropped (goes out
/// of scope), the connection closes automatically. That's Rust's RAII
/// pattern, so there's no explicit `close()` to forget.
pub struct Store {
    conn: Connection,
    /// Write policy state (see [`Store::insert_traffic`] and
    /// [`Store::insert_rtt`]): the run file keeps every change, not every
    /// repeat (in one run, 96% of traffic rows repeated unchanged counters, and every
    /// exact RTT sample had a size-and-timing twin).
    /// Keyed by endpoint and role: one address can carry two rows per log
    /// (`peer` and `peer_tcp`, `player_wrapped` and `player_direct`).
    last_traffic: RefCell<HashMap<(SocketAddrV4, &'static str), TrafficKey>>,
    last_exact: RefCell<HashMap<SocketAddrV4, i128>>,
    /// The salt of the address tokens ([`Store::addr_text`]): random for
    /// the run until [`Store::set_address_key`] gives the install's.
    addr_key: RefCell<Vec<u8>>,
    /// Tokens made so far, by address.
    tokens: RefCell<HashMap<Ipv4Addr, String>>,
}

/// What makes a traffic row new: (packets in, packets out, owner).
type TrafficKey = (u64, u64, Option<SteamId>);

/// One transaction around a batch of writes (a poll, a drain of the
/// event queues), from [`Store::batch`]: one journal write instead of one
/// per row. Dropping it commits, so an early `?` return keeps what was
/// written; while a panic unwinds it rolls back. Inside another batch it
/// does nothing (the outer one commits).
pub struct Batch<'a> {
    conn: Option<&'a Connection>,
}

impl Batch<'_> {
    /// Commit now (else at drop). A failed commit is rolled back, so no
    /// transaction is left open.
    pub fn commit(mut self) -> Result<()> {
        match self.conn.take() {
            Some(c) => end_batch(c, "COMMIT"),
            None => Ok(()),
        }
    }
}

impl Drop for Batch<'_> {
    fn drop(&mut self) {
        if let Some(c) = self.conn.take() {
            let how = if std::thread::panicking() {
                "ROLLBACK"
            } else {
                "COMMIT"
            };
            let _ = end_batch(c, how);
        }
    }
}

/// End a batch's transaction with `how`; if that fails, roll back so the
/// connection is never left inside a transaction.
fn end_batch(c: &Connection, how: &str) -> Result<()> {
    let r = c.execute_batch(how);
    if r.is_err() && !c.is_autocommit() {
        let _ = c.execute_batch("ROLLBACK");
    }
    Ok(r?)
}

/// How long an exact RTT sample on an endpoint makes size-and-timing samples
/// there redundant (checks come every ~0.5–1 s; the same hold as the
/// monitor's statistics).
const EXACT_COVERS_NS: i128 = 5_000_000_000;

/// Geographic fields stored for a peer.
// `GeoRow<'a>` has a *lifetime parameter*. Its `&'a str` fields borrow text
// that lives somewhere else (in the caller's `GeoInfo`) instead of copying it.
// The `'a` tells the compiler a `GeoRow` must not outlive the data it
// borrows. This struct is only used briefly to pass arguments, so borrowing
// avoids needless allocation.
pub struct GeoRow<'a> {
    pub country: Option<&'a str>,
    pub city: Option<&'a str>,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub accuracy_km: Option<u16>,
    pub distance_km: Option<f64>,
    pub fiber_bound_ms: Option<f64>,
    /// Steam relay site code (e.g. "sea"), for a relay's row.
    pub site: Option<&'a str>,
}

/// Whose location a `geo` row describes. A relayed peer can have both: the
/// player's (when known) and the relay server's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GeoSubject {
    Peer,
    Relay,
}

impl GeoSubject {
    pub fn as_str(self) -> &'static str {
        match self {
            GeoSubject::Peer => "peer",
            GeoSubject::Relay => "relay",
        }
    }
}

/// One periodic traffic snapshot for one remote endpoint.
pub struct TrafficRow {
    pub t_ns: i128,
    pub steam_id: Option<SteamId>,
    pub remote: std::net::SocketAddrV4,
    /// "peer", "relay_stun", "relay_wrapped" or "game" (unattributed).
    pub role: &'static str,
    pub pps_in: f64,
    pub pps_out: f64,
    /// Running totals since the endpoint was first seen.
    pub pkts_in: u64,
    pub pkts_out: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
    /// Estimated game payload with relay headers removed (wrapped relay
    /// endpoints only).
    pub payload: Option<(u64, u64)>,
    pub max_gap_in_ms: f64,
    /// RFC 3550 jitter of the dominant packet size, in and out (`jitter.rs`).
    pub jit_in: Option<StreamStats>,
    pub jit_out: Option<StreamStats>,
    /// The STUN matcher's running counters for this endpoint.
    pub stun: EndpointCounters,
}

/// One direction's periodic stream: its jitter, packet size and period.
#[derive(Clone, Copy, Debug)]
pub struct StreamStats {
    pub jitter_ms: f64,
    pub size: u32,
    pub period_ms: f64,
}

impl Store {
    /// Open (or create) the database at `path` and make sure the tables exist.
    ///
    /// Steps: create the parent folder if needed → open the file → run the schema.
    /// `if let Some(dir) = path.parent()` only runs the block when the path
    /// actually has a parent folder.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("opening run database {}", path.display()))?;
        conn.execute_batch(PRAGMAS)?;
        // Schema and migrations in one transaction: a crash midway leaves
        // the file as it was (before, a crash right after renaming the old
        // `geo` table hid its rows from every reader).
        // A write lock from the start: a deferred transaction that reads
        // first fails at once (busy) when another process (an `export` of
        // a live run) wrote meanwhile.
        let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
        // A `geo_v1` left by an older build that stopped mid-migration is
        // copied in as well.
        let old_geo = rename_old_geo(&tx)? || table_exists(&tx, "geo_v1")?;
        tx.execute_batch(SCHEMA)?;
        tx.execute_batch(GAME_SCHEMA)?;
        add_game_player_columns(&tx)?;
        add_traffic_columns(&tx)?;
        add_tcp_seg_columns(&tx)?;
        if old_geo {
            tx.execute_batch(
                "INSERT OR IGNORE INTO geo (steam_id, country, city, lat, lon, accuracy_km, distance_km, fiber_bound_ms)
                 SELECT steam_id, country, city, lat, lon, accuracy_km, distance_km, fiber_bound_ms FROM geo_v1;
                 DROP TABLE geo_v1;",
            )?;
        }
        tx.commit()?;
        Ok(Self {
            conn,
            last_traffic: RefCell::new(HashMap::new()),
            last_exact: RefCell::new(HashMap::new()),
            addr_key: RefCell::new(crate::netclass::fresh_salt(
                path.to_string_lossy().as_bytes(),
            )),
            tokens: RefCell::new(HashMap::new()),
        })
    }

    /// Open an existing run file for reading only (`ds3sm-cli export`):
    /// nothing is created, and an older file is not migrated in place.
    pub fn open_read_only(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("opening run database {}", path.display()))?;
        Ok(Self {
            conn,
            last_traffic: RefCell::new(HashMap::new()),
            last_exact: RefCell::new(HashMap::new()),
            addr_key: RefCell::new(Vec::new()),
            tokens: RefCell::new(HashMap::new()),
        })
    }

    /// How this run file stores addresses (its marker; [`Addresses::of`]).
    pub fn addresses(&self) -> Addresses {
        Addresses::of(&self.conn)
    }

    /// Say in the run file how it stores addresses ([`ADDRESSES_KEY`]).
    /// The monitor calls it once, when the run starts.
    pub fn mark_addresses(&self) -> Result<()> {
        self.set_meta(ADDRESSES_KEY, WRITES.as_str())
    }

    /// Make the address tokens with `key` (this install's salt,
    /// `ExitIndex::salt`) instead of the run's random one. Called before
    /// the first address is written.
    pub fn set_address_key(&self, key: &[u8]) {
        *self.addr_key.borrow_mut() = key.to_vec();
        self.tokens.borrow_mut().clear();
    }

    /// An address as a run file stores it, in a table or an event's text:
    /// the one place that decides. A token, unless `ip` is a Valve relay's
    /// (the built-in list).
    pub fn addr_text(&self, ip: Ipv4Addr) -> String {
        if WRITES == Addresses::Clear || crate::valve::is_relay_address(ip) {
            return ip.to_string();
        }
        let mut tokens = self.tokens.borrow_mut();
        if let Some(t) = tokens.get(&ip) {
            return t.clone();
        }
        if tokens.len() >= TOKEN_CACHE_MAX {
            tokens.clear();
        }
        let h = crate::netclass::ip_hash_with(&self.addr_key.borrow(), ip);
        let t = format!("{TOKEN_PREFIX}{}", crate::history::hex(&h));
        tokens.insert(ip, t.clone());
        t
    }

    /// An endpoint as a run file stores it: [`Store::addr_text`] and the
    /// port.
    pub fn ep_text(&self, ep: SocketAddrV4) -> String {
        format!("{}:{}", self.addr_text(*ep.ip()), ep.port())
    }

    /// [`Store::ep_text`] of an optional endpoint, `-` for none.
    pub fn opt_ep_text(&self, ep: Option<SocketAddrV4>) -> String {
        ep.map_or_else(|| "-".into(), |e| self.ep_text(e))
    }

    /// Start a batch of writes ([`Batch`]): everything written until it is
    /// dropped (or committed) goes to disk as one transaction. Readers in
    /// other processes (`ds3sm-cli summary` on a live run) see each batch whole,
    /// once committed.
    pub fn batch(&self) -> Result<Batch<'_>> {
        if !self.conn.is_autocommit() {
            return Ok(Batch { conn: None });
        }
        // Immediate, as in `open`: a batch reads before it writes.
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        Ok(Batch {
            conn: Some(&self.conn),
        })
    }

    /// Store one key/value fact about the run.
    ///
    /// "Upsert" = insert, or update if the key already exists
    /// (`ON CONFLICT ... DO UPDATE`). `?1`, `?2` are *placeholders*: values are
    /// passed separately via `params![]`, never glued into the SQL text. This
    /// prevents SQL injection and quoting bugs. Always do it this way.
    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )?
            .execute(params![key, value])?;
        Ok(())
    }

    /// Record that a peer was seen at time `t_ns`.
    ///
    /// `COALESCE(excluded.persona, peer.persona)` keeps a previously known name
    /// if this time there is only `NULL` (Steam hadn't sent the name yet).
    /// SQLite stores integers as signed 64-bit, so `u64`/`i128` values are cast
    /// with `as i64`. Steam IDs and current timestamps fit comfortably.
    pub fn upsert_peer(&self, id: SteamId, persona: Option<&str>, t_ns: i128) -> Result<()> {
        let t = t_ns as i64;
        self.conn
            .prepare_cached(
                "INSERT INTO peer (steam_id, persona, first_seen_ns, last_seen_ns)
             VALUES (?1, ?2, ?3, ?3)
             ON CONFLICT(steam_id) DO UPDATE SET
               last_seen_ns = excluded.last_seen_ns,
               persona = COALESCE(excluded.persona, peer.persona)",
            )?
            .execute(params![id.0 as i64, persona, t])?;
        Ok(())
    }

    /// Append one `p2p_state` row. The monitor only calls this when the state
    /// actually changed, which keeps the file small.
    ///
    /// `s.remote.map(|a| self.addr_text(*a.ip()))` turns `Option<SocketAddrV4>`
    /// into `Option<String>`. rusqlite stores `None` as SQL `NULL`.
    pub fn insert_state(&self, t_ns: i128, id: SteamId, s: &P2PState) -> Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO p2p_state VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            )?
            .execute(params![
                t_ns as i64,
                id.0 as i64,
                s.active,
                s.connecting,
                s.error,
                s.using_relay,
                s.bytes_queued,
                s.packets_queued,
                s.remote.map(|a| self.addr_text(*a.ip())),
                s.remote.map(|a| a.port()),
            ])?;
        Ok(())
    }

    /// Log one steam.exe TCP event to a peer endpoint (TCP fallback
    /// only): kind is "send", "recv", "copy" or "retx", plus a send event's
    /// raw `startime`/`endtime` fields. Lets a capture check the kernel's
    /// event granularity and timing event by event.
    pub fn insert_tcp_seg(
        &self,
        t_ns: i128,
        remote: std::net::SocketAddrV4,
        kind: &str,
        size: u32,
        send_times: Option<(u32, u32)>,
    ) -> Result<()> {
        let mut q = self.conn.prepare_cached(
            "INSERT INTO tcp_seg (t_ns, remote_ip, remote_port, kind, size, send_start, send_end)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        q.execute(params![
            t_ns as i64,
            self.addr_text(*remote.ip()),
            remote.port(),
            kind,
            size,
            send_times.map(|s| s.0),
            send_times.map(|s| s.1),
        ])?;
        Ok(())
    }

    /// One reading of Windows' TCP statistics for a fallback connection
    /// (TCP fallback), in milliseconds and running counters, as read.
    #[cfg(windows)]
    pub fn insert_tcp_estats(
        &self,
        t_ns: i128,
        remote: std::net::SocketAddrV4,
        s: &crate::estats::PathStats,
    ) -> Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO tcp_estats VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            )?
            .execute(params![
                t_ns as i64,
                self.addr_text(*remote.ip()),
                remote.port(),
                s.sample_rtt,
                s.smoothed_rtt,
                s.rtt_var,
                s.min_rtt,
                s.max_rtt,
                s.sum_rtt,
                s.count_rtt,
                s.pkts_retrans,
                s.timeouts,
            ])?;
        Ok(())
    }

    /// Log one RTT sample. `id` is `Option` because ETW can time a packet to
    /// an endpoint that Steam hasn't (yet) reported as belonging to a peer.
    /// A size-and-timing sample (`etw_stun`) on an endpoint that had an exact
    /// one (`check_id`) in the last 5 s is the same exchange measured less
    /// precisely, and isn't written.
    pub fn insert_rtt(
        &self,
        id: Option<SteamId>,
        remote: std::net::SocketAddrV4,
        s: &RttSample,
    ) -> Result<()> {
        {
            let mut ex = self.last_exact.borrow_mut();
            match s.source {
                RttSource::CheckId => {
                    ex.insert(remote, s.t_ns);
                }
                RttSource::EtwStun
                    if ex
                        .get(&remote)
                        .is_some_and(|&t| (s.t_ns - t).abs() <= EXACT_COVERS_NS) =>
                {
                    return Ok(());
                }
                _ => {}
            }
        }
        self.conn
            .prepare_cached("INSERT INTO rtt VALUES (?1, ?2, ?3, ?4, ?5, ?6)")?
            .execute(params![
                s.t_ns as i64,
                id.map(|i| i.0 as i64),
                self.addr_text(*remote.ip()),
                remote.port(),
                s.rtt_ms,
                s.source.as_str(),
            ])?;
        Ok(())
    }

    /// Store (or replace) a location estimate for a peer or its relay: the
    /// country, radius, distance and bound; a city and coordinates only for a
    /// Valve relay site (Valve's published place).
    pub fn upsert_geo(&self, id: SteamId, subject: GeoSubject, g: &GeoRow<'_>) -> Result<()> {
        let precise =
            WRITES == Addresses::Clear || (subject == GeoSubject::Relay && g.site.is_some());
        let keep = |x: Option<f64>| x.filter(|_| precise);
        self.conn
            .prepare_cached(
                "INSERT OR REPLACE INTO geo (steam_id, country, city, lat, lon, accuracy_km,
                 distance_km, fiber_bound_ms, subject, site)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            )?
            .execute(params![
                id.0 as i64,
                g.country,
                g.city.filter(|_| precise),
                keep(g.lat),
                keep(g.lon),
                g.accuracy_km,
                g.distance_km,
                g.fiber_bound_ms,
                subject.as_str(),
                g.site,
            ])?;
        Ok(())
    }

    /// A sighting for the location lookup (`playerip.rs`); `t_ns` is when it
    /// was first seen.
    pub fn insert_player_seen(
        &self,
        t_ns: i128,
        ep: std::net::SocketAddrV4,
        source: &str,
    ) -> Result<()> {
        self.conn
            .prepare_cached("INSERT INTO player_seen VALUES (?1, ?2, ?3, ?4)")?
            .execute(params![
                t_ns as i64,
                self.addr_text(*ep.ip()),
                ep.port(),
                source
            ])?;
        Ok(())
    }

    /// A player's link for the location lookup (`playerip.rs`).
    pub fn insert_player_link(
        &self,
        t_ns: i128,
        id: SteamId,
        ip: Ipv4Addr,
        source: &str,
        by_timing: bool,
    ) -> Result<()> {
        self.conn
            .prepare_cached("INSERT INTO player_link VALUES (?1, ?2, ?3, ?4, ?5)")?
            .execute(params![
                t_ns as i64,
                id.0 as i64,
                self.addr_text(ip),
                source,
                by_timing
            ])?;
        Ok(())
    }

    /// Remove a location row (used when an address first taken for the
    /// player turns out to be a relay).
    pub fn delete_geo(&self, id: SteamId, subject: GeoSubject) -> Result<()> {
        self.conn
            .prepare_cached("DELETE FROM geo WHERE steam_id = ?1 AND subject = ?2")?
            .execute(params![id.0 as i64, subject.as_str()])?;
        Ok(())
    }

    /// The raw connection, so other modules' tests can check what was logged.
    #[cfg(test)]
    pub fn conn_for_tests(&self) -> &Connection {
        &self.conn
    }

    /// Forget the write-policy state of endpoints the monitor no longer
    /// follows (idle for minutes, `monitor::prune_idle`), so it doesn't grow
    /// with every endpoint seen in a long run. A later row for one of them
    /// is simply written.
    pub fn forget_endpoints(&self, gone: &std::collections::HashSet<SocketAddrV4>) {
        if gone.is_empty() {
            return;
        }
        self.last_traffic
            .borrow_mut()
            .retain(|(ep, _), _| !gone.contains(ep));
        self.last_exact
            .borrow_mut()
            .retain(|ep, _| !gone.contains(ep));
    }

    /// Log one endpoint's traffic snapshot, only if its counters (or its
    /// owner) changed since the last row for it: the counters are running
    /// totals, so a skipped row loses nothing. Each role of an endpoint is
    /// followed on its own.
    pub fn insert_traffic(&self, r: &TrafficRow) -> Result<()> {
        let key = (r.pkts_in, r.pkts_out, r.steam_id);
        if self
            .last_traffic
            .borrow_mut()
            .insert((r.remote, r.role), key)
            == Some(key)
        {
            return Ok(());
        }
        let mut q = self.conn.prepare_cached(
            "INSERT INTO traffic (t_ns, steam_id, remote_ip, remote_port, role, pps_in, pps_out,
                 pkts_in, pkts_out, bytes_in, bytes_out, payload_in, payload_out, max_gap_in_ms,
                 jit_in_ms, stream_in_size, period_in_ms, jit_out_ms, stream_out_size, period_out_ms,
                 stun_req, stun_matched, stun_lost)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                     ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23)",
        )?;
        q.execute(params![
            r.t_ns as i64,
            r.steam_id.map(|i| i.0 as i64),
            self.addr_text(*r.remote.ip()),
            r.remote.port(),
            r.role,
            r.pps_in,
            r.pps_out,
            r.pkts_in as i64,
            r.pkts_out as i64,
            r.bytes_in as i64,
            r.bytes_out as i64,
            r.payload.map(|p| p.0 as i64),
            r.payload.map(|p| p.1 as i64),
            r.max_gap_in_ms,
            r.jit_in.map(|j| j.jitter_ms),
            r.jit_in.map(|j| j.size),
            r.jit_in.map(|j| j.period_ms),
            r.jit_out.map(|j| j.jitter_ms),
            r.jit_out.map(|j| j.size),
            r.jit_out.map(|j| j.period_ms),
            r.stun.requests as i64,
            r.stun.matched as i64,
            r.stun.lost_requests as i64,
        ])?;
        Ok(())
    }

    /// One E8 overhead sample: ds3sm's own CPU time and memory, the
    /// system's CPU time (all running totals, so any interval can be
    /// computed afterwards), Packet Monitor's packet events so far, and the
    /// relay header reader's state (on, off, paused).
    pub fn insert_overhead(
        &self,
        t_ns: i128,
        me: Option<crate::win::SelfUsage>,
        sys: Option<(f64, f64, f64)>,
        pktmon_events: u64,
        header_reading: &str,
    ) -> Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO overhead VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            )?
            .execute(params![
                t_ns as i64,
                me.map(|m| m.user_ms),
                me.map(|m| m.kernel_ms),
                me.map(|m| m.working_set as i64),
                me.map(|m| m.private as i64),
                sys.map(|s| s.0),
                sys.map(|s| s.1),
                sys.map(|s| s.2),
                pktmon_events as i64,
                header_reading,
            ])?;
        Ok(())
    }

    /// One game snapshot of a session slot (`gameview.rs`), with the
    /// account the game's connection list names for it, if any.
    #[cfg(all(windows, feature = "game"))]
    pub fn insert_game_player(
        &self,
        t_ns: i128,
        p: &crate::game::SessionPlayer,
        identity: &str,
        conn_id: Option<SteamId>,
    ) -> Result<()> {
        let d = &p.data;
        let a = &d.attributes;
        let e = &d.equipment;
        let attrs = ids(&[
            a.vigor,
            a.attunement,
            a.endurance,
            a.vitality,
            a.strength,
            a.dexterity,
            a.intelligence,
            a.faith,
            a.luck,
        ]);
        self.conn
            .prepare_cached(
                "INSERT INTO game_player VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12,
             ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24)",
            )?
            .execute(params![
                t_ns as i64,
                p.slot as i64,
                d.steam_id.map(|s| s.0 as i64),
                d.steam_id_text,
                d.name,
                identity,
                p.character_type,
                p.team_type,
                d.invade_type,
                d.covenant,
                d.soul_level,
                d.reinforce_lv,
                d.max_hp,
                d.max_fp,
                d.max_stamina,
                attrs,
                d.gender,
                d.nat_type,
                ids(&e.right_hand),
                ids(&e.left_hand),
                ids(&[e.head, e.chest, e.arms, e.legs]),
                ids(&e.rings),
                e.covenant_item,
                conn_id.map(|s| s.0 as i64),
            ])?;
        Ok(())
    }

    /// One Recently Played With entry, first seen this run (`gameview.rs`).
    #[cfg(all(windows, feature = "game"))]
    pub fn insert_game_recent(&self, t_ns: i128, d: &crate::game::PlayerData) -> Result<()> {
        self.conn
            .prepare_cached("INSERT INTO game_recent VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)")?
            .execute(params![
                t_ns as i64,
                d.steam_id.map(|s| s.0 as i64),
                d.steam_id_text,
                d.name,
                d.soul_level,
                d.covenant,
                d.nat_type,
            ])?;
        Ok(())
    }

    /// One 10 s baseline summary for a target (`baseline.rs`).
    pub fn insert_baseline(
        &self,
        t_ns: i128,
        target: &str,
        sent: usize,
        lost: usize,
        median_ms: Option<f64>,
        max_ms: Option<f64>,
    ) -> Result<()> {
        self.conn
            .prepare_cached("INSERT INTO baseline VALUES (?1, ?2, ?3, ?4, ?5, ?6)")?
            .execute(params![
                t_ns as i64,
                target,
                sent as i64,
                lost as i64,
                median_ms,
                max_ms
            ])?;
        Ok(())
    }

    /// Append a free-form event (e.g. "game_pid", "peer_left", "stop").
    pub fn event(&self, t_ns: i128, kind: &str, detail: &str) -> Result<()> {
        self.conn
            .prepare_cached("INSERT INTO event VALUES (?1, ?2, ?3)")?
            .execute(params![t_ns as i64, kind, detail])?;
        Ok(())
    }

    /// Write anonymized CSVs (`rtt.csv`, `state.csv`, `peers.csv`,
    /// `traffic.csv`) into `out_dir`.
    // Export works the same way for every file:
    //   1. create a CSV writer and write the header row;
    //   2. `prepare` a SELECT, then loop over the rows with `while let Some(r)`;
    //   3. replace identifiers (pseudonym, /24 network) before writing each row;
    //   4. `flush()` so everything reaches the disk.
    // `r.get::<_, i64>(2)?` reads column 2 as an `i64`. The `_` lets the compiler
    // infer the index type.
    pub fn export_anonymized(&self, out_dir: &Path, salt: &str, run_label: &str) -> Result<()> {
        std::fs::create_dir_all(out_dir)?;

        let mut w = csv::Writer::from_path(out_dir.join("rtt.csv"))?;
        w.write_record(["run", "t_ns", "peer", "remote_net", "rtt_ms", "source"])?;
        let mut q = self
            .conn
            .prepare("SELECT t_ns, steam_id, remote_ip, rtt_ms, source FROM rtt ORDER BY t_ns")?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let t: i64 = r.get(0)?;
            let sid: Option<i64> = r.get(1)?;
            let ip: String = r.get(2)?;
            let rtt: f64 = r.get(3)?;
            let src: String = r.get(4)?;
            w.write_record([
                run_label.to_string(),
                t.to_string(),
                sid.map(|s| anon::pseudonym(salt, s as u64))
                    .unwrap_or_default(),
                net_of(&ip),
                format!("{rtt:.3}"),
                src,
            ])?;
        }
        w.flush()?;

        let mut w = csv::Writer::from_path(out_dir.join("state.csv"))?;
        w.write_record([
            "run",
            "t_ns",
            "peer",
            "active",
            "connecting",
            "error",
            "using_relay",
            "remote_net",
        ])?;
        let mut q = self.conn.prepare(
            "SELECT t_ns, steam_id, active, connecting, error, using_relay, remote_ip
             FROM p2p_state ORDER BY t_ns",
        )?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let t: i64 = r.get(0)?;
            let sid: i64 = r.get(1)?;
            let ip: Option<String> = r.get(6)?;
            w.write_record([
                run_label.to_string(),
                t.to_string(),
                anon::pseudonym(salt, sid as u64),
                r.get::<_, i64>(2)?.to_string(),
                r.get::<_, i64>(3)?.to_string(),
                r.get::<_, i64>(4)?.to_string(),
                r.get::<_, i64>(5)?.to_string(),
                ip.as_deref().map(net_of).unwrap_or_default(),
            ])?;
        }
        w.flush()?;

        // Location is coarsened to country plus distance rounded to 50 km;
        // the fiber bound follows the rounded distance (at full precision it
        // would give the exact distance back). The relay's site and country aren't personal (they're Valve's), so
        // they're exported as-is next to the player's coarsened location.
        let mut w = csv::Writer::from_path(out_dir.join("peers.csv"))?;
        w.write_record([
            "run",
            "peer",
            "country",
            "distance_km_50",
            "fiber_bound_ms",
            "first_seen_ns",
            "last_seen_ns",
            "relay_site",
            "relay_country",
        ])?;
        let mut q = self.conn.prepare(
            "SELECT p.steam_id, g.country, g.distance_km, g.fiber_bound_ms,
                    p.first_seen_ns, p.last_seen_ns, r.site, r.country
             FROM peer p
             LEFT JOIN geo g ON g.steam_id = p.steam_id AND g.subject = 'peer'
             LEFT JOIN geo r ON r.steam_id = p.steam_id AND r.subject = 'relay'",
        )?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let sid: i64 = r.get(0)?;
            let country: Option<String> = r.get(1)?;
            let dist: Option<f64> = r.get(2)?;
            let dist = dist.map(|d| (d / 50.0).round() * 50.0);
            let bound: Option<f64> = r.get(3)?;
            let bound = bound.and(dist).map(crate::geo::fiber_rtt_lower_bound_ms);
            let site: Option<String> = r.get(6)?;
            let rcountry: Option<String> = r.get(7)?;
            w.write_record([
                run_label.to_string(),
                anon::pseudonym(salt, sid as u64),
                country.unwrap_or_default(),
                dist.map(|d| format!("{d:.0}")).unwrap_or_default(),
                bound.map(|b| format!("{b:.2}")).unwrap_or_default(),
                r.get::<_, i64>(4)?.to_string(),
                r.get::<_, i64>(5)?.to_string(),
                site.unwrap_or_default(),
                rcountry.unwrap_or_default(),
            ])?;
        }
        w.flush()?;

        let mut w = csv::Writer::from_path(out_dir.join("traffic.csv"))?;
        w.write_record([
            "run",
            "t_ns",
            "peer",
            "remote_net",
            "role",
            "pps_in",
            "pps_out",
            "pkts_in",
            "pkts_out",
            "bytes_in",
            "bytes_out",
            "payload_in",
            "payload_out",
            "max_gap_in_ms",
            "jit_in_ms",
            "stream_in_size",
            "period_in_ms",
            "jit_out_ms",
            "stream_out_size",
            "period_out_ms",
            "stun_req",
            "stun_matched",
            "stun_lost",
        ])?;
        let mut q = self.conn.prepare(
            "SELECT t_ns, steam_id, remote_ip, role, pps_in, pps_out, pkts_in, pkts_out,
                    bytes_in, bytes_out, payload_in, payload_out, max_gap_in_ms,
                    jit_in_ms, stream_in_size, period_in_ms, jit_out_ms, stream_out_size, period_out_ms,
                    stun_req, stun_matched, stun_lost
             FROM traffic ORDER BY t_ns",
        )?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let sid: Option<i64> = r.get(1)?;
            let ip: String = r.get(2)?;
            let opt_i = |v: Option<i64>| v.map(|x| x.to_string()).unwrap_or_default();
            let opt_f = |v: Option<f64>| v.map(|x| format!("{x:.3}")).unwrap_or_default();
            w.write_record([
                run_label.to_string(),
                r.get::<_, i64>(0)?.to_string(),
                sid.map(|s| anon::pseudonym(salt, s as u64))
                    .unwrap_or_default(),
                net_of(&ip),
                r.get::<_, String>(3)?,
                format!("{:.2}", r.get::<_, f64>(4)?),
                format!("{:.2}", r.get::<_, f64>(5)?),
                r.get::<_, i64>(6)?.to_string(),
                r.get::<_, i64>(7)?.to_string(),
                r.get::<_, i64>(8)?.to_string(),
                r.get::<_, i64>(9)?.to_string(),
                opt_i(r.get(10)?),
                opt_i(r.get(11)?),
                format!("{:.1}", r.get::<_, f64>(12)?),
                opt_f(r.get(13)?),
                opt_i(r.get(14)?),
                opt_f(r.get(15)?),
                opt_f(r.get(16)?),
                opt_i(r.get(17)?),
                opt_f(r.get(18)?),
                opt_i(r.get(19)?),
                opt_i(r.get(20)?),
                opt_i(r.get(21)?),
            ])?;
        }
        w.flush()?;
        Ok(())
    }
}

/// Run databases from before relay geo (tool 0.1.0 up to E2) have a `geo`
/// table keyed by Steam ID alone. If this is one, rename it to `geo_v1` so
/// the schema can create the new table; `open` then copies the old rows in
/// as `subject = 'peer'`. Returns whether it renamed anything.
fn rename_old_geo(conn: &Connection) -> Result<bool> {
    let cols: Vec<String> = conn
        .prepare("SELECT name FROM pragma_table_info('geo')")?
        .query_map([], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    if cols.is_empty() || cols.iter().any(|c| c == "subject") {
        return Ok(false);
    }
    conn.execute_batch("ALTER TABLE geo RENAME TO geo_v1;")?;
    Ok(true)
}

/// Whether the database has a table named `name`.
fn table_exists(conn: &Connection, name: &str) -> Result<bool> {
    let n: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [name],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

/// `tcp_seg` gained the send-timing columns after the first TCP-fallback runs.
fn add_tcp_seg_columns(conn: &Connection) -> Result<()> {
    let cols: Vec<String> = conn
        .prepare("SELECT name FROM pragma_table_info('tcp_seg')")?
        .query_map([], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    for name in ["send_start", "send_end"] {
        if !cols.iter().any(|c| c == name) {
            conn.execute_batch(&format!("ALTER TABLE tcp_seg ADD COLUMN {name} INTEGER;"))?;
        }
    }
    Ok(())
}

/// Run databases from before stream jitter (or the STUN counters) have a
/// `traffic` table without those columns; add them (NULL for old rows).
fn add_traffic_columns(conn: &Connection) -> Result<()> {
    let cols: Vec<String> = conn
        .prepare("SELECT name FROM pragma_table_info('traffic')")?
        .query_map([], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    for (name, ty) in [
        ("jit_in_ms", "REAL"),
        ("stream_in_size", "INTEGER"),
        ("period_in_ms", "REAL"),
        ("jit_out_ms", "REAL"),
        ("stream_out_size", "INTEGER"),
        ("period_out_ms", "REAL"),
        ("stun_req", "INTEGER"),
        ("stun_matched", "INTEGER"),
        ("stun_lost", "INTEGER"),
    ] {
        if !cols.iter().any(|c| c == name) {
            conn.execute_batch(&format!("ALTER TABLE traffic ADD COLUMN {name} {ty};"))?;
        }
    }
    Ok(())
}

/// Convert a stored IP string into its /24 network, or "?" if it doesn't parse
/// (a token, [`Store::addr_text`]).
/// `.parse::<Ipv4Addr>()` uses the standard library's `FromStr` for addresses.
fn net_of(ip: &str) -> String {
    ip.parse::<Ipv4Addr>()
        .map(anon::ip_prefix24)
        .unwrap_or_else(|_| "?".into())
}

/// Run databases from before the connection list have a `game_player`
/// table without `conn_steam_id`; add it (NULL for old rows, and last, as
/// in a new file, so the insert's column order holds for both).
fn add_game_player_columns(conn: &Connection) -> Result<()> {
    let cols: Vec<String> = conn
        .prepare("SELECT name FROM pragma_table_info('game_player')")?
        .query_map([], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    if !cols.iter().any(|c| c == "conn_steam_id") {
        conn.execute_batch("ALTER TABLE game_player ADD COLUMN conn_steam_id INTEGER;")?;
    }
    Ok(())
}

/// Comma-separated numbers, for compact item and attribute lists.
#[cfg(all(windows, feature = "game"))]
fn ids(v: &[u32]) -> String {
    v.iter().map(u32::to_string).collect::<Vec<_>>().join(",")
}

// ---------------------------------------------------------------------------
// Unit tests: what is written, schema migrations, and the export's privacy
// guarantees (`roundtrip_and_export_hides_identifiers` builds a tiny database
// with a known Steam ID, IP and name, exports it, and checks none of them
// leak).
// ---------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::RttSource;
    use std::net::SocketAddrV4;

    #[test]
    fn overhead_rows_keep_running_totals() {
        let dir = std::env::temp_dir().join(format!("ds3sm-overhead-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let s = Store::open(&dir.join("run.sqlite")).unwrap();
        let me = crate::win::SelfUsage {
            user_ms: 120.0,
            kernel_ms: 30.0,
            working_set: 20 << 20,
            private: 12 << 20,
        };
        s.insert_overhead(1, Some(me), Some((900.0, 1000.0, 400.0)), 5000, "on")
            .unwrap();
        s.insert_overhead(2, None, None, 0, "off").unwrap();
        let rows: Vec<(f64, i64, i64, String)> = s
            .conn
            .prepare("SELECT coalesce(cpu_user_ms, -1), coalesce(private_bytes, -1), pktmon_events, header_reading FROM overhead ORDER BY t_ns")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(rows[0], (120.0, 12 << 20, 5000, "on".into()));
        assert_eq!(
            rows[1],
            (-1.0, -1, 0, "off".into()),
            "missing counters stay NULL"
        );
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn repeats_are_not_written() {
        let dir = std::env::temp_dir().join(format!("ds3sm-policy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let s = Store::open(&dir.join("run.sqlite")).unwrap();
        let ep = SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 9), 4380);
        let count = |t: &str| -> i64 {
            s.conn
                .query_row(&format!("SELECT count(*) FROM {t}"), [], |r| r.get(0))
                .unwrap()
        };
        // An exact sample makes the size-and-timing twin redundant; once
        // exact samples stop for 5 s, size-and-timing ones are kept again.
        let rtt = |t: i128, src| RttSample {
            t_ns: t,
            rtt_ms: 50.0,
            source: src,
        };
        s.insert_rtt(None, ep, &rtt(1_000_000_000, RttSource::CheckId))
            .unwrap();
        s.insert_rtt(None, ep, &rtt(1_002_000_000, RttSource::EtwStun))
            .unwrap();
        assert_eq!(count("rtt"), 1);
        s.insert_rtt(None, ep, &rtt(9_000_000_000, RttSource::EtwStun))
            .unwrap();
        assert_eq!(count("rtt"), 2);
        // Traffic: unchanged counters are skipped, a change is written.
        let mut row = TrafficRow {
            t_ns: 1,
            steam_id: None,
            remote: ep,
            role: "game",
            pps_in: 0.0,
            pps_out: 0.0,
            pkts_in: 5,
            pkts_out: 5,
            bytes_in: 0,
            bytes_out: 0,
            payload: None,
            max_gap_in_ms: 0.0,
            jit_in: None,
            jit_out: None,
            stun: Default::default(),
        };
        s.insert_traffic(&row).unwrap();
        row.t_ns = 2;
        s.insert_traffic(&row).unwrap();
        assert_eq!(count("traffic"), 1);
        row.pkts_in = 6;
        s.insert_traffic(&row).unwrap();
        assert_eq!(count("traffic"), 2);
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every table and event text gets an address through `addr_text`, as
    /// `WRITES` says: a token is the same for the same address and key and
    /// never the address; a Valve relay's address stays. The marker says
    /// which; with tokens, places have no city or coordinates.
    #[test]
    fn addresses_are_stored_as_the_build_says() {
        let dir = std::env::temp_dir().join(format!("ds3sm-addrs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let s = Store::open(&dir.join("run.sqlite")).unwrap();
        assert_eq!(
            Addresses::of(&s.conn),
            Addresses::Clear,
            "no marker: older run"
        );
        s.mark_addresses().unwrap();
        assert_eq!(Addresses::of(&s.conn), WRITES);
        let player = Ipv4Addr::new(203, 0, 113, 9);
        let ep = SocketAddrV4::new(player, 50000);
        // A Valve relay address, as in valve.rs's tests.
        let relay = Ipv4Addr::new(205, 196, 6, 1);
        let id = SteamId(76561198000000001);
        s.insert_rtt(
            Some(id),
            ep,
            &RttSample {
                t_ns: 1,
                rtt_ms: 40.0,
                source: RttSource::CheckId,
            },
        )
        .unwrap();
        s.insert_player_link(2, id, player, "steam", false).unwrap();
        s.insert_player_seen(3, SocketAddrV4::new(relay, 27015), "direct")
            .unwrap();
        let rtt_ip: String = s
            .conn
            .query_row("SELECT remote_ip FROM rtt", [], |r| r.get(0))
            .unwrap();
        let link_ip: String = s
            .conn
            .query_row("SELECT ip FROM player_link", [], |r| r.get(0))
            .unwrap();
        let seen_ip: String = s
            .conn
            .query_row("SELECT ip FROM player_seen", [], |r| r.get(0))
            .unwrap();
        assert_eq!(seen_ip, relay.to_string(), "a Valve relay stays");
        assert_eq!(rtt_ip, link_ip, "one address, one text: rows still join");
        assert_eq!(s.ep_text(ep), format!("{rtt_ip}:50000"));
        assert_eq!(s.opt_ep_text(None), "-");
        match WRITES {
            Addresses::Clear => assert_eq!(rtt_ip, "203.0.113.9"),
            Addresses::Hashed => {
                assert!(rtt_ip.starts_with(TOKEN_PREFIX) && rtt_ip.len() == 2 + 32);
                assert!(!rtt_ip.contains("203.0.113"));
                // The install's key replaces the run's random one; the
                // token is then the player history's address hash.
                let key = b"install salt";
                s.set_address_key(key);
                let t = s.addr_text(player);
                assert_ne!(t, rtt_ip);
                let h = crate::netclass::ip_hash_with(key, player);
                assert_eq!(t, format!("h:{}", crate::history::hex(&h)));
                assert_eq!(s.addr_text(player), t, "stable");
                assert_ne!(s.addr_text(Ipv4Addr::new(203, 0, 113, 10)), t);
            }
        }
        // Places: the player's city and coordinates only without tokens; a
        // relay site's always (Valve's published place).
        let geo = |site| GeoRow {
            country: Some("FR"),
            city: Some("Paris"),
            lat: Some(48.9),
            lon: Some(2.4),
            accuracy_km: Some(20),
            distance_km: Some(100.0),
            fiber_bound_ms: Some(1.0),
            site,
        };
        s.upsert_geo(id, GeoSubject::Peer, &geo(None)).unwrap();
        s.upsert_geo(id, GeoSubject::Relay, &geo(Some("par")))
            .unwrap();
        let row = |subject: &str| -> (
            String,
            Option<String>,
            Option<f64>,
            Option<f64>,
            Option<f64>,
        ) {
            s.conn
                .query_row(
                    "SELECT country, city, lat, lon, distance_km FROM geo WHERE subject = ?1",
                    [subject],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .unwrap()
        };
        let clear = WRITES == Addresses::Clear;
        let peer = row("peer");
        assert_eq!(peer.0, "FR");
        assert_eq!(peer.1.is_some(), clear);
        assert_eq!((peer.2.is_some(), peer.3.is_some()), (clear, clear));
        assert_eq!(peer.4, Some(100.0), "the distance stays");
        let r = row("relay");
        assert_eq!(
            (r.1.as_deref(), r.2, r.3),
            (Some("Paris"), Some(48.9), Some(2.4))
        );
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "game")]
    #[test]
    fn game_snapshots_are_stored_compactly() {
        use crate::game::{PlayerData, SessionPlayer};
        let dir = std::env::temp_dir().join(format!("ds3sm-game-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let s = Store::open(&dir.join("run.sqlite")).unwrap();
        let mut d = PlayerData {
            name: "Knight".into(),
            steam_id: Some(SteamId(76561198000000001)),
            steam_id_text: "0110000100000001".into(),
            soul_level: 120,
            ..Default::default()
        };
        d.attributes.vigor = 40;
        d.equipment.right_hand = [1, 2, 3];
        let p = SessionPlayer {
            slot: 2,
            character_type: 1,
            team_type: 2,
            data: d.clone(),
            net_handle: Some(7),
        };
        s.insert_game_player(5, &p, "ok", None).unwrap();
        s.insert_game_player(6, &p, "ok", Some(SteamId(76561198000000002)))
            .unwrap();
        let conn: Vec<Option<i64>> = s
            .conn
            .prepare("SELECT conn_steam_id FROM game_player ORDER BY t_ns")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(conn, [None, Some(76561198000000002)]);
        s.insert_game_recent(6, &d).unwrap();
        let (slot, sid, attrs, rh, idt): (i64, i64, String, String, String) = s
            .conn
            .query_row(
                "SELECT slot, steam_id, attributes, right_hand, identity FROM game_player WHERE t_ns = 5",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(
            (slot, sid, attrs.as_str(), rh.as_str(), idt.as_str()),
            (2, 76561198000000001, "40,0,0,0,0,0,0,0,0", "1,2,3", "ok")
        );
        let n: i64 = s
            .conn
            .query_row(
                "SELECT count(*) FROM game_recent WHERE name = 'Knight'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1);
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn roundtrip_and_export_hides_identifiers() {
        let dir = std::env::temp_dir().join(format!("ds3sm-test-{}", std::process::id()));
        let db = dir.join("run.sqlite");
        let _ = std::fs::remove_dir_all(&dir);
        let s = Store::open(&db).unwrap();
        let id = SteamId(76561198000000001);
        let remote = SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 9), 50000);
        s.upsert_peer(id, Some("Solaire"), 1).unwrap();
        s.insert_state(
            2,
            id,
            &P2PState {
                active: true,
                connecting: false,
                error: 0,
                using_relay: false,
                bytes_queued: 0,
                packets_queued: 0,
                remote: Some(remote),
            },
        )
        .unwrap();
        s.insert_rtt(
            Some(id),
            remote,
            &RttSample {
                t_ns: 3,
                rtt_ms: 41.5,
                source: RttSource::EtwStun,
            },
        )
        .unwrap();
        let relay = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 148), 4380);
        s.insert_traffic(&TrafficRow {
            t_ns: 4,
            steam_id: Some(id),
            remote: relay,
            role: "relay_wrapped",
            pps_in: 18.0,
            pps_out: 2.0,
            pkts_in: 10,
            pkts_out: 2,
            bytes_in: 1290,
            bytes_out: 264,
            payload: Some((850, 136)),
            max_gap_in_ms: 120.0,
            jit_in: Some(StreamStats {
                jitter_ms: 2.6789,
                size: 129,
                period_ms: 83.333,
            }),
            jit_out: None,
            stun: EndpointCounters {
                requests: 12,
                matched: 11,
                lost_requests: 1,
                ..Default::default()
            },
        })
        .unwrap();
        let geo = |site, distance_km: Option<f64>| GeoRow {
            country: Some("DE"),
            city: Some("Frankfurt"),
            lat: Some(50.1),
            lon: Some(8.7),
            accuracy_km: None,
            distance_km,
            fiber_bound_ms: distance_km.map(crate::geo::fiber_rtt_lower_bound_ms),
            site,
        };
        s.upsert_geo(id, GeoSubject::Peer, &geo(None, Some(1234.0)))
            .unwrap();
        s.upsert_geo(id, GeoSubject::Relay, &geo(Some("fra"), None))
            .unwrap();
        let out = dir.join("export");
        s.export_anonymized(&out, "salt", "r1").unwrap();
        let all = ["rtt.csv", "state.csv", "peers.csv", "traffic.csv"]
            .iter()
            .map(|f| std::fs::read_to_string(out.join(f)).unwrap())
            .collect::<String>();
        // A token has no network to export: "?".
        let clear = WRITES == Addresses::Clear;
        assert_eq!(all.contains("203.0.113.0/24"), clear);
        assert!(all.contains("41.500"));
        assert!(!all.contains("203.0.113.9"));
        assert!(!all.contains("76561198000000001"));
        assert!(!all.contains("Solaire"));
        assert!(!all.contains(TOKEN_PREFIX));
        // Traffic rows: /24 only, with the payload estimate.
        assert_eq!(all.contains("198.51.100.0/24,relay_wrapped"), clear);
        assert_eq!(all.contains(",?,relay_wrapped"), !clear);
        assert!(!all.contains("198.51.100.148"));
        assert!(all.contains(",850,136,"));
        assert!(all.contains(",2.679,129,83.333,,,,12,11,1"));
        // Peer and relay rows both kept; one peers.csv line carries both.
        let peers = std::fs::read_to_string(out.join("peers.csv")).unwrap();
        assert_eq!(peers.lines().count(), 2);
        assert!(peers.contains(",fra,DE"));
        // The distance is rounded to 50 km, and the bound follows the rounded
        // distance, so it can't give the exact one back.
        let bound = |km| format!("{:.2}", crate::geo::fiber_rtt_lower_bound_ms(km));
        assert!(
            peers.contains(&format!(",DE,1250,{},", bound(1250.0))),
            "{peers}"
        );
        assert!(!peers.contains(&bound(1234.0)), "{peers}");
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A run file from before relay geo opens, keeps its peer location, and
    /// can then store a relay location as well.
    #[test]
    fn old_geo_table_is_migrated() {
        let dir = std::env::temp_dir().join(format!("ds3sm-mig-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("old.sqlite");
        {
            let c = Connection::open(&db).unwrap();
            c.execute_batch(
                "CREATE TABLE geo (steam_id INTEGER PRIMARY KEY, country TEXT, city TEXT,
                   lat REAL, lon REAL, accuracy_km INTEGER, distance_km REAL, fiber_bound_ms REAL);
                 INSERT INTO geo VALUES (7, 'CA', 'X', 1.0, 2.0, 5, 10.0, 0.1);",
            )
            .unwrap();
        }
        let s = Store::open(&db).unwrap();
        s.upsert_geo(
            SteamId(7),
            GeoSubject::Relay,
            &GeoRow {
                country: Some("US"),
                city: None,
                lat: None,
                lon: None,
                accuracy_km: None,
                distance_km: None,
                fiber_bound_ms: None,
                site: Some("sea"),
            },
        )
        .unwrap();
        let rows: Vec<(String, String)> = s
            .conn
            .prepare("SELECT subject, country FROM geo ORDER BY subject")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![("peer".into(), "CA".into()), ("relay".into(), "US".into())]
        );
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A run file from the first TCP-fallback builds gains the send-timing
    /// columns and accepts rows with and without them.
    #[test]
    fn old_tcp_seg_table_gains_send_times() {
        let dir = std::env::temp_dir().join(format!("ds3sm-mig-tcp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("old.sqlite");
        {
            let c = Connection::open(&db).unwrap();
            c.execute_batch(
                "CREATE TABLE tcp_seg (t_ns INTEGER NOT NULL, remote_ip TEXT NOT NULL,
                   remote_port INTEGER NOT NULL, kind TEXT NOT NULL, size INTEGER NOT NULL);
                 INSERT INTO tcp_seg VALUES (1, '192.0.2.15', 49202, 'send', 99);",
            )
            .unwrap();
        }
        let s = Store::open(&db).unwrap();
        let ep = std::net::SocketAddrV4::new(std::net::Ipv4Addr::new(192, 0, 2, 15), 49202);
        s.insert_tcp_seg(2, ep, "send", 58, Some((10, 12))).unwrap();
        s.insert_tcp_seg(3, ep, "recv", 70, None).unwrap();
        let rows: Vec<(i64, Option<i64>, Option<i64>)> = s
            .conn
            .prepare("SELECT t_ns, send_start, send_end FROM tcp_seg ORDER BY t_ns")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![(1, None, None), (2, Some(10), Some(12)), (3, None, None)]
        );
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A run file from before stream jitter gains the jitter columns, keeps
    /// its rows (jitter NULL), and accepts new rows with jitter.
    #[test]
    fn old_traffic_table_gains_jitter_columns() {
        let dir = std::env::temp_dir().join(format!("ds3sm-mig-jit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("old.sqlite");
        {
            let c = Connection::open(&db).unwrap();
            c.execute_batch(
                "CREATE TABLE traffic (t_ns INTEGER NOT NULL, steam_id INTEGER,
                   remote_ip TEXT NOT NULL, remote_port INTEGER NOT NULL, role TEXT NOT NULL,
                   pps_in REAL NOT NULL, pps_out REAL NOT NULL, pkts_in INTEGER NOT NULL,
                   pkts_out INTEGER NOT NULL, bytes_in INTEGER NOT NULL, bytes_out INTEGER NOT NULL,
                   payload_in INTEGER, payload_out INTEGER, max_gap_in_ms REAL NOT NULL);
                 INSERT INTO traffic VALUES (1, 7, '192.0.2.1', 1, 'peer', 19.0, 37.0,
                   1, 1, 85, 97, NULL, NULL, 90.0);",
            )
            .unwrap();
        }
        let s = Store::open(&db).unwrap();
        let stream = |j| StreamStats {
            jitter_ms: j,
            size: 85,
            period_ms: 83.3,
        };
        s.insert_traffic(&TrafficRow {
            t_ns: 2,
            steam_id: Some(SteamId(7)),
            remote: std::net::SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 1),
            role: "peer",
            pps_in: 19.0,
            pps_out: 37.0,
            pkts_in: 2,
            pkts_out: 2,
            bytes_in: 170,
            bytes_out: 194,
            payload: None,
            max_gap_in_ms: 90.0,
            jit_in: Some(stream(0.4)),
            jit_out: Some(stream(0.1)),
            stun: EndpointCounters::default(),
        })
        .unwrap();
        let rows: Vec<(i64, Option<f64>, Option<f64>)> = s
            .conn
            .prepare("SELECT t_ns, jit_in_ms, jit_out_ms FROM traffic ORDER BY t_ns")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(rows, vec![(1, None, None), (2, Some(0.4), Some(0.1))]);
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn traffic_row(ep: SocketAddrV4, role: &'static str, pkts: u64) -> TrafficRow {
        TrafficRow {
            t_ns: 1,
            steam_id: Some(SteamId(7)),
            remote: ep,
            role,
            pps_in: 0.0,
            pps_out: 0.0,
            pkts_in: pkts,
            pkts_out: pkts,
            bytes_in: 0,
            bytes_out: 0,
            payload: None,
            max_gap_in_ms: 0.0,
            jit_in: None,
            jit_out: None,
            stun: Default::default(),
        }
    }

    /// One address logged under two roles (`peer` and `peer_tcp`): each
    /// role's repeats are skipped on their own, and neither hides the other.
    #[test]
    fn traffic_repeats_are_followed_per_role() {
        let dir = std::env::temp_dir().join(format!("ds3sm-roles-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let s = Store::open(&dir.join("run.sqlite")).unwrap();
        let ep = SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 9), 27015);
        let count = |role: &str| -> i64 {
            s.conn
                .query_row(
                    "SELECT count(*) FROM traffic WHERE role = ?1",
                    [role],
                    |r| r.get(0),
                )
                .unwrap()
        };
        for _ in 0..3 {
            s.insert_traffic(&traffic_row(ep, "peer", 5)).unwrap();
            s.insert_traffic(&traffic_row(ep, "peer_tcp", 9)).unwrap();
        }
        assert_eq!((count("peer"), count("peer_tcp")), (1, 1));
        s.insert_traffic(&traffic_row(ep, "peer", 6)).unwrap();
        s.insert_traffic(&traffic_row(ep, "peer_tcp", 9)).unwrap();
        assert_eq!((count("peer"), count("peer_tcp")), (2, 1));
        // A forgotten endpoint is written again.
        s.forget_endpoints(&[ep].into());
        s.insert_traffic(&traffic_row(ep, "peer_tcp", 9)).unwrap();
        assert_eq!(count("peer_tcp"), 2);
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A batch is one transaction: committed when dropped (also on an early
    /// return), a nested one does nothing, and other connections (another
    /// process's `ds3sm-cli summary`) see the rows once it ends.
    #[test]
    fn batches_commit_once_and_never_stay_open() {
        let dir = std::env::temp_dir().join(format!("ds3sm-batch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db = dir.join("run.sqlite");
        let s = Store::open(&db).unwrap();
        let reader = Connection::open(&db).unwrap();
        let events = || -> i64 {
            reader
                .query_row("SELECT count(*) FROM event", [], |r| r.get(0))
                .unwrap()
        };
        let sync: i64 = s
            .conn
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap();
        assert_eq!(sync, 1, "NORMAL");
        {
            let _b = s.batch().unwrap();
            s.event(1, "a", "").unwrap();
            {
                let inner = s.batch().unwrap();
                s.event(2, "b", "").unwrap();
                inner.commit().unwrap();
            }
            assert!(!s.conn.is_autocommit(), "the inner batch left it open");
            assert_eq!(events(), 0, "not visible before the commit");
        }
        assert!(s.conn.is_autocommit());
        assert_eq!(events(), 2);
        // An early `?` return still commits what was written.
        let early = |s: &Store| -> Result<()> {
            let _b = s.batch()?;
            s.event(3, "c", "")?;
            anyhow::bail!("stopped");
        };
        assert!(early(&s).is_err());
        assert!(s.conn.is_autocommit());
        assert_eq!(events(), 3);
        drop(s);
        drop(reader);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A batch and an open wait for another process's write lock instead
    /// of failing busy at once.
    #[test]
    fn a_batch_waits_for_another_writer() {
        let dir = std::env::temp_dir().join(format!("ds3sm-busy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db = dir.join("run.sqlite");
        let s = Store::open(&db).unwrap();
        let elsewhere = || {
            let other = Connection::open(&db).unwrap();
            other
                .execute_batch("BEGIN IMMEDIATE; INSERT INTO event VALUES (1, 'x', '');")
                .unwrap();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(200));
                other.execute_batch("COMMIT").unwrap();
            })
        };
        let other = elsewhere();
        {
            let _b = s.batch().unwrap();
            s.event(2, "y", "").unwrap();
        }
        other.join().unwrap();
        let other = elsewhere();
        let again = Store::open(&db).unwrap();
        other.join().unwrap();
        let n: i64 = again
            .conn
            .query_row("SELECT count(*) FROM event", [], |r| r.get(0))
            .unwrap();
        // Two rows from elsewhere, one from the batch.
        assert_eq!(n, 3);
        drop((s, again));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file an older build left mid-migration (renamed `geo_v1`, new `geo`
    /// already made) gets its old rows back on open; the per-player index
    /// for the summary is there.
    #[test]
    fn an_interrupted_geo_migration_is_finished() {
        let dir = std::env::temp_dir().join(format!("ds3sm-mig-half-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("half.sqlite");
        {
            let c = Connection::open(&db).unwrap();
            c.execute_batch(
                "CREATE TABLE geo_v1 (steam_id INTEGER PRIMARY KEY, country TEXT, city TEXT,
                   lat REAL, lon REAL, accuracy_km INTEGER, distance_km REAL, fiber_bound_ms REAL);
                 INSERT INTO geo_v1 VALUES (7, 'CA', 'X', 1.0, 2.0, 5, 10.0, 0.1);",
            )
            .unwrap();
            c.execute_batch(SCHEMA).unwrap();
        }
        let s = Store::open(&db).unwrap();
        let rows: Vec<(i64, String)> = s
            .conn
            .prepare("SELECT steam_id, subject FROM geo")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(rows, vec![(7, "peer".to_string())]);
        assert!(!table_exists(&s.conn, "geo_v1").unwrap());
        let idx: i64 = s
            .conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name = 'traffic_by_peer'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(idx, 1);
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A run file from before the connection list gains `conn_steam_id`
    /// (last, NULL for its rows) when a build opens it to write; its rows
    /// stay as they were.
    #[test]
    fn an_old_game_player_table_gains_the_connection_column() {
        let dir = std::env::temp_dir().join(format!("ds3sm-mig-conn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("old.sqlite");
        let old = GAME_SCHEMA
            .replace(",\n    conn_steam_id INTEGER\n", "\n")
            .replace(",\r\n    conn_steam_id INTEGER\r\n", "\r\n");
        assert!(!old.contains("conn_steam_id INTEGER"));
        {
            let c = Connection::open(&db).unwrap();
            c.execute_batch(&old).unwrap();
            c.execute_batch(
                "INSERT INTO game_player VALUES (1, 1, NULL, 'x', 'Knight', 'ok', 0, 0, 0, 0,
                   1, 0, 0, 0, 0, '', 0, 0, '', '', '', '', 0);",
            )
            .unwrap();
        }
        let s = Store::open(&db).unwrap();
        let cols: Vec<String> = s
            .conn
            .prepare("SELECT name FROM pragma_table_info('game_player')")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(cols.last().map(String::as_str), Some("conn_steam_id"));
        let row: (String, Option<i64>) = s
            .conn
            .query_row("SELECT name, conn_steam_id FROM game_player", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(row, ("Knight".to_string(), None));
        drop(s);
        // Opened again: nothing more to add.
        drop(Store::open(&db).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
