//! The `probe` and `monitor` commands: the glue that combines Steam session
//! state, ETW packet timing and GeoIP into a live table, logged to SQLite.
//!
//! # Data flow
//!
//! ```text
//!   Steam (steam.rs) ──► who, relay?, remote IP:port ─┐
//!                                                     ├─► join on IP:port ─► table + SQLite
//!   ETW (etw.rs) ──► packets ──► stun.rs ──► RTT ─────┘
//!                                    GeoIP (geo.rs) ──► country, distance, bound
//! ```
//!
//! # Structure
//!
//! `run()` owns all the state (maps, matcher, database). Helper functions
//! *borrow* just the pieces they need: `&mut` for what they change, `&` for
//! what they only read. A helper's signature therefore tells you exactly what
//! it can touch.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddrV4};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

use crate::MonitorArgs;
use crate::baseline::{self, Prober, Recent, Target as ProbeTarget, Verdict};
use crate::config;
use crate::enforce::{self, Enforcer};
use crate::estats;
use crate::etw::{self, ByteOrder};
use crate::firewall::Target;
use crate::geo::{self, AsnDb, GeoDb, GeoInfo, LatLon, NetKind};
use crate::history::{self, BlockReason, History, Prior};
use crate::jitter::StreamJitter;
use crate::model::{P2PState, Provenance, RttSample, RttSource, SteamId};
use crate::netclass::{self, ExitIndex, NetLists, Ranges};
use crate::paths;
use crate::pktcap;
use crate::playerip::{self, Sighting, Source};
use crate::relay::{self, Detectors, Evidence, Role};
use crate::stats::{Rolling, Summary};
use crate::steam::Steam;
use crate::store::{GeoRow, GeoSubject, Store, StreamStats, TrafficRow};
use crate::stun::{Direction, EndpointCounters, StunConfig, StunMatcher};
use crate::tcp::TcpPaths;
use crate::valve::{self, VALVE_ASN};
use crate::valve_data::Pop;
use crate::view::{
    Alert, AvatarImage, BlockedBy, Command, Control, InflDetail, LeaveView, Loss, OneSided,
    OtherEndpoint, OwnConnection, PeerRow, Phase, PlaceCause, PlaceTag, ProbeSample, ProbeView,
    RelayDetail, RelayEndpoint, RelayGeoIp, RelayKind, RelayPlace, RelaySite, SessionState,
    Snapshot, StallView, StopCause, UnclaimedRelay, Who,
};
use crate::win;
use crate::{firewall, leave};

// Blocks made during a session, which wait for its end, "probably blocked
// you" (`blockedme.rs`), the thorough check (`baseline::burst`) and
// temporary Steam blocks (`tempblock.rs`) inside the monitor.
mod block_wait;
mod blocked_me;
mod check;
mod temp_block;
use block_wait::BlockWait;
use blocked_me::BlockedMe;
use check::CheckRunner;
use temp_block::TempBlocks;

// Shared copies (Steam Family Sharing): who owns each player's copy of
// the game, from Steam's own answer when a player joins
// (`monitor/shared_copies.rs`, `lender.rs`).
mod shared_copies;
use shared_copies::SharedCopies;

// Build-tier parts (game reader, game actions), each with a do-nothing
// fallback in builds without the feature (`monitor/hooks.rs`); the real ones
// are in `monitor/hooks_game.rs` and `monitor/hooks_actions.rs`.
mod hooks;
#[cfg(feature = "actions")]
mod hooks_actions;
#[cfg(feature = "game")]
mod hooks_game;
use hooks::{ActionsHook, GameHook, GamePeer};

/// Current wall-clock time in Unix nanoseconds. If the clock is somehow
/// before 1970, `duration_since` fails and the function falls back to 0 rather than
/// crashing.
fn now_ns() -> i128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0)
}

/// Two polls of the main loop further apart than this (or than four poll
/// intervals, if longer) are logged as `poll_gap <s>`: the loop stalled,
/// and nothing it reads (tables, overhead rows, game state) was updated
/// meanwhile. One such stall lasted 543 s in a run and showed
/// only as a hole in every table.
const POLL_GAP: Duration = Duration::from_secs(2);
/// `poll_gap` lines per run; past it one `poll_gap capped`.
const POLL_GAPS_PER_RUN: usize = 200;

/// The main loop's stalls (pure, given the time of each poll).
#[derive(Default)]
struct PollGaps {
    last: Option<Instant>,
    logged: usize,
}

impl PollGaps {
    /// A poll at `at` with polls every `interval`: the `poll_gap` detail
    /// if the time since the previous poll is a stall (bounded per run).
    fn poll(&mut self, at: Instant, interval: Duration) -> Option<String> {
        let gap = at.saturating_duration_since(self.last.replace(at)?);
        if gap <= POLL_GAP.max(interval * 4) || self.logged > POLL_GAPS_PER_RUN {
            return None;
        }
        self.logged += 1;
        Some(if self.logged > POLL_GAPS_PER_RUN {
            "capped".to_string()
        } else {
            format!("{:.1}", gap.as_secs_f64())
        })
    }
}

/// When the City database in use isn't GeoLite2 and GeoLite2 isn't there,
/// say where a more accurate one comes from (GeoLite2 needs the user's own
/// free MaxMind account).
fn geolite_hint(used: &Path) {
    let geolite = paths::data_path(geo::GEOLITE_CITY);
    if used != geolite && !geolite.exists() {
        println!(
            "note: using {}. For more accurate locations, download MaxMind's free GeoLite2 City (maxmind.com, free account) and save it as {}",
            used.display(),
            geolite.display()
        );
    }
}

/// `ds3sm-cli probe`: check each prerequisite in turn and print what was found.
/// Every check reports its own failure instead of stopping the whole command,
/// so one run shows everything that needs fixing.
pub fn probe(geo_path: &Path, asn_path: &Path) -> Result<()> {
    println!("ds3sm-cli probe");
    println!("  administrator:  {}", win::is_admin());
    match win::find_process(win::DS3_EXE) {
        Some(pid) => println!("  {}: running (pid {pid})", win::DS3_EXE),
        None => println!("  {}: not running", win::DS3_EXE),
    }
    match GeoDb::open_default_or(geo_path) {
        Ok((_, used)) => {
            println!("  GeoIP database: {}", used.display());
            geolite_hint(&used);
        }
        Err(e) => println!("  GeoIP database: unavailable ({e:#})"),
    }
    let asndb = match AsnDb::open(asn_path) {
        Ok(a) => {
            println!("  ASN database: {}", asn_path.display());
            Some(a)
        }
        Err(e) => {
            println!("  ASN database: unavailable, relay detector A off ({e:#})");
            None
        }
    };
    // Remote IPs of live P2P sessions, for the per-process breakdown below.
    let mut peer_ips: Vec<std::net::Ipv4Addr> = Vec::new();
    let mut any_peer = false;
    match Steam::init() {
        Ok(mut s) => {
            s.run_callbacks();
            println!("  Steam: ok, local id {}", s.local_id());
            let coplay = s.coplay_list();
            println!("  coplay list: {} entries", coplay.len());
            let blocked = s.blocked_list();
            let (peers, offlist) = s.active_peers_with(&blocked);
            println!("  blocked accounts on Steam: {}", blocked.len());
            println!("  active/connecting P2P sessions: {}", peers.len());
            for id in &offlist {
                let b = if blocked.contains(id) {
                    " (blocked)"
                } else {
                    ""
                };
                println!("    {id}{b}: has a session but is not on the coplay list");
            }
            any_peer = !peers.is_empty();
            peer_ips.extend(
                peers
                    .iter()
                    .filter_map(|(_, st)| st.remote.map(|r| *r.ip())),
            );
            for (id, st) in peers {
                println!(
                    "    {id}  name={:?} active={} connecting={} relay={} err={} remote={}",
                    s.persona(id),
                    st.active,
                    st.connecting,
                    st.using_relay,
                    st.error,
                    st.remote
                        .map_or("-".into(), |r| show_ep(r, valve::is_relay_address(*r.ip())))
                );
                // Relay detectors L and A on Steam's reported remote (P
                // needs traffic, so only `monitor` evaluates it).
                if let Some(r) = st.remote {
                    let ip = *r.ip();
                    let site = valve::site(ip)
                        .map(|p| format!("{} {}", p.code, p.desc))
                        .unwrap_or_else(|| "-".into());
                    let asn = match &asndb {
                        Some(db) => db
                            .lookup(IpAddr::V4(ip))
                            .map(|(n, o)| format!("AS{n} {}", o.unwrap_or_default()))
                            .unwrap_or_else(|| "not found".into()),
                        None => "?".into(),
                    };
                    println!(
                        "      remote is a relay address (L): {}, relay site: {site}, ASN: {asn}",
                        valve::is_relay_address(ip)
                    );
                }
            }
        }
        Err(e) => println!("  Steam: {e:#}"),
    }
    if win::is_admin() {
        match etw::start().and_then(|t| etw::calibrate(&t).map(|(bo, _)| (t, bo))) {
            Ok((t, bo)) => {
                println!("  ETW kernel UDP trace: ok, byte order {bo:?}");
                if any_peer {
                    let steam_pid = win::find_process(win::STEAM_EXE).unwrap_or(u32::MAX);
                    peer_traffic_by_process(&t, bo, &peer_ips, steam_pid);
                }
            }
            Err(e) => println!("  ETW kernel UDP trace: {e:#}"),
        }
    } else {
        println!("  ETW kernel UDP trace: skipped (needs administrator)");
    }
    Ok(())
}

/// `probe` only: for 5 s, count UDP packets to and from each live peer's IP in
/// **every** process, and print which process carries them.
///
/// `monitor` only counts the game's own packets. If a peer shows up in Steam
/// but its pps stays at 0, its traffic is flowing through another process
/// (for example the Steam client), and this table shows which one. Matching
/// is by IP only, so a different port than Steam reports still shows up.
///
/// It also lists **steam.exe's busiest UDP endpoints** from the same sample.
/// For a relayed session the packets go to a Valve relay server; this list
/// shows which one, and the packet sizes Steam uses on that path.
fn peer_traffic_by_process(
    t: &etw::UdpTrace,
    bo: ByteOrder,
    peer_ips: &[std::net::Ipv4Addr],
    steam_pid: u32,
) {
    t.game_pid.store(etw::ALL_PIDS, Ordering::Relaxed);
    let deadline = Instant::now() + Duration::from_secs(5);
    // (pid, remote endpoint) → (packets out, packets in, sizes seen)
    type Counts = HashMap<(u32, SocketAddrV4), (u64, u64, Vec<u32>)>;
    let mut to_peers: Counts = HashMap::new();
    let mut steam_all: Counts = HashMap::new();
    let add = |c: &mut Counts, pid: u32, d: &crate::stun::Datagram| {
        let e = c.entry((pid, d.remote)).or_default();
        match d.dir {
            Direction::Send => e.0 += 1,
            Direction::Recv => e.1 += 1,
        }
        if e.2.len() < 10 && !e.2.contains(&d.size) {
            e.2.push(d.size);
        }
    };
    while Instant::now() < deadline {
        if let Ok(raw) = t.rx.recv_timeout(Duration::from_millis(100)) {
            let d = bo.decode(&raw);
            if peer_ips.contains(d.remote.ip()) {
                add(&mut to_peers, raw.pid, &d);
            }
            if raw.pid == steam_pid {
                add(&mut steam_all, raw.pid, &d);
            }
        }
    }
    t.game_pid.store(u32::MAX, Ordering::Relaxed);
    let names = win::process_names();
    let print_rows = |c: Counts, limit: usize| {
        let mut rows: Vec<_> = c.into_iter().collect();
        rows.sort_by_key(|r| std::cmp::Reverse(r.1.0 + r.1.1));
        for ((pid, remote), (out, inn, mut sizes)) in rows.into_iter().take(limit) {
            sizes.sort_unstable();
            let name = names.get(&pid).map(String::as_str).unwrap_or("?");
            let remote = show_ep(remote, valve::is_relay_address(*remote.ip()));
            println!("    {name} (pid {pid}) <-> {remote}: out {out}, in {inn}, sizes {sizes:?}");
        }
    };
    println!("  UDP to/from P2P peers by process (5 s sample):");
    if to_peers.is_empty() {
        println!("    none seen in any process (relayed, IPv6, or not flowing)");
    } else {
        print_rows(to_peers, usize::MAX);
    }
    println!("  steam.exe busiest UDP endpoints (same sample, top 8):");
    if steam_all.is_empty() {
        println!("    none seen");
    } else {
        print_rows(steam_all, 8);
    }
}

/// Width of the packets/second window, ns.
const RATE_WINDOW_NS: i128 = 5_000_000_000;
/// How far behind "now" the window ends, ns. ETW hands events over in
/// batches, at best once per second (its minimum buffer flush interval), so
/// the most recent ~1 s is always incomplete. Ending the window 1.5 s back
/// means it only covers time whose packets have all arrived.
const RATE_LAG_NS: i128 = 1_500_000_000;

/// Recent packet timestamps for one direction of one endpoint.
///
/// Rates are computed from the packets' own **kernel timestamps**, not from
/// when the program happened to receive them. Counting "packets since the
/// last redraw" instead gives wrong numbers: with 500 ms redraws and 1 s ETW
/// batches, every other redraw shows double the true rate and the next shows
/// 0, and a delayed batch shows as a huge spike.
#[derive(Default, Clone)]
pub(crate) struct RateWindow {
    ts: std::collections::VecDeque<i128>,
}

impl RateWindow {
    pub(crate) fn push(&mut self, t_ns: i128) {
        self.ts.push_back(t_ns);
        // Drop timestamps too old to ever fall inside a window again.
        let keep = RATE_WINDOW_NS + RATE_LAG_NS + 1_000_000_000;
        while self.ts.front().is_some_and(|&f| t_ns - f > keep) {
            self.ts.pop_front();
        }
    }

    /// Packets per second over `[now - lag - window, now - lag]`.
    pub(crate) fn rate(&self, now_ns: i128) -> f64 {
        let end = now_ns - RATE_LAG_NS;
        let start = end - RATE_WINDOW_NS;
        let n = self.ts.iter().filter(|&&t| t > start && t <= end).count();
        n as f64 * 1e9 / RATE_WINDOW_NS as f64
    }
}

/// Per-remote-endpoint traffic counters (all packet sizes, not just STUN).
// Plain counters per remote endpoint, updated for every packet counted.
// `#[derive(Default)]` makes `Traffic::default()` all zeros, which lets the
// entry API create it on first sight (`.or_default()`).
#[derive(Default, Clone)]
struct Traffic {
    pkts_out: u64,
    pkts_in: u64,
    bytes_out: u64,
    bytes_in: u64,
    last_in_ns: i128,
    /// First received packet (when an inbound stream started), ns.
    first_in_ns: i128,
    /// Last packet either way, and when the endpoint last became active
    /// after being idle for `IDLE_NS` (relay endpoints are reused: one
    /// unnamed relay had carried another session 5 min earlier).
    last_any_ns: i128,
    active_since_ns: i128,
    /// Largest gap between received packets, ns (a stall indicator).
    max_gap_in_ns: i128,
    /// Timestamps for the packets/second columns.
    rate_in: RateWindow,
    rate_out: RateWindow,
    /// RFC 3550 jitter of the dominant packet size each way (`jitter.rs`).
    /// Inbound is the network measure; outbound is this PC's own sending
    /// regularity, the floor the inbound value can be compared with.
    jit_in: StreamJitter,
    jit_out: StreamJitter,
    /// Has sent a request-sized packet / received a reply-sized packet
    /// (the 56/68-byte connectivity checks). Used to recognise relays.
    saw_req: bool,
    saw_reply: bool,
}

/// steam.exe traffic that no peer endpoint claims: Valve servers, and the
/// relay server carrying a relayed peer (see `relay.rs`). Kept apart from
/// the game's own `traffic` map so it never shows as "the game's" endpoints.
struct SteamSide {
    traffic: HashMap<SocketAddrV4, Traffic>,
    /// RTT samples per endpoint, for relay endpoints not attributed to a peer.
    rtt: HashMap<SocketAddrV4, Rolling>,
    window: usize,
}

/// Packets/second in and out for one endpoint, summed over the game-and-peer
/// map and the steam.exe map. An endpoint's packets move from one to the
/// other when a relay is attributed, so both are needed for a steady rate.
fn ep_rates(
    ep: &SocketAddrV4,
    traffic: &HashMap<SocketAddrV4, Traffic>,
    side: &SteamSide,
    t_now: i128,
) -> (f64, f64) {
    [traffic.get(ep), side.traffic.get(ep)]
        .into_iter()
        .flatten()
        .fold((0.0, 0.0), |(i, o), tr| {
            (i + tr.rate_in.rate(t_now), o + tr.rate_out.rate(t_now))
        })
}

/// When an endpoint last became active after being idle, over both maps.
fn ep_active_since(
    ep: &SocketAddrV4,
    traffic: &HashMap<SocketAddrV4, Traffic>,
    side: &SteamSide,
) -> Option<i128> {
    [traffic.get(ep), side.traffic.get(ep)]
        .into_iter()
        .flatten()
        .filter(|tr| tr.active_since_ns != 0)
        .map(|tr| tr.active_since_ns)
        .max()
}

/// The relay endpoint of a session Steam calls relayed without naming its
/// relay (it reports a non-relay address; in one run 347 checks at
/// about 224 ms credited to nobody). Credited only when exactly one of the
/// unclaimed relay endpoints `candidates` (with when each became active)
/// started within `TIMED_WINDOW_NS` of the session's `start`, no other
/// session started in that window (`other_starts`), and `TIMED_SETTLE_NS`
/// has passed. Two sessions starting together get nothing.
fn timed_relay(
    start: i128,
    other_starts: &[i128],
    candidates: &[(SocketAddrV4, i128)],
    t: i128,
) -> Option<SocketAddrV4> {
    let near = |x: i128| (x - start).abs() <= TIMED_WINDOW_NS;
    if t - start < TIMED_SETTLE_NS || other_starts.iter().any(|s| near(*s)) {
        return None;
    }
    match candidates
        .iter()
        .filter(|(_, since)| near(*since))
        .collect::<Vec<_>>()[..]
    {
        [(ep, _)] => Some(*ep),
        _ => None,
    }
}

/// An endpoint's inbound stream jitter. Its packets can sit in either map
/// (they move when a relay is attributed), so the entry that received the
/// tracked stream most recently wins.
fn ep_jitter<'a>(
    ep: &SocketAddrV4,
    traffic: &'a HashMap<SocketAddrV4, Traffic>,
    side: &'a SteamSide,
) -> Option<&'a StreamJitter> {
    [traffic.get(ep), side.traffic.get(ep)]
        .into_iter()
        .flatten()
        .map(|tr| &tr.jit_in)
        .filter(|j| j.jitter_ms().is_some())
        .max_by_key(|j| j.last_ns())
}

/// A peer's inbound jitter: that of its busiest inbound endpoint. For a
/// relayed peer in mode A that's the wrapped relay port carrying the
/// player's traffic, not Steam's remote (which only returns STUN replies).
/// A stream whose dominant size is the check reply (`reply_size`) is
/// Steam's own once-a-second check answers, not the game's stream, so it
/// gives no jitter (321 ms once on a player whose game data never arrived).
fn peer_jitter(
    eps: impl IntoIterator<Item = SocketAddrV4>,
    traffic: &HashMap<SocketAddrV4, Traffic>,
    side: &SteamSide,
    t_now: i128,
    reply_size: u32,
) -> Option<f64> {
    eps.into_iter()
        .filter_map(|e| {
            ep_jitter(&e, traffic, side)
                .filter(|j| j.size() != Some(reply_size))
                .map(|j| (ep_rates(&e, traffic, side, t_now).0, j))
        })
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .and_then(|(_, j)| j.jitter_ms())
}

/// One player's packets as relays forwarded them (see
/// `PeerView::wrapped_in`).
#[derive(Default)]
struct WrappedStream {
    rate: RateWindow,
    jit: StreamJitter,
    last_ns: i128,
    /// The stream's first endpoint: the key of its log row for the whole
    /// session.
    first: Option<SocketAddrV4>,
    /// The stream's distinct endpoints, at most [`WRAPPED_PORTS_MAX`]
    /// (`ports_over` once another came), and whether the `player_ports` event
    /// for two of them was logged.
    ports: Vec<SocketAddrV4>,
    ports_over: bool,
    ports_logged: bool,
    /// The newest packet's address, and the newest packet time before the
    /// stream switched to it (`i128::MIN` while it has had one address only;
    /// see [`WrappedStream::rate_from`]).
    src_ip: Option<Ipv4Addr>,
    src_since_ns: i128,
    /// Running totals and the largest gap between packets, for the log.
    pkts: u64,
    bytes: u64,
    max_gap_ns: i128,
}

/// How many distinct endpoints of one wrapped stream are remembered for the
/// `player_ports` event (more read as `16+`).
const WRAPPED_PORTS_MAX: usize = 16;

/// How recent the wrapped stream must be to stand for the player's rate and
/// jitter (the capture delivers within ~1 s).
const WRAPPED_FRESH_NS: i128 = 3_000_000_000;
/// How long a wrapped stream nobody claims yet is kept. Every wrapped-only
/// player in two runs was linked 19.5–23.5 s after the session went active
/// (the timing rule's settle time); until then its packets wait here.
const WRAPPED_UNOWNED_KEEP_NS: i128 = 60_000_000_000;
/// Packets/second at which a player's own endpoint carries its game stream
/// (the game sends 12–60 a second; checks come about once a second).
const OWN_GAME_PPS: f64 = 5.0;
/// An endpoint silent this long and then busy again started a new use.
const IDLE_NS: i128 = 5_000_000_000;
/// An unnamed relay endpoint is credited to a session only if it became
/// active within this long of the session's start (Steam is polled every
/// 0.5 s; the first check answer takes one round trip)...
const TIMED_WINDOW_NS: i128 = 1_500_000_000;
/// ...and only after this long, so a competing session that started in the
/// same window has had time to show up.
const TIMED_SETTLE_NS: i128 = 10_000_000_000;

impl WrappedStream {
    fn observe(&mut self, from: SocketAddrV4, size: u32, t_ns: i128) {
        if self.pkts > 0 {
            self.max_gap_ns = self.max_gap_ns.max(t_ns - self.last_ns);
        }
        if self.src_ip != Some(*from.ip()) {
            self.src_since_ns = if self.src_ip.is_none() {
                i128::MIN
            } else {
                self.last_ns.max(t_ns)
            };
            self.src_ip = Some(*from.ip());
        }
        self.rate.push(t_ns);
        self.jit.observe(size, t_ns);
        self.last_ns = self.last_ns.max(t_ns);
        self.first.get_or_insert(from);
        if !self.ports.contains(&from) {
            if self.ports.len() < WRAPPED_PORTS_MAX {
                self.ports.push(from);
            } else {
                self.ports_over = true;
            }
        }
        self.pkts += 1;
        self.bytes += u64::from(size);
    }

    /// The number of distinct endpoints, as the `player_ports` event writes
    /// it (`16+` past the bound).
    fn ports_text(&self) -> String {
        if self.ports_over {
            format!("{WRAPPED_PORTS_MAX}+")
        } else {
            self.ports.len().to_string()
        }
    }

    /// The `player_ports` text, once, when the stream has used a second
    /// endpoint.
    fn ports_due(&mut self) -> Option<String> {
        (!self.ports_logged && self.ports.len() >= 2).then(|| {
            self.ports_logged = true;
            self.ports_text()
        })
    }

    /// Take over `waiting`, a stream that waited for this player's address
    /// while this one (of the same session) was silent: the newer packets
    /// continue this stream's totals, endpoints and log key.
    fn continue_with(&mut self, mut waiting: WrappedStream) {
        if self.pkts > 0 {
            waiting.first = self.first.or(waiting.first);
            waiting.pkts += self.pkts;
            waiting.bytes += self.bytes;
            waiting.max_gap_ns = waiting.max_gap_ns.max(self.max_gap_ns);
            waiting.ports_logged |= self.ports_logged;
            waiting.ports_over |= self.ports_over;
            for e in std::mem::take(&mut self.ports) {
                if waiting.ports.contains(&e) {
                    continue;
                }
                if waiting.ports.len() < WRAPPED_PORTS_MAX {
                    waiting.ports.push(e);
                } else {
                    waiting.ports_over = true;
                }
            }
        }
        *self = waiting;
    }

    fn fresh(&self, t_now: i128) -> bool {
        self.pkts > 0 && t_now - self.last_ns <= WRAPPED_FRESH_NS
    }

    /// (packets/s in, jitter) while the stream is fresh.
    fn reading(&self, t_now: i128) -> Option<(f64, Option<f64>)> {
        self.fresh(t_now)
            .then(|| (self.rate.rate(t_now), self.jit.jitter_ms()))
    }

    /// Packets/s in while the stream is fresh and every packet its rate
    /// window counts came from `ip`.
    fn rate_from(&self, ip: Ipv4Addr, t_now: i128) -> Option<f64> {
        let window_start = t_now - RATE_LAG_NS - RATE_WINDOW_NS;
        (self.src_ip == Some(ip) && self.src_since_ns <= window_start)
            .then(|| self.reading(t_now).map(|(pps, _)| pps))
            .flatten()
    }

    /// The log row for this stream (`player_wrapped`; `owner` None while no
    /// player claims the address, so a stream that never gets matched still
    /// shows up in the run file), under its first endpoint: one row key per
    /// stream, whichever ports it moves through.
    fn row(&self, owner: Option<SteamId>, t: i128) -> Option<TrafficRow> {
        Some(TrafficRow {
            t_ns: t,
            steam_id: owner,
            remote: self.first?,
            role: "player_wrapped",
            pps_in: self.rate.rate(t),
            pps_out: 0.0,
            pkts_in: self.pkts,
            pkts_out: 0,
            bytes_in: self.bytes,
            bytes_out: 0,
            payload: None,
            max_gap_in_ms: self.max_gap_ns as f64 / 1e6,
            jit_in: stream_stats(&self.jit, t),
            jit_out: None,
            stun: Default::default(),
        })
    }
}

/// Wrapped streams no live player owns yet, one per endpoint, grouped by
/// address for the handover ([`credit_wrapped`]); at most
/// [`WAITING_PER_ADDR`] per address.
#[derive(Default)]
struct Unowned(HashMap<Ipv4Addr, Vec<WrappedStream>>);

/// At most this many waiting wrapped streams per address; a new one past it
/// replaces the one silent the longest.
const WAITING_PER_ADDR: usize = 4;

impl Unowned {
    /// Count one packet from `from` for the stream waiting under it.
    fn observe(&mut self, from: SocketAddrV4, size: u32, t_ns: i128) {
        let streams = self.0.entry(*from.ip()).or_default();
        let i = match streams.iter().position(|w| w.first == Some(from)) {
            Some(i) => i,
            None => {
                if streams.len() >= WAITING_PER_ADDR
                    && let Some(old) = (0..streams.len()).min_by_key(|&j| streams[j].last_ns)
                {
                    streams.swap_remove(old);
                }
                streams.push(WrappedStream::default());
                streams.len() - 1
            }
        };
        streams[i].observe(from, size, t_ns);
    }

    /// Take every stream waiting under `ip`: the newest is returned, the
    /// others are dropped.
    fn take_newest(&mut self, ip: Ipv4Addr) -> Option<WrappedStream> {
        self.0.remove(&ip)?.into_iter().max_by_key(|w| w.last_ns)
    }

    /// Drop the streams silent longer than [`WRAPPED_UNOWNED_KEEP_NS`].
    fn retain_recent(&mut self, t: i128) {
        self.0.retain(|_, v| {
            v.retain(|w| t - w.last_ns <= WRAPPED_UNOWNED_KEEP_NS);
            !v.is_empty()
        });
    }

    fn streams(&self) -> impl Iterator<Item = &WrappedStream> {
        self.0.values().flatten()
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The stream waiting under `ep`.
    #[cfg(test)]
    fn get(&self, ep: &SocketAddrV4) -> Option<&WrappedStream> {
        self.0.get(ep.ip())?.iter().find(|w| w.first == Some(*ep))
    }

    /// How many streams wait under `ip`.
    #[cfg(test)]
    fn on(&self, ip: Ipv4Addr) -> usize {
        self.0.get(&ip).map_or(0, Vec::len)
    }
}

/// The live player whose session uses this PC's credential `cred`, if any.
/// A credential in conflict, or of an ended session, has no owner.
fn live_cred_owner(
    players: &playerip::Matcher,
    peers: &HashMap<SteamId, PeerView>,
    cred: &crate::gturn::Cred,
) -> Option<SteamId> {
    players
        .owner_of(cred)
        .filter(|id| peers.get(id).is_some_and(live))
}

/// Who a wrapped packet belongs to, and whether a waiting stream may be
/// handed to that player: the player of its address ([`LiveIps`]) first;
/// from an address no single live player claims, the live player whose
/// session credential a check names (the waiting stream then only when no
/// other live player claims the address).
fn wrapped_owner(
    players: &playerip::Matcher,
    peers: &HashMap<SteamId, PeerView>,
    ips: &LiveIps,
    player: SocketAddrV4,
    cred: Option<&crate::gturn::Cred>,
) -> (Option<SteamId>, bool) {
    let ip = *player.ip();
    match ips.owner(ip) {
        Some(y) => (Some(y), true),
        None => match cred.and_then(|c| live_cred_owner(players, peers, c)) {
            Some(x) => (Some(x), ips.free_for(ip, x)),
            None => (None, true),
        },
    }
}

/// Credit one wrapped packet: to its player (`owner`, see
/// [`wrapped_owner`]), else to a stream waiting for the link. When the
/// player is known and `handover` allows, a waiting stream is handed over
/// (dropped instead if the player's own stream is running), so the packets
/// from before the link count.
fn credit_wrapped(
    peers: &mut HashMap<SteamId, PeerView>,
    unowned: &mut Unowned,
    owner: Option<SteamId>,
    handover: bool,
    player: SocketAddrV4,
    size: u32,
    t_ns: i128,
) -> Option<SteamId> {
    match owner.and_then(|id| peers.get_mut(&id)) {
        Some(v) => {
            if handover
                && let Some(waiting) = unowned.take_newest(*player.ip())
                && !v.wrapped_in.fresh(t_ns)
            {
                v.wrapped_in.continue_with(waiting);
            }
            v.wrapped_in.observe(player, size, t_ns);
        }
        None => unowned.observe(player, size, t_ns),
    }
    owner
}

/// One wrapped packet, as the relay header reading delivers it.
struct WrappedPacket {
    t_ns: i128,
    relay: SocketAddrV4,
    player: SocketAddrV4,
    size: u32,
    cred: Option<crate::gturn::Cred>,
}

/// Handle one wrapped packet: credit it ([`wrapped_owner`],
/// [`credit_wrapped`]), log `player_ports` when its player's stream first
/// uses a second endpoint, and feed what it tells to the matcher. Returns
/// the player credited.
fn on_wrapped(
    players: &mut playerip::Matcher,
    peers: &mut HashMap<SteamId, PeerView>,
    unowned: &mut Unowned,
    ips: &LiveIps,
    store: &Store,
    p: WrappedPacket,
) -> Result<Option<SteamId>> {
    let WrappedPacket {
        t_ns,
        relay,
        player,
        size,
        cred,
    } = p;
    let (owner, handover) = wrapped_owner(players, peers, ips, player, cred.as_ref());
    let owner = credit_wrapped(peers, unowned, owner, handover, player, size, t_ns);
    if let Some(id) = owner
        && let Some(n) = peers.get_mut(&id).and_then(|v| v.wrapped_in.ports_due())
    {
        store.event(t_ns, "player_ports", &format!("{id} {n}"))?;
    }
    // A wrapped check: the credential is that session's (exact).
    if let Some(cred) = cred {
        if players.player_credential(player, cred, playerip::Heard::Wrapped, t_ns) {
            store.insert_player_seen(t_ns, player, Source::Credential.as_str())?;
        }
        if let Some(id) = owner {
            players.relay_credential(id, cred);
        }
    }
    let s = Sighting {
        ep: player,
        t_ns,
        source: Source::Wrapper,
    };
    if players.sighting(s) {
        store.insert_player_seen(t_ns, player, Source::Wrapper.as_str())?;
    }
    // The relay forwarding a known player's packets carries that player's
    // session.
    if let Some(id) = owner {
        add_session_relay(peers, id, relay, "wrapper", store, t_ns)?;
    }
    Ok(owner)
}

/// The player an exact RTT sample on `remote` naming `cred` belongs to: by
/// credential (exact, even on a shared relay endpoint), else by the
/// endpoint, only for a live player alone on it whose own (other)
/// credential isn't still answering there, which would make this a second
/// session on the endpoint, and not on one of the player's own
/// endpoints (`player_eps`) that is not a relay's: checks there test
/// another path than the one in use, as on the ETW path.
fn check_rtt_owner(
    players: &playerip::Matcher,
    peers: &HashMap<SteamId, PeerView>,
    by_endpoint: &HashMap<SocketAddrV4, SteamId>,
    remote: SocketAddrV4,
    cred: &crate::gturn::Cred,
    t_ns: i128,
) -> Option<SteamId> {
    players.owner_of(cred).or_else(|| {
        by_endpoint.get(&remote).copied().filter(|id| {
            peers.get(id).is_some_and(|v| {
                live(v)
                    && !v.shared_remote
                    && !(v.player_eps.contains(&remote) && !v.is_relay_endpoint(&remote))
            }) && !players.has_other_live_cred(*id, cred, t_ns)
        })
    })
}

/// Handle a check that arrived straight from `player` naming this PC's
/// credential `cred`.
fn on_player_cred(
    players: &mut playerip::Matcher,
    ips: &LiveIps,
    store: &Store,
    t_ns: i128,
    player: SocketAddrV4,
    cred: crate::gturn::Cred,
) -> Result<()> {
    if players.player_credential(player, cred, playerip::Heard::Direct, t_ns) {
        store.insert_player_seen(t_ns, player, Source::Credential.as_str())?;
    }
    // A check from a linked address names that player's session credential
    // (a shared relay endpoint included).
    if let Some(id) = ips.owner(*player.ip()) {
        players.relay_credential(id, cred);
    }
    Ok(())
}

/// The `player_ports` event at a session's end: how many endpoints its
/// wrapped stream used, when two or more.
fn log_session_ports(id: SteamId, v: &PeerView, store: &Store, t: i128) -> Result<()> {
    if v.wrapped_in.ports.len() >= 2 {
        let n = v.wrapped_in.ports_text();
        store.event(t, "player_ports", &format!("{id} {n}"))?;
    }
    Ok(())
}

/// Log every fresh wrapped stream: each player's, then the unclaimed ones.
fn log_wrapped(
    peers: &HashMap<SteamId, PeerView>,
    unowned: &mut Unowned,
    store: &Store,
    t: i128,
) -> Result<()> {
    for (id, v) in peers {
        if v.wrapped_in.fresh(t)
            && let Some(r) = v.wrapped_in.row(Some(*id), t)
        {
            store.insert_traffic(&r)?;
        }
    }
    unowned.retain_recent(t);
    for w in unowned.streams().filter(|w| w.fresh(t)) {
        if let Some(r) = w.row(None, t) {
            store.insert_traffic(&r)?;
        }
    }
    Ok(())
}

/// A player's packets/second in and out over all their endpoints (the
/// session's own relay endpoints included, `PeerView::rate_endpoints`), with
/// the per-player wrapped stream standing in when it is larger (a shared
/// relay endpoint). `None` when no endpoint is known yet.
fn peer_pps(
    v: &PeerView,
    traffic: &HashMap<SocketAddrV4, Traffic>,
    side: &SteamSide,
    t_now: i128,
) -> (Option<f64>, Option<f64>) {
    let (mut pin, pout) = v
        .rate_endpoints()
        .fold(None, |acc: Option<(f64, f64)>, e| {
            let (i, o) = acc.unwrap_or((0.0, 0.0));
            let (a, b) = ep_rates(&e, traffic, side, t_now);
            Some((i + a, o + b))
        })
        .map_or((None, None), |(i, o)| (Some(i), Some(o)));
    if let Some((rate, _)) = v.wrapped_in.reading(t_now) {
        pin = Some(pin.unwrap_or(0.0).max(rate));
    }
    (pin, pout)
}

/// An endpoint that may be shown: relay addresses are Valve's and always
/// shown; anything else may be a player's address and is left out (`None`).
fn visible_ep(ep: SocketAddrV4, is_relay: bool) -> Option<SocketAddrV4> {
    let shown = is_relay;
    shown.then_some(ep)
}

/// An endpoint for display: the address where [`visible_ep`] allows it,
/// else `(hidden)`.
fn show_ep(ep: SocketAddrV4, is_relay: bool) -> String {
    shown_text(visible_ep(ep, is_relay))
}

/// Everything the monitor remembers about one peer between polls.
struct PeerView {
    persona: Option<String>,
    /// The player is blocked: on Steam (`steam_block`), by ds3sm
    /// (`hist_block`) or blocked back (`back_block`). Shown as `B` in the
    /// status column, enforced (unless the block waits for the session's
    /// end, `block_wait`), and logged as a `blocked_by_me` event whenever it
    /// changes ([`update_blocks`]).
    blocked: bool,
    /// This account has blocked the player on Steam (`Steam::i_blocked`).
    steam_block: bool,
    /// Why ds3sm blocks the player (`history::BlockReason`): its block
    /// list, a blocked linked account, or a blocked address hash.
    hist_block: Option<BlockReason>,
    /// The salted hash of each of the player's addresses this session
    /// (`ExitIndex::ip_hash`), each address hashed once; compared with the
    /// blocked address hashes every poll and written to the history as
    /// `ip_hash`. Cleared when a new session starts.
    addr_hashes: Vec<(Ipv4Addr, [u8; 16])>,
    /// Player history from earlier sessions (None for a first meeting),
    /// fetched when the current session started.
    prior: Option<Prior>,
    /// Values already written to the history this session (kind, value),
    /// so each is written once.
    hist_noted: HashSet<(&'static str, String)>,
    /// Firewall rules in force against this player (`enforce.rs`).
    enforced: usize,
    /// Which of the player's blocks were made during the current session:
    /// those wait for its end (`monitor/block_wait.rs`).
    block_wait: BlockWait,
    /// Whether `block_waiting 1` is the last logged state of it.
    wait_logged: bool,
    /// When the current session started (first connecting or active poll).
    session_start: Option<i128>,
    /// The newest session start, kept after the session ends (for
    /// `timed_relay`'s "no other session started then").
    last_session_start: Option<i128>,
    /// This session's relay endpoint found by `timed_relay`.
    timed_relay: Option<SocketAddrV4>,
    /// Relay endpoints tied to this player's current session by the packets
    /// themselves (`pktcap.rs`): a relay endpoint tied to this session by its
    /// packets, or one answering with this session's credential.
    /// Exact even with several relayed players, and available ~2 s into a
    /// session, long before the relay step's rate-based
    /// attribution. Cleared when the session ends.
    session_relays: Vec<SocketAddrV4>,
    /// The `session_relays` of ended sessions, each with its session's end:
    /// for [`ENDED_RELAYS_NS`] the relay step still counts them as this
    /// player's, so a departed session's last packets, still in the rate
    /// window, give them to no other player. Entries past that are dropped
    /// at the next session end.
    ended_relays: Vec<(SocketAddrV4, i128)>,
    /// Those of `session_relays` that count for this player's rates: not
    /// already among its other endpoints, and used by no other live player
    /// (a shared endpoint is credited to nobody). Set every poll
    /// ([`own_session_relays`]).
    own_relays: Vec<SocketAddrV4>,
    /// The check counters (`StunMatcher::counters`) of each endpoint the
    /// player's last session used, as they stood when it ended: `nrep%`
    /// subtracts them, so it covers the current session only and a rejoin
    /// doesn't show the last session's losses. Empty before a first end.
    stun_base: HashMap<SocketAddrV4, EndpointCounters>,
    /// The latest poll that saw this session live, and when the run file's
    /// `peer` row was last written (see [`PEER_ROW_EVERY_NS`]).
    last_active_ns: i128,
    peer_row_ns: i128,
    /// What `note_history` last looked at, so an unchanged place, hash list
    /// or address is not formatted again every poll: the place's key (the
    /// address it was looked up for, its network kind, whether it was
    /// found), how many of `addr_hashes` were noted, and the noted address.
    /// Reset with `hist_noted`.
    hist_place_key: Option<(Option<Ipv4Addr>, Option<NetKind>, bool)>,
    hist_hashes: usize,
    /// The player's packets as relays forwarded them (`pktcap::Seen::
    /// Wrapped`), counted per player even when one relay endpoint carries
    /// several players (one port once carried 7). Gives the row's rate and
    /// jitter when the relay endpoint can't be attributed to one player.
    wrapped_in: WrappedStream,
    state: P2PState,
    rtt: Rolling,
    /// The **player's** estimated location (never a relay's; see `relay_geo`).
    geo: Option<GeoInfo>,
    /// The other database's answer, kept only when the place is uncertain:
    /// the two disagree (`geo::disagree`), or `geo` was filled in.
    geo_alt: Option<GeoInfo>,
    /// The database in use knew only the country, so `geo` is the second
    /// database's fuller answer (`geo::fill_in`) and `geo_alt` the first's.
    geo_filled: bool,
    /// The game reader's state for this player (`hooks::GamePeer`, `game`
    /// feature; empty otherwise), reset when the session ends.
    game: GamePeer,
    /// Kernel time of the newest RTT sample credited to this player (for
    /// the "several players stalled at once" check).
    last_rtt_ns: i128,
    /// Lowest exact RTT seen for the current address (reset by [`locate`]).
    /// The ping-based distance cap uses it, so the cap only ever tightens
    /// instead of following the sliding window up and down.
    min_exact_ms: Option<f64>,
    /// The address `geo` was looked up for, so a change triggers a new lookup
    /// and a relay address taken for the player can be recognised.
    geo_ip: Option<Ipv4Addr>,
    distance_km: Option<f64>,
    bound_ms: Option<f64>,
    last_logged_state: Option<P2PState>,
    /// What the four relay detectors say (`relay.rs`), and what was last logged.
    evidence: Evidence,
    logged_evidence: Option<Evidence>,
    /// Detector P fired by its exact case (`relay::own_stream_pattern`):
    /// Steam's remote is not a relay (a one-sided session). Set every poll with
    /// `evidence`; see [`PeerView::remote_is_relay`].
    own_remote: bool,
    /// Steam's remote when the exact case last fired, while it still holds:
    /// for that remote this PC's sending rate no longer gates it (the
    /// `held` of `relay::own_stream_pattern`). Released on the first poll
    /// it fails, and when the session ends.
    own_latch: Option<SocketAddrV4>,
    /// The relay server's IP, once known.
    relay_ip: Option<Ipv4Addr>,
    /// steam.exe endpoints on the relay IP attributed to this peer, besides
    /// Steam's own reported remote. Sorted.
    relay_eps: Vec<SocketAddrV4>,
    /// Where the relay server is (not the player).
    relay_geo: Option<RelayGeo>,
    /// Since when Steam has called the session active while no UDP arrived
    /// from any of the peer's endpoints (see [`unseen_step`]).
    unseen_since: Option<i128>,
    /// Whether `path_unseen` is the last logged path event.
    unseen_logged: bool,
    /// Whether the peer is currently measured from Steam's TCP fallback
    /// (on unless `--no-tcp`).
    on_tcp: bool,
    /// RTT on the TCP fallback, from Windows' TCP statistics (`estats.rs`),
    /// kept apart from the UDP `rtt`.
    tcp_rtt: Rolling,
    /// The fallback connection whose statistics are being read.
    tcp_conn: Option<TcpConn>,
    /// RTT samples taken for the row so far, UDP and TCP (never reset), so
    /// a front end can tell a new sample from a repeated value.
    rtt_seq: u64,
    /// Steam's remote when the current relay episode started (a change
    /// starts a new episode for `playerip`).
    relay_remote: Option<SocketAddrV4>,
    /// The player's linked address (`playerip.rs`), used for the location
    /// lookup; the endpoints counted for its rates and jitter (exact basis
    /// only, see [`update_players`]; sorted, a few at most); and the addresses
    /// where a check naming its session credential was seen (live players
    /// only).
    player_link: Option<playerip::Link>,
    player_eps: Vec<SocketAddrV4>,
    proven: Vec<Ipv4Addr>,
    /// Every endpoint Steam has reported as this session's remote (at most
    /// [`SESSION_REMOTES`], the oldest dropped). None of them joins
    /// `player_eps` for the rest of the session, not even on a poll where
    /// Steam reports no remote (the last poll before a session ends reads
    /// connecting with none).
    session_remotes: Vec<SocketAddrV4>,
    /// Another live player reports the same remote (two relayed players on
    /// one relay endpoint). Then the two sessions' checks on it can't be
    /// told apart by size and timing, so RTT samples there are kept out of
    /// both players' statistics (stored without a Steam ID).
    shared_remote: bool,
    /// Kernel time of the newest exact RTT sample (`RttSource::CheckId`).
    /// While those arrive, size-and-timing samples are logged but kept out
    /// of the rolling statistics.
    exact_rtt_ns: i128,
    /// The player's address is on a listed VPN, datacenter or satellite
    /// network (`geo::classify`): its location is the network's, not the
    /// player's.
    net_kind: Option<NetKind>,
    /// How many different players the player's exact address has carried
    /// (this run and earlier ones), when two or more: a shared exit
    /// (`netclass::ExitIndex`).
    shared_exit: Option<usize>,
    /// The direct path's lowest ping is far above the fiber bound for the
    /// database distance (`netclass::inflated`).
    inflated: bool,
    /// The two directions take different paths (`one_sided`), once the
    /// rates have shown it for `ONE_SIDED_HOLD`.
    one_sided: Option<OneSided>,
    /// What the rates show now and since when, before it counts.
    one_sided_seen: Option<(OneSided, i128)>,
    /// "Probably blocked you" (`monitor/blocked_me.rs`): when Steam first
    /// called the current session active (`None`: no session open for the
    /// tracker), and when the last one ended.
    bm_start: Option<i128>,
    bm_last_end: Option<i128>,
    /// This session: since when game-rate traffic has come from the player
    /// without a break, and whether it ever held for `GAME_TRAFFIC_NS`
    /// ([`game_traffic_step`]).
    game_in_since: Option<i128>,
    saw_game_traffic: bool,
    /// This session: whether the optional hook saw the player in the game
    /// at any point (`GameHook::held_game_slot`; `None`: unknown).
    slot_held: Option<bool>,
    /// Blocked back this run (the player probably blocked this account),
    /// with the failed attempts; set in [`update_blocks`].
    back_block: Option<u32>,
    /// When this account's block on the player last ended ([`update_blocks`]);
    /// see [`UNBLOCK_GRACE_NS`].
    unblocked_ns: Option<i128>,
}

/// After this account unblocks a player, the game keeps refusing them for a
/// while (in a live test a Steam block or unblock took 2.5–4 min to reach
/// the game), so short failed sessions in that time say nothing about a
/// block on the other side.
const UNBLOCK_GRACE_NS: i128 = 300_000_000_000;

/// Whether a session of `v` ending at `t` was (or may have been) ended from
/// this side: the player is blocked, is being cut by a leave (`leaving`),
/// or was unblocked less than [`UNBLOCK_GRACE_NS`] ago.
fn cut_by_us(v: &PeerView, leaving: bool, t: i128) -> bool {
    // A block that waits for the session's end cut nothing.
    v.blocked && !v.block_wait.waiting()
        || leaving
        || v.unblocked_ns.is_some_and(|u| t - u < UNBLOCK_GRACE_NS)
}

/// Steam's TCP fallback connection to a peer, with statistics collection on.
struct TcpConn {
    remote: SocketAddrV4,
    row: windows::Win32::NetworkManagement::IpHelper::MIB_TCPROW_LH,
    /// Latest reading (logged every poll) and the rolling minimum, fed by
    /// the frequent reads in the main loop.
    latest: Option<estats::PathStats>,
    min: estats::MinRtt,
}

/// How long an active session must stay silent on UDP, beyond the 5 s rate
/// window, before its path counts as unseen. Covers the ~1.5 s of zero rate
/// right after Steam moves the session to a new endpoint.
const UNSEEN_HOLD_NS: i128 = 3_000_000_000;

/// Track an "unseen path": Steam reports the session active (not
/// connecting), yet no UDP arrives from the player. E3 showed Steam can
/// move a session off UDP altogether (most likely to TCP through its own
/// servers) while `GetP2PSessionState` keeps reporting a LAN address, so
/// ETW sees nothing and RTT, jitter and loss go stale. Returns the new
/// "silent since" time.
fn unseen_step(since: Option<i128>, active: bool, pps_in: f64, t: i128) -> Option<i128> {
    (active && pps_in == 0.0).then(|| since.unwrap_or(t))
}

/// Whether a peer is measured from Steam's TCP fallback: no UDP at all from
/// any of its endpoints, and TCP data arriving on Steam's reported one. Any
/// UDP from the player keeps the row on UDP, the main method.
fn on_tcp_fallback(udp_pps_in: f64, tcp_receiving: bool) -> bool {
    udp_pps_in == 0.0 && tcp_receiving
}

/// What a settings change does to block enforcement in a running monitor
/// (`Command::ReloadSettings`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EnforceChange {
    /// Switched on (and elevated): start enforcing.
    Start,
    /// Switched off: remove this run's rules and stop.
    Stop,
    Keep,
}

/// `want`: the settings file and the flags ask for enforcement;
/// `enforcing`: it is running. Rules need an elevated process.
fn enforce_change(want: bool, enforcing: bool, elevated: bool) -> EnforceChange {
    match (want, enforcing) {
        (true, false) if elevated => EnforceChange::Start,
        (false, true) => EnforceChange::Stop,
        _ => EnforceChange::Keep,
    }
}

/// Whether a peer silent since `since` counts as unseen at `t`.
fn path_unseen(since: Option<i128>, t: i128) -> bool {
    since.is_some_and(|s| t - s >= UNSEEN_HOLD_NS)
}

/// A relay server's location: Steam's relay site if the address matches
/// one, plus the GeoIP estimate.
struct RelayGeo {
    site: Option<&'static Pop>,
    geo: Option<GeoInfo>,
    distance_km: Option<f64>,
    bound_ms: Option<f64>,
}

/// Read-only inputs to the relay logic, bundled to keep signatures short.
struct RelayCtx<'a> {
    detectors: Detectors,
    asn: Option<&'a AsnDb>,
    geodb: Option<&'a GeoDb>,
    /// The other City database, for a second opinion (`geo::disagree`).
    geodb2: Option<&'a GeoDb>,
    /// Short names of the two databases, for the table.
    geo_labels: (&'static str, &'static str),
    home: Option<LatLon>,
    lists: &'a NetLists,
    /// [`RelayCtx::is_relay_ip`]'s answers from the ASN database, for
    /// addresses not on Valve's list (the database is fixed for the run).
    relay_cache: RefCell<HashMap<Ipv4Addr, bool>>,
}

/// [`RelayCtx`]'s ASN answers are dropped when there are more than this.
const RELAY_CACHE_MAX: usize = 4096;

/// Where the home location came from (for the table and the run's meta).
#[derive(Clone, Copy, Debug, PartialEq)]
enum HomeSource {
    Flags,
    Config,
    /// From this PC's public address in GeoIP, with the database's radius.
    Estimate(Option<u16>),
    /// This PC's public address is on a listed VPN, datacenter or satellite
    /// network, so GeoIP would place the exit, not the PC (in one session a
    /// Surfshark exit gave false `infl+` warnings). No estimate.
    OwnNetwork(NetKind),
    Unknown,
}

impl HomeSource {
    fn log_name(self) -> &'static str {
        match self {
            HomeSource::Flags => "flags",
            HomeSource::Config => "config",
            HomeSource::Estimate(_) => "ip_estimate",
            HomeSource::OwnNetwork(_) => "own_network",
            HomeSource::Unknown => "unknown",
        }
    }

    fn text(self) -> String {
        match self {
            HomeSource::Flags => "home: from --home-lat/--home-lon".into(),
            HomeSource::Config => format!("home: from {} (exact)", config::FILE_NAME),
            HomeSource::Estimate(r) => format!(
                "home: estimated from your IP{}; set home_lat/home_lon in {} for exact km/bound/infl",
                r.map_or(String::new(), |r| format!(" (within ~{r} km)")),
                config::FILE_NAME
            ),
            HomeSource::OwnNetwork(k) => format!(
                "home: unknown: your own address is on a {} network (a VPN?), so it doesn't show where you are; km/bound/infl left out. Set home_lat/home_lon in {}",
                k.label(),
                config::FILE_NAME
            ),
            HomeSource::Unknown => "home: unknown yet (km/bound/infl need it)".into(),
        }
    }
}

/// A second Ctrl+C within this long stops the monitor.
const CTRLC_WINDOW_MS: u64 = 3_000;

/// Whether a Ctrl+C at `now_ms` confirms one at `prev_ms` (0 = none yet).
fn ctrlc_confirms(prev_ms: u64, now_ms: u64) -> bool {
    prev_ms > 0 && now_ms.saturating_sub(prev_ms) <= CTRLC_WINDOW_MS
}

/// Whether the "press it again" reminder shows: a press at `armed_ms` (0 =
/// none) less than the window before `now_ms`. A clock set back between
/// the two can't underflow it.
fn ctrlc_pending(armed_ms: u64, now_ms: u64) -> bool {
    armed_ms > 0 && now_ms.saturating_sub(armed_ms) < CTRLC_WINDOW_MS
}

/// The run Ctrl+C acts on: its stop flag and the time of the first press.
/// `ctrlc` allows one handler per process, so it is installed once
/// ([`ctrlc_for_run`]) and each run puts its own flags here.
type CtrlcRun = (Arc<AtomicBool>, Arc<AtomicU64>);
static CTRLC_RUN: Mutex<Option<CtrlcRun>> = Mutex::new(None);

/// Point Ctrl+C at this run's flags, installing the handler on first use.
fn ctrlc_for_run(stop: Arc<AtomicBool>, armed: Arc<AtomicU64>) -> Result<()> {
    static INSTALLED: OnceLock<std::result::Result<(), String>> = OnceLock::new();
    set_ctrlc_run(stop, armed);
    INSTALLED
        .get_or_init(|| ctrlc::set_handler(on_ctrlc).map_err(|e| e.to_string()))
        .clone()
        .map_err(anyhow::Error::msg)
        .context("installing Ctrl+C handler")
}

/// Make this run's flags the ones Ctrl+C acts on.
fn set_ctrlc_run(stop: Arc<AtomicBool>, armed: Arc<AtomicU64>) {
    *CTRLC_RUN.lock().unwrap_or_else(|e| e.into_inner()) = Some((stop, armed));
}

/// The Ctrl+C handler: the first press arms, a second within the window
/// stops the current run.
fn on_ctrlc() {
    let run = CTRLC_RUN.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((stop, armed)) = run.as_ref() {
        let now = (now_ns() / 1_000_000) as u64;
        let prev = armed.swap(now, Ordering::SeqCst);
        if ctrlc_confirms(prev, now) {
            stop.store(true, Ordering::SeqCst);
        }
    }
}

/// Two or more players stalling at the same moment (B1).
struct Stall {
    at: i128,
    n: usize,
    verdict: Verdict,
    active: bool,
}

/// A player stalls when no RTT sample has come for longer than this while
/// samples were arriving before (ETW delivers in ~1 s batches, so less
/// would flag every batch delay).
const STALL_NS: i128 = 2_500_000_000;
/// ...and had a sample within this long (a session that went quiet for good
/// isn't "stalling").
const STALL_RECENT_NS: i128 = 15_000_000_000;

/// The live players whose RTT samples just stopped.
fn stalled_peers(peers: &HashMap<SteamId, PeerView>, current: &[SteamId], t: i128) -> Vec<SteamId> {
    current
        .iter()
        .filter(|id| {
            peers.get(id).is_some_and(|v| {
                let gap = t - v.last_rtt_ns;
                v.state.active && v.last_rtt_ns > 0 && gap > STALL_NS && gap < STALL_RECENT_NS
            })
        })
        .copied()
        .collect()
}

/// The Valve relay Steam talks to on its STUN port (most packets in): the
/// relay the baseline probes, so it measures the same path Steam uses.
fn steam_stun_relay(
    traffic: &HashMap<SocketAddrV4, Traffic>,
    side: &SteamSide,
) -> Option<Ipv4Addr> {
    answering_stun_relays(traffic, side)
        .max_by_key(|(_, tr)| tr.pkts_in)
        .map(|(ep, _)| *ep.ip())
}

/// The Valve relay endpoints on Steam's STUN port that sent this PC
/// anything, from both traffic maps (shared by [`steam_stun_relay`] and
/// [`stun_relays`], which each pick from them in their own way).
fn answering_stun_relays<'a>(
    traffic: &'a HashMap<SocketAddrV4, Traffic>,
    side: &'a SteamSide,
) -> impl Iterator<Item = (&'a SocketAddrV4, &'a Traffic)> {
    traffic
        .iter()
        .chain(side.traffic.iter())
        .filter(|(ep, tr)| {
            ep.port() == baseline::STUN_PORT && valve::is_relay_address(*ep.ip()) && tr.pkts_in > 0
        })
}

impl RelayCtx<'_> {
    /// A relay address: Valve's built-in list, or the ASN database says Valve.
    fn is_relay_ip(&self, ip: Ipv4Addr) -> bool {
        if valve::is_relay_address(ip) {
            return true;
        }
        let Some(db) = self.asn else { return false };
        let mut cache = self.relay_cache.borrow_mut();
        if let Some(&known) = cache.get(&ip) {
            return known;
        }
        if cache.len() >= RELAY_CACHE_MAX {
            cache.clear();
        }
        let relay = db.number(IpAddr::V4(ip)) == Some(VALVE_ASN);
        cache.insert(ip, relay);
        relay
    }
}

impl PeerView {
    /// Add a UDP RTT sample, counted in `rtt_seq`.
    fn push_rtt(&mut self, ms: f64) {
        self.rtt.push(ms);
        self.rtt_seq += 1;
    }

    fn new(state: P2PState, window: usize) -> Self {
        Self {
            persona: None,
            blocked: false,
            steam_block: false,
            hist_block: None,
            addr_hashes: Vec::new(),
            prior: None,
            hist_noted: HashSet::new(),
            enforced: 0,
            block_wait: BlockWait::default(),
            wait_logged: false,
            session_start: None,
            last_session_start: None,
            timed_relay: None,
            session_relays: Vec::new(),
            ended_relays: Vec::new(),
            own_relays: Vec::new(),
            stun_base: HashMap::new(),
            last_active_ns: 0,
            peer_row_ns: 0,
            hist_place_key: None,
            hist_hashes: 0,
            wrapped_in: WrappedStream::default(),
            state,
            rtt: Rolling::new(window),
            geo: None,
            geo_alt: None,
            geo_filled: false,
            game: GamePeer::default(),
            last_rtt_ns: 0,
            min_exact_ms: None,
            geo_ip: None,
            distance_km: None,
            bound_ms: None,
            last_logged_state: None,
            evidence: Evidence::default(),
            logged_evidence: None,
            own_remote: false,
            own_latch: None,
            relay_ip: None,
            relay_eps: Vec::new(),
            relay_geo: None,
            unseen_since: None,
            unseen_logged: false,
            on_tcp: false,
            tcp_rtt: Rolling::new(window),
            tcp_conn: None,
            rtt_seq: 0,
            relay_remote: None,
            player_link: None,
            player_eps: Vec::new(),
            proven: Vec::new(),
            session_remotes: Vec::new(),
            shared_remote: false,
            exact_rtt_ns: 0,
            net_kind: None,
            shared_exit: None,
            inflated: false,
            one_sided: None,
            one_sided_seen: None,
            bm_start: None,
            bm_last_end: None,
            game_in_since: None,
            saw_game_traffic: false,
            slot_held: None,
            back_block: None,
            unblocked_ns: None,
        }
    }

    /// Every endpoint whose traffic counts for this peer: Steam's reported
    /// remote, the attributed relay endpoints, and the player's own counted
    /// endpoints (`player_eps`). Each once, in that order, without building a
    /// list (several calls per player per poll).
    fn endpoints(&self) -> impl Iterator<Item = SocketAddrV4> + '_ {
        let remote = self.state.remote;
        remote
            .into_iter()
            .chain(
                self.relay_eps
                    .iter()
                    .copied()
                    .filter(move |e| Some(*e) != remote),
            )
            .chain(
                self.player_eps
                    .iter()
                    .copied()
                    .filter(move |e| Some(*e) != remote && !self.relay_eps.contains(e)),
            )
    }

    /// Remember `remote`, reported by Steam as this session's remote
    /// (`session_remotes`).
    fn note_remote(&mut self, remote: SocketAddrV4) {
        if self.session_remotes.contains(&remote) {
            return;
        }
        if self.session_remotes.len() >= SESSION_REMOTES {
            self.session_remotes.remove(0);
        }
        self.session_remotes.push(remote);
    }

    /// [`endpoints`](Self::endpoints) plus the session's own relay
    /// endpoints (`own_relays`): what the row's rates, the invisible check
    /// and the relay details count.
    fn rate_endpoints(&self) -> impl Iterator<Item = SocketAddrV4> + '_ {
        self.endpoints().chain(self.own_relays.iter().copied())
    }

    /// Whether Steam's reported remote is itself a relay (P, A or L), unless
    /// P's exact case said it is not one (`own_remote`), for the location,
    /// the address link and the block rules alike.
    fn remote_is_relay(&self, d: &Detectors) -> bool {
        self.evidence.remote_is_relay(d) && !self.own_remote
    }

    /// Whether `ep` is one of this peer's relay endpoints: an attributed one,
    /// or Steam's reported remote when that is itself the relay (E2 mode).
    /// The remote of a one-sided session (`own_remote`) never is: it logs as
    /// `peer` (its relay host comes from the session's relays, never from
    /// the remote, see [`update_relays`]).
    fn is_relay_endpoint(&self, ep: &SocketAddrV4) -> bool {
        self.relay_eps.contains(ep)
            || (self.state.remote == Some(*ep)
                && !self.own_remote
                && self.relay_ip == Some(*ep.ip()))
    }

    /// The endpoint carrying the 56/68-byte checks (most requests seen),
    /// i.e. the one the RTT samples come from. The player's own endpoints
    /// (`player_eps`) are never it: their checks test another path, so no
    /// sample is credited by them as an endpoint (see [`drain_etw`],
    /// [`check_rtt_owner`]).
    fn stun_endpoint(&self, matcher: &StunMatcher) -> Option<SocketAddrV4> {
        self.endpoints()
            .filter(|e| !(self.player_eps.contains(e) && !self.is_relay_endpoint(e)))
            .max_by_key(|e| matcher.counters(e).requests)
            .filter(|e| matcher.counters(e).requests > 0)
            .or_else(|| self.relay_eps.first().copied())
            .or(self.state.remote)
    }

    /// Forget what belongs to the session that just ended: the player may
    /// come back on another path, and nothing measured on this one may
    /// carry over (an old median, a stall before the first new sample, the
    /// last session's unanswered checks, a relay episode that seems to go
    /// on). `stun_base` is the caller's (it needs the check counters).
    fn end_session(&mut self, t: i128) {
        self.session_start = None;
        self.block_wait.end();
        self.timed_relay = None;
        self.ended_relays
            .retain(|(_, end)| t - *end < ENDED_RELAYS_NS);
        self.ended_relays
            .extend(self.session_relays.drain(..).map(|e| (e, t)));
        self.own_latch = None;
        self.own_relays.clear();
        self.wrapped_in = WrappedStream::default();
        self.game = GamePeer::default();
        self.unseen_since = None;
        self.unseen_logged = false;
        self.on_tcp = false;
        self.tcp_conn = None;
        self.rtt.clear();
        self.tcp_rtt.clear();
        self.last_rtt_ns = 0;
        self.exact_rtt_ns = 0;
        self.min_exact_ms = None;
        self.relay_remote = None;
    }
}

/// Each live player's `own_relays`: those of its `session_relays` that are
/// not among its other endpoints and that no other live player uses
/// (Steam's remote, an attributed relay endpoint, one of its own counted
/// endpoints or a session relay of its own). A shared endpoint counts for nobody, so no
/// packet is credited to two players.
fn own_session_relays(peers: &mut HashMap<SteamId, PeerView>) {
    if peers.values().all(|v| v.session_relays.is_empty()) {
        for v in peers.values_mut().filter(|v| !v.own_relays.is_empty()) {
            v.own_relays.clear();
        }
        return;
    }
    // How many live players use each endpoint, each player once.
    let mut users: HashMap<SocketAddrV4, usize> = HashMap::new();
    for v in peers.values().filter(|v| live(v)) {
        let extra = v
            .session_relays
            .iter()
            .copied()
            .filter(|e| !v.endpoints().any(|o| o == *e));
        for e in v.endpoints().chain(extra) {
            *users.entry(e).or_default() += 1;
        }
    }
    for v in peers.values_mut() {
        let own: Vec<SocketAddrV4> = if live(v) {
            v.session_relays
                .iter()
                .copied()
                .filter(|e| users.get(e) == Some(&1) && !v.endpoints().any(|o| o == *e))
                .collect()
        } else {
            Vec::new()
        };
        v.own_relays = own;
    }
}

/// The `nrep%` column: the share of this PC's checks on the endpoint that
/// got no reply, counted since `base` (the counters when the player's last
/// session ended, `PeerView::stun_base`). `None` before a check this
/// session.
fn session_noreply(c: EndpointCounters, base: Option<&EndpointCounters>) -> Option<f64> {
    let b = base.copied().unwrap_or_default();
    let requests = c.requests.saturating_sub(b.requests);
    let matched = c.matched.saturating_sub(b.matched);
    (requests > 0).then(|| 100.0 * requests.saturating_sub(matched) as f64 / requests as f64)
}

/// Remotes kept per session in `PeerView::session_remotes` (a session
/// switches path a few times at most).
const SESSION_REMOTES: usize = 16;

/// A player's session just ended: the endpoints only it held stop counting
/// for it. Every endpoint of its own set (`player_eps`, all returned for
/// one `player_stream_unattributed` event each) and Steam's remote, the
/// current one and every earlier one of the session (`session_remotes`:
/// the last poll often reports none), unless another player holds them now
/// or the relay step still does (it lets go of `relay_eps` itself).
///
/// Each released endpoint that is the player's own (not a relay's, which
/// everyone shares) is noted in `left`: the game's last packets on it, and
/// the totals its `traffic` entry keeps, stay the player's
/// ([`endpoint_owner`]) instead of turning into an unattributed contact of
/// the game. Checks and RTTs are credited through `by_endpoint` alone, so
/// none reaches a departed player this way.
fn release_departed(
    id: SteamId,
    view: &mut PeerView,
    by_endpoint: &mut HashMap<SocketAddrV4, SteamId>,
    left: &mut LeftEndpoints,
    t: i128,
) -> Vec<SocketAddrV4> {
    let eps = std::mem::take(&mut view.player_eps);
    view.proven.clear();
    let held = |e: &SocketAddrV4, by: &HashMap<SocketAddrV4, SteamId>| {
        by.get(e) == Some(&id) && !view.relay_eps.contains(e)
    };
    let mut note = |e: SocketAddrV4| {
        if !valve::is_relay_address(*e.ip()) {
            left.insert(e, (id, t));
        }
    };
    for e in &eps {
        if held(e, by_endpoint) {
            by_endpoint.remove(e);
            note(*e);
        }
    }
    let remotes = std::mem::take(&mut view.session_remotes);
    for r in view.state.remote.iter().chain(&remotes) {
        if held(r, by_endpoint) {
            by_endpoint.remove(r);
            note(*r);
        }
    }
    eps
}

/// Whose packets an endpoint's `traffic` entry counts: the player a live
/// session maps it to, else the player who last held it and left
/// ([`release_departed`]). For the traffic log and the list of the game's
/// other contacts only.
fn endpoint_owner(
    ep: &SocketAddrV4,
    by_endpoint: &HashMap<SocketAddrV4, SteamId>,
    left: &LeftEndpoints,
) -> Option<SteamId> {
    by_endpoint
        .get(ep)
        .copied()
        .or_else(|| left.get(ep).map(|(id, _)| *id))
}

/// The endpoints of departed players ([`release_departed`]), and those a
/// live player's own set let go of ([`update_players`]): whose each was,
/// and when it was let go.
type LeftEndpoints = HashMap<SocketAddrV4, (SteamId, i128)>;

/// How often a live player's `peer` row is rewritten with no other reason
/// (its `last_seen_ns` is then at most this old if the run ends abruptly).
const PEER_ROW_EVERY_NS: i128 = 30_000_000_000;

/// Whether this poll writes the player's `peer` row: a new session, a new
/// or changed name, or [`PEER_ROW_EVERY_NS`] since the last write. `v` is
/// the view before this poll's update.
fn peer_row_due(v: &PeerView, persona: Option<&str>, t: i128) -> bool {
    v.session_start.is_none()
        || (persona.is_some() && persona != v.persona.as_deref())
        || t - v.peer_row_ns >= PEER_ROW_EVERY_NS
}

/// The live players and their linked endpoints ([`own_ips`]), rebuilt every
/// poll once the player step has run: the owner of every sighting
/// without walking every player met this run.
#[derive(Default)]
struct LiveIps(HashMap<Ipv4Addr, Option<SteamId>>);

impl LiveIps {
    fn rebuild(&mut self, peers: &HashMap<SteamId, PeerView>) {
        self.0.clear();
        for (id, v) in peers.iter().filter(|(_, v)| live(v)) {
            for ip in own_ips(v) {
                // A second player on the address makes it nobody's.
                self.0
                    .entry(ip)
                    .and_modify(|o| {
                        if *o != Some(*id) {
                            *o = None;
                        }
                    })
                    .or_insert(Some(*id));
            }
        }
    }

    /// The one live player `ip` belongs to, if exactly one claims it (two
    /// players behind one address can't be told apart this way), on the
    /// state it was built from.
    fn owner(&self, ip: Ipv4Addr) -> Option<SteamId> {
        self.0.get(&ip).copied().flatten()
    }

    /// Whether no live player other than `id` claims `ip`.
    fn free_for(&self, ip: Ipv4Addr, id: SteamId) -> bool {
        self.0.get(&ip).is_none_or(|o| *o == Some(id))
    }
}

/// Nanoseconds that never step back, on the wall clock's scale at the
/// start of the run: for the leave (`leave.rs`), whose 45 s cap on cutting
/// Steam's traffic a clock set back must not stretch. Logged events keep
/// wall time.
struct MonoClock {
    wall0: i128,
    start: Instant,
}

impl MonoClock {
    fn new() -> Self {
        Self {
            wall0: now_ns(),
            start: Instant::now(),
        }
    }

    fn ns(&self) -> i128 {
        self.wall0 + self.start.elapsed().as_nanos() as i128
    }
}

/// The main loop's pass while a TCP fallback connection is read (its
/// statistics are sampled every pass, `estats.rs`).
const FAST_STEP: Duration = Duration::from_millis(10);
/// The longest sleep otherwise: the stop flag (Ctrl+C, console close) is
/// still seen within this long. Events wait in their queues meanwhile;
/// their kernel timestamps keep every rate and RTT exact.
const IDLE_STEP: Duration = Duration::from_millis(100);

/// How long the main loop sleeps with `left` until the next poll: 10 ms
/// passes only while a TCP fallback connection needs them, else until the
/// poll, in steps of at most [`IDLE_STEP`] (about 10 wake-ups a second
/// instead of 100, with no session too).
fn loop_sleep(tcp_live: bool, left: Duration) -> Duration {
    left.min(if tcp_live { FAST_STEP } else { IDLE_STEP })
}

/// Per-endpoint state idle this long, and used by no live player, is
/// dropped: relay ports and other contacts come and go, and every poll
/// walks these maps. Its last change was logged long before (`log_traffic`
/// writes every change within 5 s).
const PRUNE_IDLE_NS: i128 = 300_000_000_000;
/// How often idle endpoints are looked for.
const PRUNE_EVERY: Duration = Duration::from_secs(60);

/// Drop the state of every endpoint idle for over [`PRUNE_IDLE_NS`] that no
/// live player uses, from every map that mirrors it (`traffic`, the
/// steam.exe maps, `by_endpoint` entries of players no longer live, and the
/// departed players' endpoints in `left`).
/// Returns the endpoints now gone from all of them. The players themselves
/// are kept: they hold the run's per-player history.
fn prune_idle(
    traffic: &mut HashMap<SocketAddrV4, Traffic>,
    side: &mut SteamSide,
    by_endpoint: &mut HashMap<SocketAddrV4, SteamId>,
    left: &mut LeftEndpoints,
    peers: &HashMap<SteamId, PeerView>,
    t: i128,
) -> HashSet<SocketAddrV4> {
    let in_use: HashSet<SocketAddrV4> = peers
        .values()
        .filter(|v| live(v))
        .flat_map(|v| {
            v.endpoints()
                .chain(v.session_relays.iter().copied())
                .chain(v.timed_relay)
        })
        .collect();
    let mut dropped: HashSet<SocketAddrV4> = HashSet::new();
    for map in [&mut *traffic, &mut side.traffic] {
        map.retain(|ep, tr| {
            let keep = in_use.contains(ep) || t - tr.last_any_ns <= PRUNE_IDLE_NS;
            if !keep {
                dropped.insert(*ep);
            }
            keep
        });
    }
    let steam_side = &side.traffic;
    side.rtt.retain(|ep, _| {
        in_use.contains(ep) || steam_side.contains_key(ep) || traffic.contains_key(ep)
    });
    by_endpoint.retain(|ep, id| {
        peers.get(id).is_some_and(live) || traffic.contains_key(ep) || steam_side.contains_key(ep)
    });
    // A departed player's endpoint is remembered while its entry is still
    // counted, and long enough for the game's last packets on it.
    left.retain(|ep, (_, since)| traffic.contains_key(ep) || t - *since <= PRUNE_IDLE_NS);
    dropped.retain(|ep| !traffic.contains_key(ep) && !steam_side.contains_key(ep));
    dropped
}

// ===========================================================================
// `ds3sm-cli monitor`
// ===========================================================================
// Startup steps:
//   1. Ctrl+C handler: set a shared flag instead of killing the process, so
//      the loop can finish cleanly and record a final "stop" event.
//   2. Open the run database and record metadata (version, label, settings).
//   3. Open the GeoIP database (optional: warn and carry on without it).
//   4. Wait for the game to start (the game reader, on unless `--no-game`
//      or `read_game = false`, later opens it read-only; with the `actions`
//      feature, the block-list refresh and the in-game leave also write to
//      it unless switched off in `ds3sm-actions.toml`).
//   5. Connect to Steam.
//   6. Start ETW, calibrate the byte order, tell the trace which PID to watch.
//   7. Loop until Ctrl+C (see the numbered steps inside the loop).
// `ctl` (`view::Control`) carries the stop flag, an optional sink that
// receives one `Snapshot` per poll instead of the printed table, and
// optional commands from a front end. The command line passes the default.
pub fn run(args: MonitorArgs, ctl: Control) -> Result<()> {
    // Declared first, so it is dropped last: after the firewall rules and the
    // run file are cleaned up, on every exit path, a console close may end
    // the process (`win::stop_on_console_close`).
    let _cleanup = win::CleanupGuard;
    // Default file paths point into the data folder, for a front end too.
    let args = args.with_data_paths();
    // Step 1. Make cmd.exe understand the table's clear-screen codes (see
    // win.rs), and keep a click in the console from freezing the loop
    // (QuickEdit, put back at exit).
    win::enable_ansi();
    let _quick_edit = win::quick_edit_off();
    // Ctrl+C twice within 3 s stops: a single stray press (copying text in
    // the console, say) doesn't end a long run. The first press is shown
    // above the table. Closing the console window (or logoff, shutdown)
    // stops at once instead: Windows allows only a few seconds. Both set
    // the caller's stop flag. The handlers are installed once per process
    // and act on this run's flags, so a front end can run the monitor again.
    let stop = Arc::clone(&ctl.stop);
    let armed_ms = Arc::new(AtomicU64::new(0));
    ctrlc_for_run(Arc::clone(&stop), Arc::clone(&armed_ms))?;
    win::stop_on_console_close(Arc::clone(&stop))
        .context("installing the console close handler")?;

    // Step 2. `unwrap_or_else` only builds the default path (in the data
    // folder, `paths.rs`) when `--db` wasn't given. `env!("CARGO_PKG_VERSION")`
    // is filled in at compile time from Cargo.toml.
    let db_path = args.db.clone().unwrap_or_else(|| {
        // A front end can start a run again within the second the last one
        // was started in (a retry right after an error): each run gets a
        // file of its own.
        let mut unix = now_ns() / 1_000_000_000;
        while paths::run_file(unix).exists() {
            unix += 1;
        }
        paths::run_file(unix)
    });
    let store = Store::open(&db_path).context(StopCause::RunFile)?;
    store.set_meta("tool_version", env!("CARGO_PKG_VERSION"))?;
    store.set_meta("started_ns", &now_ns().to_string())?;
    store.set_meta("label", &args.label)?;
    store.set_meta("req_size", &args.req_size.to_string())?;
    store.set_meta("reply_size", &args.reply_size.to_string())?;

    // Step 3. `{e:#}` prints the error together with its context chain.
    let (geodb, geo_used) = match GeoDb::open_default_or(&args.geo) {
        Ok((g, used)) => {
            geolite_hint(&used);
            if let Some(f) = used.file_name() {
                store.set_meta("geo_db", &f.to_string_lossy())?;
            }
            (Some(g), Some(used))
        }
        Err(e) => {
            eprintln!("warning: GeoIP disabled: {e:#}");
            (None, None)
        }
    };
    // A second City database, when both are present, for a second opinion
    // on each player's place (in one run the databases put one player in
    // different countries).
    let geodb2 = geo_used
        .as_deref()
        .and_then(geo::second_city)
        .and_then(|p| GeoDb::open(&p).ok().map(|g| (g, geo::db_label(&p))));
    let geo_labels = (
        geo_used.as_deref().map_or("GeoIP", geo::db_label),
        geodb2.as_ref().map_or("", |g| g.1),
    );
    store.set_meta("geo_db2", geo_labels.1)?;
    // The settings file (`config.rs`), read here and again only when a
    // front end says it changed (`Command::ReloadSettings`).
    let cfg = config::load();
    // Home: the flags, else ds3sm.toml, else estimated from this PC's public
    // address once the first STUN answer arrives (`baseline.rs`).
    let mut home_src = HomeSource::Unknown;
    let home = match (args.home_lat, args.home_lon) {
        (Some(lat), Some(lon)) => {
            home_src = HomeSource::Flags;
            Some(LatLon { lat, lon })
        }
        _ => cfg.home.inspect(|_| home_src = HomeSource::Config),
    };
    // Optional ASN database (relay detector A). Without it, A is logged as "?".
    let asndb = match AsnDb::open(&args.asn) {
        Ok(a) => Some(a),
        Err(e) => {
            eprintln!("note: ASN lookups disabled (relay detector A off): {e:#}");
            None
        }
    };
    store.set_meta("relay_detect", &args.relay_detect.to_string())?;
    store.set_meta("asn_db", if asndb.is_some() { "yes" } else { "no" })?;
    // Optional published VPN and datacenter lists (X4BNet lists_vpn).
    let load_list = |path: &std::path::Path, what: &str| match Ranges::load(path) {
        Ok(r) => Some(r),
        Err(e) => {
            eprintln!("note: {what} list off: {e:#}");
            None
        }
    };
    let lists = NetLists {
        vpn: load_list(&args.vpn_list, "VPN"),
        datacenter: load_list(&args.dc_list, "datacenter"),
    };
    store.set_meta(
        "net_lists",
        &format!(
            "vpn={} datacenter={}",
            lists.vpn.as_ref().map_or(0, Ranges::len),
            lists.datacenter.as_ref().map_or(0, Ranges::len)
        ),
    )?;
    // Shared-exit index across runs (salted hashes only).
    let exits = if args.no_exit_index {
        None
    } else {
        match ExitIndex::open(&args.exit_index) {
            Ok(x) => Some(x),
            Err(e) => {
                eprintln!("note: shared-exit index off: {e:#}");
                None
            }
        }
    };
    store.set_meta("exit_index", if exits.is_some() { "on" } else { "off" })?;
    // How this run file stores addresses (`Store::addr_text`); its tokens
    // use this install's salt, or the run's own when the index is off.
    if let Some(x) = &exits {
        store.set_address_key(x.salt());
    }
    store.mark_addresses()?;
    // Player history and the local block list (`history.rs`).
    // A front end is told why there is none (`Snapshot::history_off`): its
    // block page would otherwise show blocks this run does not enforce.
    let mut history_off = None;
    let mut hist = if args.no_history {
        history_off = Some("switched off for this run (--no-history)".to_owned());
        None
    } else {
        match History::open(&args.players_db) {
            Ok(h) => Some(h),
            Err(e) => {
                eprintln!("note: player history off: {e:#}");
                // The first cause only: the outer ones name the file's path.
                history_off = Some(format!(
                    "the player history could not be opened: {}",
                    e.root_cause()
                ));
                None
            }
        }
    };
    store.set_meta("history", if hist.is_some() { "on" } else { "off" })?;
    if let Some(why) = &history_off {
        store.event(now_ns(), "history_off", why)?;
    }
    // Address blocks compare hashes made with the shared-exit index's salt.
    if exits.is_none() && hist.as_ref().is_some_and(History::has_ip_blocks) {
        eprintln!(
            "note: address blocks are not enforced without the shared-exit index (its salt makes the hashes)"
        );
    }
    let mut last_block_reload = Instant::now();
    let mut ctx = RelayCtx {
        detectors: args.relay_detect,
        asn: asndb.as_ref(),
        geodb: geodb.as_ref(),
        geodb2: geodb2.as_ref().map(|g| &g.0),
        geo_labels,
        home,
        lists: &lists,
        relay_cache: Default::default(),
    };
    // Your own connection (`baseline.rs`): continuous unless --no-baseline;
    // a single STUN request when only the home estimate is needed.
    let continuous = !args.no_baseline;
    let mut prober = (continuous || home.is_none()).then(|| Prober::start(continuous));
    store.set_meta("baseline", if continuous { "on" } else { "off" })?;
    store.set_meta("home_source", home_src.log_name())?;
    let mut base: HashMap<ProbeTarget, Recent> = HashMap::new();
    let mut last_base_log = Instant::now();
    let mut stall: Option<Stall> = None;

    // Step 4. `loop` with `break value` makes the loop itself an expression
    // that produces the PID.
    // Said again whenever Steam starts or closes during the wait.
    let mut steam_missing = None;
    let mut game_pid = loop {
        if stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        let missing = win::find_process(win::STEAM_EXE).is_none();
        if steam_missing != Some(missing) {
            steam_missing = Some(missing);
            publish(
                &ctl,
                Snapshot {
                    phase: Phase::WaitingForGame,
                    steam_missing: missing,
                    history_off: history_off.clone(),
                    ..Default::default()
                },
            );
        }
        // The same process on two looks a second apart: one that is just
        // closing (a run can start right after the last one ended) is not
        // taken for the game.
        let pid = win::find_process(win::DS3_EXE);
        std::thread::sleep(Duration::from_secs(1));
        if let Some(pid) = pid
            && win::find_process(win::DS3_EXE) == Some(pid)
        {
            break pid;
        }
    };
    store.event(now_ns(), "game_pid", &game_pid.to_string())?;
    // The wait for the game can be long, and the file may have been changed
    // meanwhile (by hand, or by a front end's settings page): everything
    // from here on follows the file as it is now. A changed home location
    // is taken up by the reload command.
    let cfg = config::load();
    let no_tcp = args.no_tcp || !cfg.settings.tcp_fallback;
    // What this run takes from the start-only settings, for a front end.
    #[cfg(feature = "game")]
    let read_game = !args.no_game && cfg.settings.read_game;
    let started = crate::view::StartedWith {
        tcp_fallback: !no_tcp && !args.no_etw,
        #[cfg(feature = "game")]
        read_game,
    };

    // Step 5. The Steam client carries the game's P2P packets, so its PID is
    // needed as well. `u32::MAX` means "not found" and matches no packet.
    let mut steam = Steam::init().context(StopCause::NoSteam)?;
    store.set_meta("local_steam_id", &steam.local_id().to_string())?;
    let mut steam_pid = win::find_process(win::STEAM_EXE).unwrap_or(u32::MAX);
    if steam_pid == u32::MAX {
        eprintln!(
            "warning: {} not found; peer traffic won't be counted",
            win::STEAM_EXE
        );
    }
    store.event(now_ns(), "steam_pid", &steam_pid.to_string())?;

    // Step 6. Both branches of the `if` produce a tuple of two `Option`s, so
    // `--no-etw` simply leaves both as `None`.
    let (trace, byte_order) = if args.no_etw {
        (None, None)
    } else {
        // Trace sessions a ds3sm stopped hard left running (a window's
        // keeper does this at its own start, `gui/startup.rs`).
        if ctl.snapshots.is_none() {
            let n = etw::stop_leftover_sessions();
            if n > 0 {
                store.event(now_ns(), "etw_leftover_stopped", &n.to_string())?;
            }
        }
        let t = match etw::start_with(!no_tcp) {
            Ok(t) => t,
            // Without administrator rights that is why; with them the
            // error stands as it is.
            Err(e) if !win::is_admin() => return Err(e.context(StopCause::NotElevated)),
            Err(e) => return Err(e),
        };
        let (bo, _) = etw::calibrate(&t)?;
        store.event(now_ns(), "etw_byte_order", &format!("{bo:?}"))?;
        t.game_pid.store(game_pid, Ordering::Relaxed);
        t.steam_pid.store(steam_pid, Ordering::Relaxed);
        (Some(t), Some(bo))
    };

    // Loop state. The maps are keyed so the code can join Steam's view and ETW's view:
    //   peers:       SteamId  → what is known about that player
    //   by_endpoint: IP:port  → SteamId (filled from Steam, read when ETW
    //                gives an RTT for an endpoint)
    //   traffic:     IP:port  → packet counters and recent timestamps (for
    //                packets/second; see `RateWindow`)
    let mut matcher = StunMatcher::new(StunConfig {
        request_size: args.req_size,
        reply_size: args.reply_size,
        ..Default::default()
    });
    let mut peers: HashMap<SteamId, PeerView> = HashMap::new();
    let mut by_endpoint: HashMap<SocketAddrV4, SteamId> = HashMap::new();
    //   left_eps: IP:port → the departed player who last held it (so its
    //             last packets and totals stay that player's)
    let mut left_eps: LeftEndpoints = HashMap::new();
    let mut traffic: HashMap<SocketAddrV4, Traffic> = HashMap::new();
    let mut side = SteamSide {
        traffic: HashMap::new(),
        rtt: HashMap::new(),
        window: args.window,
    };
    let interval = Duration::from_millis(args.interval_ms);
    let mut next_poll = Instant::now();
    let mut poll_gaps = PollGaps::default();
    let mut last_pid_check = Instant::now();
    let mut last_traffic_log = Instant::now();
    let mut last_overhead_log: Option<Instant> = None;
    // Idle endpoint state is dropped about once a minute (`prune_idle`).
    let mut last_prune = Instant::now();
    // Who each live player is, for the relay header reading.
    let mut live_ips = LiveIps::default();
    // The leave's clock (`MonoClock`): never set back.
    let mono = MonoClock::new();
    // TCP fallback state, on by default (off with `--no-tcp` or
    // `tcp_fallback = false` in ds3sm.toml), ETW needed. Separate from every
    // UDP structure above (`tcp.rs`).
    let mut tcp_paths =
        (!no_tcp && trace.is_some()).then(|| TcpPaths::new(args.req_size, args.reply_size));
    // Steam's server connection and downloads, dropped in ETW's callback once
    // settled as nobody's peer (`etw::TcpSkip`).
    let mut tcp_skip = trace
        .as_ref()
        .and_then(|t| t.tcp_skip.clone())
        .map(etw::TcpSkip::new);
    if tcp_paths.is_some() {
        store.set_meta("tcp_fallback", "on")?;
    }
    // Location links for relayed players (`playerip.rs`): ETW timing, plus
    // relay wrapper headers (`pktcap.rs`, on unless `--no-relay-header`).
    let mut players = playerip::Matcher::default();
    let mut hdr = RelayHeader::new(!args.no_relay_header && trace.is_some(), &store)?;
    // Steam-block enforcement (`enforce.rs`), on unless `--no-enforce` or
    // `enforce = false` in ds3sm.toml (either turns it off); firewall rules
    // need an elevated terminal. Rules an earlier run left behind are
    // removed whenever the terminal is elevated.
    let no_enforce = args.no_enforce || !cfg.settings.enforce;
    let elevated = win::is_admin();
    let mut enforcer = match enforce::start_mode(no_enforce, elevated) {
        enforce::StartMode::Enforce => {
            let (e, leftovers) = Enforcer::new(enforce::Netsh);
            if leftovers {
                store.event(now_ns(), "enforce_leftovers_removed", "")?;
            }
            store.set_meta("enforce", "on")?;
            Some(e)
        }
        enforce::StartMode::ClearLeftovers => {
            if enforce::Rules::clear(&mut enforce::Netsh) {
                store.event(now_ns(), "enforce_leftovers_removed", "")?;
            }
            None
        }
        enforce::StartMode::Unelevated => {
            if !no_enforce {
                println!(
                    "note: not elevated, so blocked players can't be enforced (firewall rules need admin)"
                );
            }
            println!("{}", enforce::leftover_hint());
            None
        }
    };
    // "Leave session" (`leave.rs`, `Command::Leave`): a manual command, so
    // available whenever elevated, even with enforcement off. Creating it
    // removes `ds3sm-leave` rules an earlier run left behind; `finish` (or
    // `Drop`, on an error exit) removes this run's.
    let mut leaver = if elevated {
        let (l, leftovers) = leave::Leaver::new(leave::SteamP2p(firewall::LEAVE_RULE_NAME));
        if leftovers {
            store.event(now_ns(), "leave_leftovers_removed", "")?;
        }
        Some(l)
    } else {
        None
    };
    // The players the leave in progress is cutting.
    let mut leave_peers: Vec<SteamId> = Vec::new();
    // "Probably blocked you" (`monitor/blocked_me.rs`), with the settings.
    let mut blocked_me = BlockedMe::new(cfg.settings.block_back, cfg.settings.blocked_me_keep);
    if cfg.settings.blocked_me_keep && hist.is_none() {
        println!(
            "note: blocked_me_keep needs the player history; marks are kept for this run only"
        );
    }
    let restored = blocked_me.restore(hist.as_ref())?;
    if restored > 0 {
        store.event(now_ns(), "blocked_me_restored", &restored.to_string())?;
    }
    // Temporary Steam blocks (`monitor/temp_block.rs`), kept in the player
    // history across runs.
    let mut temp_blocks = TempBlocks::new();
    let mut avatars = Avatars::default();
    let mut block_names = SteamBlockNames::default();
    let mut game_blocked: Option<Arc<HashSet<SteamId>>> = None;
    if let Some(n) = temp_blocks.sync(hist.as_ref())?.filter(|n| *n > 0) {
        store.event(now_ns(), "temp_block_restored", &n.to_string())?;
    }
    // The thorough check (`monitor/check.rs`, `Command::ThoroughCheck`).
    let mut check = CheckRunner::default();

    // Borderless window (`borderless.rs`), with `--borderless` or
    // `borderless = true` in ds3sm.toml.
    let mut keeper =
        (args.borderless || cfg.settings.borderless).then(crate::borderless::Keeper::new);
    store.set_meta("borderless", if keeper.is_some() { "on" } else { "off" })?;
    // The monitor's highest refresh rate while the game is in front
    // (`refresh.rs`), with `max_refresh = true` in ds3sm.toml.
    let mut refresh = cfg.settings.max_refresh.then(crate::refresh::Holder::start);
    store.set_meta("max_refresh", if refresh.is_some() { "on" } else { "off" })?;

    // Game reader (`gameview.rs`, `game` feature), on unless `--no-game` or
    // `read_game = false` in ds3sm.toml: read-only.
    let mut gview = GameHook::start(&args, &cfg.settings, &store)?;
    // Shared copies, unless `owner_reader = false` in ds3sm.toml.
    let mut shared = SharedCopies::start(&cfg.settings, &store)?;
    // The game's connection list knows the local account by this ID.
    #[cfg(feature = "game")]
    gview.set_local(steam.local_id());
    // Game writes and calls (`monitor/hooks_actions.rs`, `actions` feature
    // only): the name check once.
    let mut acts = ActionsHook::start(&store, gview.reader_on())?;
    // Accounts to ask Steam about beyond the coplay list (see
    // `Steam::active_peers_with`): every blocked account (Steam's list and
    // ds3sm's own), re-read every `blocked_refresh_every`, plus the IDs in
    // the game's slots each poll.
    let mut watch: Vec<SteamId> = Vec::new();
    let mut watch_at: Option<Instant> = None;
    // Steam's block list alone, from the same read (for temporary blocks).
    let mut steam_blocked: HashSet<SteamId> = HashSet::new();
    let mut offlist_logged: HashSet<SteamId> = HashSet::new();
    // Whether a poll has listed Steam's sessions yet: the sessions the
    // first one finds were there before the monitor.
    let mut polled = false;

    // Main loop. ETW events are drained every pass (every ~10 ms while a
    // TCP fallback connection is read, else up to 100 ms apart, `loop_sleep`),
    // but Steam is polled and the table redrawn only every `interval`
    // (default 500 ms). Packet timestamps are taken by the kernel, so
    // draining late never distorts RTT. Steam state changes slowly, so
    // polling it often would be wasted work. Each drain and each poll writes
    // the run file in one transaction (`Store::batch`).
    while !stop.load(Ordering::SeqCst) {
        let drain_batch = store.batch()?;
        // 1. Drain ETW events.
        if let (Some(t), Some(bo)) = (&trace, byte_order) {
            drain_etw(
                t,
                bo,
                game_pid,
                steam_pid,
                (args.req_size, args.reply_size),
                &mut matcher,
                &mut traffic,
                &mut side,
                &by_endpoint,
                &mut peers,
                &store,
            )?;
        }
        // 1a. Relay wrapper headers.
        hdr.drain(&mut players, &mut peers, &by_endpoint, &live_ips, &store)?;
        // 1b. Drain TCP fallback events (on unless `--no-tcp`).
        if let (Some(t), Some(bo), Some(tp)) = (&trace, byte_order, tcp_paths.as_mut()) {
            drain_tcp(
                t,
                bo,
                steam_pid,
                tp,
                tcp_skip.as_mut(),
                &by_endpoint,
                &store,
            )?;
            // Read the fallback connections' TCP statistics every pass
            // (~10 ms) so individual RTT samples are seen (`estats.rs`).
            let now = now_ns();
            for c in peers.values_mut().filter_map(|v| v.tcp_conn.as_mut()) {
                if let Ok(s) = estats::read(&c.row) {
                    c.min.update(s, now);
                    c.latest = Some(s);
                }
            }
        }

        drain_batch.commit()?;

        let now = Instant::now();
        if now < next_poll {
            let tcp_live = peers.values().any(|v| v.tcp_conn.is_some());
            std::thread::sleep(loop_sleep(tcp_live, next_poll - now));
            continue;
        }
        let _poll_batch = store.batch()?;
        next_poll += interval;
        if Instant::now() > next_poll {
            next_poll = Instant::now() + interval;
        }
        if let Some(gap) = poll_gaps.poll(Instant::now(), interval) {
            store.event(now_ns(), "poll_gap", &gap)?;
        }

        // 1c. Requests from a front end (`view::Command`): block-list changes
        //     now; the rest once this poll's state is known (step 4f).
        let requests = drain_commands(ctl.commands.as_ref(), hist.as_mut(), &store, now_ns())?;

        // 2. Follow game restarts.
        if last_pid_check.elapsed() > Duration::from_secs(5) {
            last_pid_check = Instant::now();
            match win::find_process(win::DS3_EXE) {
                Some(pid) if pid != game_pid => {
                    game_pid = pid;
                    store.event(now_ns(), "game_pid", &pid.to_string())?;
                    gview.detach(&store, now_ns())?;
                    if let Some(t) = &trace {
                        t.game_pid.store(pid, Ordering::Relaxed);
                    }
                }
                // Not found twice, a second apart: one failed look at the
                // process list does not end the run.
                None if {
                    std::thread::sleep(Duration::from_secs(1));
                    win::find_process(win::DS3_EXE).is_some()
                } => {}
                None => {
                    store.event(now_ns(), "game_exit", "")?;
                    publish(
                        &ctl,
                        Snapshot {
                            phase: Phase::GameExited,
                            ..Default::default()
                        },
                    );
                    break;
                }
                _ => {}
            }
            // Same for the Steam client (it can restart while the game runs).
            if let Some(pid) = win::find_process(win::STEAM_EXE)
                && pid != steam_pid
            {
                steam_pid = pid;
                store.event(now_ns(), "steam_pid", &pid.to_string())?;
                if let Some(t) = &trace {
                    t.steam_pid.store(pid, Ordering::Relaxed);
                }
            }
        }

        // 2b. Keep the window borderless (checked once a second).
        if let Some(k) = keeper.as_mut()
            && let Some((kind, detail)) = k.step(game_pid)
        {
            store.event(now_ns(), kind, &detail)?;
        }
        // 2c. What the refresh-rate holder has done (it acts by itself).
        if let Some(r) = refresh.as_ref() {
            for (kind, detail) in r.step(game_pid) {
                store.event(now_ns(), kind, &detail)?;
            }
        }

        // 3. Poll Steam.
        steam.run_callbacks();
        let t = now_ns();
        // Ticket validations that reached this program's own Steam
        // connection: who owns each joining player's copy (`lender.rs`).
        shared.validations(&steam.validations(), &store, t)?;
        // For each live peer: fetch the name, record that they were seen, update
        // the in-memory view, log the state only if it changed, and remember
        // which endpoint belongs to them. (Geolocation waits until the relay
        // step has decided whether that endpoint is the player or a relay.)
        // `or_insert_with(|| ...)` only builds the default `PeerView` when
        // the peer is new.
        let every = blocked_refresh_every(temp_blocks.tracking());
        if watch_at.is_none_or(|w| w.elapsed() >= every) {
            watch_at = Some(Instant::now());
            watch = steam.blocked_list();
            steam_blocked = watch.iter().copied().collect();
            if let Some(h) = hist.as_ref() {
                // The list and every account linked to a blocked one
                // (cached; no query).
                watch.extend(h.watch_ids());
            }
        }
        let mut extra = watch.clone();
        // Players blocked back are asked about directly too.
        extra.extend(blocked_me.back().keys());
        gview.extend_watch(&mut extra);
        let (active, offlist) = steam.active_peers_with(&extra);
        for id in &offlist {
            if offlist_logged.insert(*id) {
                store.event(t, "session_offlist", &id.to_string())?;
            }
        }
        for (id, st) in &active {
            let persona = steam.persona(*id);
            let view = peers
                .entry(*id)
                .or_insert_with(|| PeerView::new(st.clone(), args.window));
            // The `peer` row: written when the session starts or the name
            // changes, and every `PEER_ROW_EVERY_NS` (its `last_seen_ns`
            // ends an open one-sided stretch in the run summary); the
            // session's last poll is written when it ends, and at exit.
            if peer_row_due(view, persona.as_deref(), t) {
                store.upsert_peer(*id, persona.as_deref(), t)?;
                view.peer_row_ns = t;
            }
            view.last_active_ns = t;
            if persona.is_some() {
                view.persona = persona;
            }
            // (Whether the player is blocked is decided in step 4b'', once
            // the relay step knows which addresses are the player's own.)
            if view.session_start.is_none() {
                view.session_start = Some(t);
                view.last_session_start = Some(t);
                if !polled {
                    // Already connected when the monitor started: when
                    // they were blocked can't be known (`block_wait.rs`).
                    view.block_wait.begin_unknown();
                }
                view.hist_noted.clear();
                view.hist_place_key = None;
                view.hist_hashes = 0;
                view.addr_hashes.clear();
                view.game_in_since = None;
                view.saw_game_traffic = false;
                view.slot_held = None;
                if let Some(h) = &hist {
                    view.prior = h.begin_session(*id, t)?;
                    // A prior with no meetings: a new player the user noted.
                    if let Some(p) = view.prior.as_ref().filter(|p| p.times_met > 0) {
                        store.event(t, "player_met_before", &format!("{id} {}", p.times_met))?;
                    }
                }
            }
            // Looked up without copying the name: it is known on most polls.
            if let (Some(h), Some(p)) = (&hist, &view.persona)
                && !view
                    .hist_noted
                    .iter()
                    .any(|(k, n)| *k == history::STEAM_NAME && n == p)
            {
                h.record(*id, history::STEAM_NAME, p, t)?;
                view.hist_noted.insert((history::STEAM_NAME, p.clone()));
            }
            view.state = st.clone();
            if view.last_logged_state.as_ref() != Some(st) {
                store.insert_state(t, *id, st)?;
                view.last_logged_state = Some(st.clone());
            }
            // "Probably blocked you": the session starts for the tracker
            // when Steam first calls it active, and ends when it no longer
            // is (`monitor/blocked_me.rs`).
            let cut = cut_by_us(view, leave_peers.contains(id), t);
            blocked_me.observe(
                *id,
                view,
                st.active && !st.connecting,
                cut,
                hist.as_ref(),
                &store,
                t,
            )?;
            if let Some(remote) = st.remote {
                by_endpoint.insert(remote, *id);
            }
        }
        // `current` = the Steam IDs that are live right now.
        // Peers that left: log a final inactive state once.
        let current: Vec<SteamId> = active.iter().map(|(id, _)| *id).collect();
        let live_now: HashSet<SteamId> = current.iter().copied().collect();
        for (id, view) in peers.iter_mut() {
            // The player's own endpoints, as the end below lets them go (the
            // `nrep%` baseline counts them too).
            let mut stream_eps: Vec<SocketAddrV4> = Vec::new();
            // Steam's remotes of the session, as they were before the end
            // lets them go: the last poll often reports none, and the
            // checks of a direct player ran on them.
            let mut remotes: Vec<SocketAddrV4> = Vec::new();
            if !live_now.contains(id) && (view.state.active || view.state.connecting) {
                view.state.active = false;
                view.state.connecting = false;
                store.insert_state(t, *id, &view.state)?;
                view.last_logged_state = Some(view.state.clone());
                store.event(t, "peer_left", &id.to_string())?;
                log_session_ports(*id, view, &store, t)?;
                // The session's own endpoints end with it.
                players.session_ended(*id, t);
                remotes.clone_from(&view.session_remotes);
                stream_eps = release_departed(*id, view, &mut by_endpoint, &mut left_eps, t);
                for e in &stream_eps {
                    let e = store.ep_text(*e);
                    store.event(t, "player_stream_unattributed", &format!("{id} {e}"))?;
                }
            }
            // The session's end, once (a player who left costs nothing on
            // later polls).
            if !live_now.contains(id) && view.session_start.is_some() {
                // The tracker's session ends with Steam's.
                let cut = cut_by_us(view, leave_peers.contains(id), t);
                blocked_me.end(*id, view, cut, false, hist.as_ref(), &store, t)?;
                // The `peer` row with the session's last live poll.
                store.upsert_peer(*id, None, view.last_active_ns)?;
                view.peer_row_ns = view.last_active_ns;
                // The check counters so far on this session's endpoints:
                // the next session's `nrep%` starts from them.
                let base: HashMap<SocketAddrV4, EndpointCounters> = view
                    .rate_endpoints()
                    .chain(stream_eps.iter().copied())
                    .chain(remotes.iter().copied())
                    .map(|e| (e, matcher.counters(&e)))
                    .collect();
                view.end_session(t);
                view.stun_base = base;
                // A shared relay endpoint ends with the session (step 3b
                // looks at live players only).
                if view.shared_remote {
                    view.shared_remote = false;
                    let remote = store.opt_ep_text(view.state.remote);
                    store.event(t, "remote_shared_end", &format!("{id} {remote}"))?;
                }
            }
        }

        // 3b. Two live players on one relay endpoint (see `shared_remote`).
        for (id, st) in &active {
            let sharers = st.remote.map(|r| reporters(&peers, r)).unwrap_or_default();
            let is_shared = sharers.len() > 1;
            if let Some(v) = peers.get_mut(id)
                && v.shared_remote != is_shared
            {
                if is_shared {
                    players.endpoint_shared(&sharers, t);
                }
                v.shared_remote = is_shared;
                let kind = if is_shared {
                    "remote_shared"
                } else {
                    "remote_shared_end"
                };
                let remote = store.opt_ep_text(st.remote);
                store.event(t, kind, &format!("{id} {remote}"))?;
            }
        }

        // 4. Relays: run the detectors, attribute relay endpoints, place the relay.
        update_relays(
            &active,
            &mut peers,
            &mut by_endpoint,
            &mut traffic,
            &side,
            &ctx,
            &store,
            t,
        )?;

        // 4b. Location links for relayed players.
        hdr.guard(&store)?;
        update_players(
            &active,
            &mut peers,
            &mut by_endpoint,
            &mut left_eps,
            &mut players,
            &side,
            &ctx,
            exits.as_ref(),
            &store,
            t,
        )?;

        // The session relay endpoints each player alone uses count for its
        // rates from here on, and the relay header reading asks the live
        // players as they now stand.
        own_session_relays(&mut peers);
        live_ips.rebuild(&peers);

        // 4b'. Sessions whose two directions take different paths.
        update_one_sided(&mut peers, &traffic, &side, &store, t)?;

        polled = true;

        // 4b''. Who is blocked: on Steam, on ds3sm's list, through a linked
        //       account, by a blocked address hash, or blocked back.
        update_blocks(
            &live_now,
            &mut peers,
            |id| steam.i_blocked(id),
            hist.as_ref(),
            exits.as_ref(),
            blocked_me.back(),
            &ctx,
            &store,
            t,
        )?;

        // 4c. Enforce the blocks of step 4b'': every path to a blocked player,
        //     at once; a block made during the session waits for its end
        //     ([`HOLD_NEW_BLOCKS`], `monitor/block_wait.rs`).
        if let Some(enf) = enforcer.as_mut() {
            let rates = (&traffic, &side);
            enforce_blocks(enf, &active, &live_now, &mut peers, rates, &ctx, &store, t)?;
        }

        // 4d. Game slots: who is in the world, matched to Steam's sessions
        //     (`game` feature).
        gview.poll(
            &live_now,
            |id| steam.i_blocked(id) || hist.as_ref().is_some_and(|h| h.is_blocked(id)),
            &store,
            t,
        )?;
        // Shared copies: the session list, for the answers that waited for
        // their player and the players with none.
        shared.poll(&live_now, |id| gview.owner_miss_note(id), &store, t)?;
        // The players the game's connection list has before Steam reports
        // their session, against the same live sessions the table shows,
        // and their Steam names (`game` feature; never waits).
        gview.refresh_entries(&live_now, t, |id| steam.persona(id));
        // Whether the optional hook saw each live player in the game this
        // session (`None` when it has nothing to say).
        for id in &current {
            if let Some(v) = peers.get_mut(id) {
                v.slot_held = merge_slot(v.slot_held, gview.held_game_slot(*id));
            }
        }

        // 4d'. Temporary Steam blocks: Steam's block list from the watch-list
        //      read, and the game's own list when the optional hook knows it
        //      (`monitor/temp_block.rs`, at most once a second).
        temp_blocks.sync(hist.as_ref())?;
        temp_blocks.learn_names(|id| steam.persona(id));
        temp_blocks.step(
            &steam_blocked,
            gview.game_blocked(),
            hist.as_ref(),
            &store,
            t,
        )?;
        // 4d''. The game's block list follows a Steam block or unblock now
        //       (`actions` feature: one write when Steam's list changed and
        //       the game's has not followed).
        let hold = peers.values().any(|v| v.block_wait.holds_game_refresh());
        acts.poll(&steam_blocked, &gview, hold, &store, t)?;

        // 4f. Leave session: hold the rules until Steam has let go of every
        //     player it cut (`leave.rs`), or follow the optional hook's own
        //     leave the same way; then carry out the requests read in step
        //     1c. The leave runs on `mono` (its 45 s cap can't stretch when
        //     the clock is set back); its events keep wall time.
        let tm = mono.ns();
        let any = active
            .iter()
            .any(|(id, st)| leave_peers.contains(id) && (st.active || st.connecting));
        let step = acts
            .poll_leave(any, tm, t)
            .or_else(|| leaver.as_mut().and_then(|lv| lv.poll(any, tm)));
        match step {
            None | Some(leave::LeaveStep::Holding) => {}
            Some(leave::LeaveStep::Done { ms }) => {
                store.event(t, "leave_done", &ms.to_string())?;
                leave_peers.clear();
            }
            Some(leave::LeaveStep::TimedOut) => {
                let still = active
                    .iter()
                    .filter(|(id, _)| leave_peers.contains(id))
                    .count();
                store.event(t, "leave_timeout", &format!("players {still}"))?;
                leave_peers.clear();
            }
        }
        for cmd in requests {
            let done = match cmd {
                Command::Leave => {
                    let idle = leaver.as_ref().is_none_or(|lv| lv.running().is_none())
                        && acts.leaving().is_none();
                    // The firewall leave below runs only with both: the
                    // hook's fallback text says the same.
                    let can_cut = leaver.is_some() && !active.is_empty();
                    if !idle {
                        false
                    } else if acts.try_leave(&gview, can_cut, &store, t, tm)? {
                        leave_started(&active, &mut leave_peers, acts.leave_tag(true), &store, t)?;
                        true
                    } else {
                        match leaver.as_mut() {
                            Some(lv) if !active.is_empty() => start_leave(
                                lv,
                                &active,
                                &mut leave_peers,
                                acts.leave_tag(false),
                                &store,
                                (t, tm),
                            )?,
                            _ => false,
                        }
                    }
                }
                Command::ClearBlockedMe => {
                    let n = blocked_me.clear_all(hist.as_ref())?;
                    store.event(t, "blocked_me_cleared_all", &n.to_string())?;
                    true
                }
                Command::ThoroughCheck => check.start(
                    prober.as_ref().and_then(Prober::relay),
                    stun_relays(&traffic, &side),
                    ctx.home,
                    t,
                ),
                Command::TempBlock(id) => {
                    temp_blocks.request(id, &steam_blocked, hist.as_ref(), &store, t)?
                }
                // The file as it is now: what a running monitor can follow
                // changes here; the rest of it waits for the next start.
                Command::ReloadSettings => {
                    let new = config::load();
                    let mut said: Vec<&str> = Vec::new();
                    let want = !args.no_enforce && new.settings.enforce;
                    match enforce_change(want, enforcer.is_some(), elevated) {
                        EnforceChange::Start => {
                            let (e, leftovers) = Enforcer::new(enforce::Netsh);
                            if leftovers {
                                store.event(t, "enforce_leftovers_removed", "")?;
                            }
                            enforcer = Some(e);
                            said.push("enforce on");
                        }
                        EnforceChange::Stop => {
                            // Every rule of this run goes with it.
                            if let Some(mut e) = enforcer.take() {
                                e.finish();
                            }
                            for v in peers.values_mut() {
                                v.enforced = 0;
                            }
                            said.push("enforce off");
                        }
                        EnforceChange::Keep => {}
                    }
                    let (back, keep) = (new.settings.block_back, new.settings.blocked_me_keep);
                    if blocked_me.set_options(back, keep, hist.as_ref())? {
                        said.push(if back {
                            "block_back on"
                        } else {
                            "block_back off"
                        });
                        said.push(if keep {
                            "blocked_me_keep on"
                        } else {
                            "blocked_me_keep off"
                        });
                    }
                    let want = args.borderless || new.settings.borderless;
                    if want && keeper.is_none() {
                        keeper = Some(crate::borderless::Keeper::new());
                        said.push("borderless on");
                    } else if !want && let Some(k) = keeper.take() {
                        // The game's window gets its frame back.
                        if let Some((kind, detail)) = k.release(game_pid) {
                            store.event(t, kind, &detail)?;
                        }
                        said.push("borderless off");
                    }
                    if new.settings.max_refresh && refresh.is_none() {
                        refresh = Some(crate::refresh::Holder::start());
                        said.push("max_refresh on");
                    } else if !new.settings.max_refresh && refresh.take().is_some() {
                        // Dropped: the desktop's own mode is put back.
                        said.push("max_refresh off");
                    }
                    // Shared copies ("Find shared copies"): Steam's answers
                    // are taken, or not, from now on (`lender::Owners`).
                    if shared.set_on(new.settings.owner_reader) {
                        said.push(if new.settings.owner_reader {
                            "owner_reader on"
                        } else {
                            "owner_reader off"
                        });
                    }
                    // A home location written into the file replaces an
                    // estimate at once (the flags still win). One taken out
                    // stays in use until the next start, when the estimate
                    // is made again.
                    if home_src != HomeSource::Flags
                        && let Some(loc) = new.home
                        && ctx.home != Some(loc)
                    {
                        ctx.home = Some(loc);
                        home_src = HomeSource::Config;
                        store.set_meta("home_source", home_src.log_name())?;
                        // Distances from the new home, from the places found.
                        for (id, v) in peers.iter_mut() {
                            rehome(v, *id, ctx.home, &store)?;
                        }
                        said.push("home config");
                    }
                    store.event(t, "settings_reloaded", &said.join(", "))?;
                    // The actions' switches (`ds3sm-actions.toml`), logged
                    // on their own as `actions_reloaded` when they changed.
                    acts.reload(&store, t)?;
                    true
                }
                // A block-list refresh by hand: logged by the hook as
                // `block_refresh_manual <outcome>`.
                #[cfg(feature = "actions")]
                Command::RefreshBlockList => {
                    // `hold` from step 4d'': no command changes a wait.
                    acts.refresh_now(&gview, hold, &store, t)?;
                    true
                }
                // Carried out in `drain_commands`.
                Command::Block(_) | Command::Unblock(_) => continue,
            };
            let kind = if done { "command" } else { "command_ignored" };
            store.event(t, kind, &cmd.log_detail())?;
        }
        // A thorough check that just finished.
        if let Some((results, verdict)) = check.poll(t) {
            store.event(t, "thorough_check", &check::log_detail(results, verdict))?;
        }

        // 4e. Your own connection, and the home estimate (`baseline.rs`).
        if let Some(pr) = prober.as_mut() {
            if pr.relay().is_none()
                && let Some(ip) = steam_stun_relay(&traffic, &side)
            {
                pr.set_relay(ip);
                store.event(t, "baseline_relay", &store.addr_text(ip))?;
            }
            while let Ok(msg) = pr.rx.try_recv() {
                match msg {
                    baseline::Msg::PublicIp(ip) => {
                        // Used once, in memory: the address is never stored.
                        // An address on a VPN, datacenter or satellite network
                        // places the exit, not this PC: no estimate then.
                        let own_kind = ctx.home.is_none().then(|| {
                            let asn = ctx.asn.and_then(|db| db.lookup(IpAddr::V4(ip)));
                            geo::classify(
                                ip,
                                asn.as_ref().map(|(n, org)| (*n, org.as_deref())),
                                ctx.lists,
                            )
                        });
                        if let Some(Some(k)) = own_kind {
                            home_src = HomeSource::OwnNetwork(k);
                            store.set_meta("home_source", home_src.log_name())?;
                            store.event(t, "home_skipped", k.log_name())?;
                        } else if ctx.home.is_none()
                            && let Some(g) = ctx.geodb.and_then(|db| db.lookup(IpAddr::V4(ip)))
                            && let Some(loc) = g.location
                        {
                            ctx.home = Some(loc);
                            home_src = HomeSource::Estimate(g.accuracy_km);
                            store.set_meta("home_source", home_src.log_name())?;
                            store.event(
                                t,
                                "home_estimated",
                                &g.accuracy_km
                                    .map_or("-".into(), |a| format!("radius {a} km")),
                            )?;
                            // Distances, now that the home is known.
                            for (id, v) in peers.iter_mut() {
                                rehome(v, *id, ctx.home, &store)?;
                            }
                        }
                    }
                    baseline::Msg::Probe {
                        target,
                        t_ns,
                        rtt_ms,
                    } => base.entry(target).or_default().push(t_ns, rtt_ms),
                }
            }
        }
        if last_base_log.elapsed() >= Duration::from_secs(10) {
            last_base_log = Instant::now();
            for (tg, r) in &base {
                let (n, lost, med, max) = r.stats_since(t - 10_000_000_000);
                if n > 0 {
                    store.insert_baseline(t, tg.as_str(), n, lost, med, max)?;
                }
            }
        }

        // 5. Place the player, unless Steam's remote turned out to be a relay
        //    (then use the player's linked address, if any).
        for (id, st) in &active {
            let (Some(view), Some(remote)) = (peers.get_mut(id), st.remote) else {
                continue;
            };
            if view.remote_is_relay(&ctx.detectors) {
                if let Some(l) = view.player_link {
                    if view.geo_ip != Some(l.ip) {
                        locate(view, *id, SocketAddrV4::new(l.ip, 0), &ctx, &store, t)?;
                    }
                    continue;
                }
                // An address first taken for the player can turn out to be a
                // relay (pattern evidence needs a few seconds of traffic).
                if view.geo_ip == Some(*remote.ip()) {
                    view.geo = None;
                    view.geo_ip = None;
                    view.distance_km = None;
                    view.bound_ms = None;
                    store.delete_geo(*id, GeoSubject::Peer)?;
                    let remote = store.ep_text(remote);
                    store.event(t, "geo_reclassified", &format!("{id} {remote} relay"))?;
                }
            } else if view.geo_ip != Some(*remote.ip()) {
                locate(view, *id, remote, &ctx, &store, t)?;
            }
        }

        // 5a. Inflated ping on a direct path (`netclass::inflated`).
        for (id, _) in &active {
            let Some(v) = peers.get_mut(id) else { continue };
            if v.inflated
                || v.net_kind.is_some()
                || v.evidence.relayed(&ctx.detectors)
                || v.on_tcp
                || v.geo.is_none()
            {
                continue;
            }
            // The bound first: without it the summary isn't made.
            if let Some(b) = v.bound_ms
                && let Some(s) = v.rtt.summary()
                && netclass::inflated(s.min, b, s.n)
            {
                v.inflated = true;
                store.event(
                    t,
                    "player_network",
                    &format!("{id} inflated_ping {:.1} {:.1}", s.min, b),
                )?;
            }
        }

        // 5b. Unseen path: active session, no UDP from the player.
        for (id, st) in &active {
            let Some(view) = peers.get_mut(id) else {
                continue;
            };
            let pps_in: f64 = view
                .endpoints()
                .map(|e| ep_rates(&e, &traffic, &side, t).0)
                .sum();
            // Game traffic this session ("probably blocked you"), from the
            // same rates: the player's own forwarded packets on a relay
            // endpoint another player shares, else the larger reading.
            let wrapped = view.wrapped_in.reading(t).map_or(0.0, |(p, _)| p);
            let game_in = if view.shared_remote {
                wrapped
            } else {
                pps_in.max(wrapped)
            };
            view.game_in_since =
                game_traffic_step(view.game_in_since, st.active && !st.connecting, game_in, t);
            if view
                .game_in_since
                .is_some_and(|s| t - s > blocked_me::GAME_TRAFFIC_NS)
            {
                view.saw_game_traffic = true;
            }
            // Relayed by Steam's flag with no relay endpoint found yet is its
            // own case ("yes" in the table), not an unseen path.
            let relay_unfound = view.evidence.relayed(&ctx.detectors) && view.relay_eps.is_empty();
            // TCP fallback (unless `--no-tcp`): no UDP from the player, but TCP
            // data arriving on Steam's reported endpoint. Then the row is
            // measured from TCP, so it isn't an unseen path.
            let on_tcp = tcp_paths.as_ref().is_some_and(|tp| {
                on_tcp_fallback(pps_in, st.remote.is_some_and(|r| tp.receiving(&r, t)))
            });
            if on_tcp != view.on_tcp {
                let remote = store.opt_ep_text(st.remote);
                let kind = if on_tcp {
                    "tcp_fallback"
                } else {
                    "tcp_fallback_end"
                };
                store.event(t, kind, &format!("{id} {remote}"))?;
                view.on_tcp = on_tcp;
            }
            // TCP statistics are read only while the fallback carries the
            // session; when it ends, the connection is let go (which also
            // ends the main loop's fast steps for it).
            match st.remote {
                Some(r) if on_tcp => tcp_rtt_step(view, *id, r, steam_pid, &store, t)?,
                _ => view.tcp_conn = None,
            }
            view.unseen_since = unseen_step(
                view.unseen_since,
                st.active && !st.connecting && !relay_unfound && !on_tcp,
                pps_in,
                t,
            );
            let unseen = path_unseen(view.unseen_since, t);
            if unseen != view.unseen_logged {
                let remote = store.opt_ep_text(st.remote);
                let kind = if unseen { "path_unseen" } else { "path_seen" };
                store.event(t, kind, &format!("{id} {remote}"))?;
                view.unseen_logged = unseen;
            }
        }

        // 5a2. Several players stalled at once: likely cause from the
        //      baseline around that moment (re-judged while it lasts, as the
        //      baseline probes arrive).
        let stalled = stalled_peers(&peers, &current, t);
        let judge = |base: &HashMap<ProbeTarget, Recent>, at: i128| {
            let bad = |tg| {
                base.get(&tg)
                    .filter(|r| !r.is_empty())
                    .map(|r| r.bad_near(at, 3_000_000_000))
            };
            baseline::verdict(bad(ProbeTarget::Router), bad(ProbeTarget::Relay))
        };
        if stalled.len() >= 2 {
            match stall.as_mut() {
                Some(s) if s.active => {
                    s.n = s.n.max(stalled.len());
                    s.verdict = judge(&base, s.at);
                }
                _ => {
                    let v = judge(&base, t);
                    store.event(
                        t,
                        "common_stall",
                        &format!("{} {}", stalled.len(), v.log_name()),
                    )?;
                    stall = Some(Stall {
                        at: t,
                        n: stalled.len(),
                        verdict: v,
                        active: true,
                    });
                }
            }
        } else if let Some(s) = stall.as_mut()
            && s.active
        {
            s.active = false;
            s.verdict = judge(&base, s.at);
            store.event(
                t,
                "common_stall_end",
                &format!("{} {}", s.n, s.verdict.log_name()),
            )?;
        }

        // 5a3. Invisible players: connected, never loaded by the game, and
        //      almost none of their game data arriving (needs the game reader).
        gview.invisible_step(&current, &mut peers, &traffic, &side, &store, t)?;

        // 5b2. Player history: character names (`game` feature) and places,
        //      each written once per session; the local block list re-read
        //      every 2 s so `ds3sm-cli block` takes effect.
        if let Some(h) = hist.as_mut() {
            note_history(h, &current, &mut peers, &gview, t)?;
            // Lenders Steam named (`lender.rs`): linked to every player on
            // the same lender, so a block on one covers them all from the
            // next poll on (`History::note_lender`); players with a lender
            // recorded by an earlier run get the remembered note.
            shared.note_lenders(h, &current, t)?;
            if last_block_reload.elapsed() >= Duration::from_secs(2) {
                last_block_reload = Instant::now();
                // The block caches, only if another process changed the
                // file (one PRAGMA otherwise).
                h.refresh()?;
            }
        }

        // 5c. E8: ds3sm's own CPU and memory, and the system's CPU, every
        //     10 s (the first sample right away, as the baseline).
        if last_overhead_log.is_none_or(|l| l.elapsed() >= Duration::from_secs(10)) {
            last_overhead_log = Some(Instant::now());
            store.insert_overhead(
                t,
                win::self_usage(),
                win::system_times(),
                hdr.packet_events(),
                hdr.status(),
            )?;
        }

        // 6. Traffic snapshot every 5 s.
        if last_traffic_log.elapsed() >= Duration::from_secs(5) {
            last_traffic_log = Instant::now();
            log_traffic(
                &traffic,
                &side,
                &by_endpoint,
                &left_eps,
                &peers,
                &matcher,
                &store,
                t,
            )?;
            log_wrapped(&peers, &mut hdr.unowned, &store, t)?;
            if let Some(tp) = &tcp_paths {
                log_tcp_traffic(tp, &by_endpoint, &store, t)?;
            }
        }
        // 6b. Endpoints long idle and no live player's: their state goes
        //     (the traffic log above has written their last change).
        if last_prune.elapsed() >= PRUNE_EVERY {
            last_prune = Instant::now();
            let gone = prune_idle(
                &mut traffic,
                &mut side,
                &mut by_endpoint,
                &mut left_eps,
                &peers,
                t,
            );
            store.forget_endpoints(&gone);
            if let Some(tp) = tcp_paths.as_mut() {
                tp.prune_idle(t, PRUNE_IDLE_NS, |ep| by_endpoint.contains_key(ep));
            }
            // Checks nobody answered count as lost. The counters stay:
            // they are running totals of the run (the traffic rows and
            // each session's `nrep%` baseline rely on that).
            matcher.prune(t);
        }

        // 7. The table: printed, or sent to the front end. Built only when
        //    someone will use it.
        if ctl.snapshots.is_some() || !args.quiet {
            let mut status = status_lines(home_src, &base, prober.as_ref(), stall.as_ref(), t);
            if ctrlc_pending(armed_ms.load(Ordering::SeqCst), (t / 1_000_000) as u64) {
                status.insert(
                    0,
                    "Ctrl+C pressed: press it again within 3 s to stop the run".into(),
                );
            }
            // A leave in progress, the thorough check, and the players who
            // probably blocked this account.
            let leaving = leaver
                .as_ref()
                .and_then(|lv| lv.running())
                .or(acts.leaving())
                .map(|l| LeaveView {
                    // Wall time, as every other time in the snapshot (the
                    // leave itself runs on the steady clock).
                    since_ns: t - (tm - l.started_ns()),
                    peers: leave_peers
                        .iter()
                        .map(|id| Who {
                            steam_id: *id,
                            name: peers.get(id).and_then(|v| v.persona.clone()),
                        })
                        .collect(),
                });
            if let Some(l) = &leaving {
                status.push(
                    acts.leave_status(l, t)
                        .unwrap_or_else(|| leave::status_line(l, t, false)),
                );
            }
            let check_view = check.view(t);
            if let Some(c) = &check_view {
                status.extend(check::status_lines(c, t));
            }
            status.extend(blocked_me.status_line());
            status.extend(temp_blocks.status_line());
            let mut snap = snapshot(
                &peers,
                &current,
                &traffic,
                &side,
                &by_endpoint,
                &left_eps,
                &matcher,
                &ctx,
                trace.is_some(),
                tcp_paths.as_ref(),
                hdr.status(),
                &gview,
                &shared,
                status,
                now_ns(),
            );
            snap.own = own_connection(&base, prober.as_ref(), stall.as_ref(), t);
            // Avatars are for a front end only: the table shows none.
            if ctl.snapshots.is_some() {
                avatars.refresh(&current, |id| steam.avatar(id));
                avatars.fill(&mut snap);
                // The block page's lists, as the monitor already holds them.
                block_names.refresh(&steam_blocked, |id| steam.persona(id));
                snap.steam_blocks = Arc::clone(&block_names.shown);
                snap.game_blocked = share_unchanged(&mut game_blocked, gview.game_blocked());
                #[cfg(feature = "gui")]
                {
                    snap.blocked_me_run = blocked_me.run_marks(&peers);
                }
            }
            snap.alerts.extend(blocked_me.alerts(&peers, &current, t));
            snap.temp_blocks = temp_blocks.views(&peers);
            snap.leaving = leaving;
            snap.check = check_view;
            snap.history_off.clone_from(&history_off);
            snap.started = Some(started);
            acts.annotate(&gview, &mut snap, t, ctl.snapshots.is_some());
            publish(&ctl, snap);
        }
    }
    // Teardown, most urgent first (after a console close, Windows ends the
    // process within a few seconds): the firewall rules, then the packet
    // capture and the ETW trace (stopped by their `Drop`: Packet Monitor and
    // the kernel session would otherwise outlive the run), then the run
    // file.
    // The leave's rules first: they cut all of Steam's peer-to-peer
    // traffic, a block's rules one player's.
    if let Some(lv) = leaver.as_mut() {
        lv.finish();
    }
    if let Some(enf) = enforcer.as_mut() {
        enf.finish();
    }
    // A running check stops within about 100 ms; its thread is joined.
    check.finish();
    // Every session still open for the "probably blocked you" tracker ends
    // here (`BlockedMe::end`: a short one is not counted as an attempt).
    let t_end = now_ns();
    hdr.finish(&store)?;
    drop(hdr);
    let tcp_diag = trace
        .as_ref()
        .and_then(|t| t.tcp_diag.as_ref())
        .map(|d| d.summary());
    drop(trace);
    let end_batch = store.batch()?;
    for (id, v) in peers.iter_mut() {
        let cut = cut_by_us(v, leave_peers.contains(id), t_end);
        blocked_me.end(*id, v, cut, true, hist.as_ref(), &store, t_end)?;
        // Each open session's `peer` row ends at its last live poll.
        if v.session_start.is_some() && v.peer_row_ns != v.last_active_ns {
            store.upsert_peer(*id, None, v.last_active_ns)?;
        }
    }
    gview.finish(&store, now_ns())?;
    if let Some(d) = tcp_diag {
        store.event(now_ns(), "etw_tcp_diag", &d)?;
    }
    store.event(now_ns(), "stop", "")?;
    end_batch.commit()?;
    drop(store);
    // Rules removed, capture and trace stopped, the run file closed: a
    // console close may end the process now (the summary below is only a
    // printout).
    win::cleanup_done();
    println!("run saved to {}", db_path.display());
    // A front end has no console to print to: the summary is skipped.
    if ctl.snapshots.is_none()
        && let Err(e) = crate::summary::print(&db_path)
    {
        eprintln!("note: summary unavailable: {e:#}");
    }
    if let Some(line) = temp_blocks.stop_line() {
        println!("{line}");
    }
    Ok(())
}

/// How long one exact RTT sample keeps size-and-timing samples out of a
/// player's statistics (checks come every ~0.5–1 s).
const EXACT_HOLD_NS: i128 = 5_000_000_000;

/// Relay wrapper header reading (`pktcap.rs`), with its cost guard: while
/// the PC receives more than `pktcap::MAX_EVENTS_PER_S` packets a second,
/// the capture is stopped, and started again [`HDR_RETRY`] later.
struct RelayHeader {
    enabled: bool,
    cap: Option<pktcap::Capture>,
    paused_until: Option<Instant>,
    last: (Instant, u64),
    /// Totals over the run, logged at the end.
    events: u64,
    wrapped: u64,
    /// When the current capture started, and whether a silent capture was
    /// already restarted once (see [`HDR_SILENT`]).
    started: Instant,
    restarted: bool,
    /// Wrapped streams whose address no live player claims yet, one per
    /// endpoint (see [`Unowned`], [`credit_wrapped`]).
    unowned: Unowned,
}

const HDR_RETRY: Duration = Duration::from_secs(30);
/// A capture ds3sm didn't start that delivers no packet at all for this
/// long is a stuck one and is restarted, once. Steam alone sends
/// UDP every few seconds (relay pings, checks), so a working capture never
/// stays at zero this long; someone else's working capture is left alone.
const HDR_SILENT: Duration = Duration::from_secs(15);

impl RelayHeader {
    fn new(enabled: bool, store: &Store) -> Result<Self> {
        let mut h = Self {
            enabled,
            cap: None,
            paused_until: None,
            last: (Instant::now(), 0),
            events: 0,
            wrapped: 0,
            started: Instant::now(),
            restarted: false,
            unowned: Unowned::default(),
        };
        if enabled {
            h.start(store)?;
        }
        store.set_meta(
            "relay_header",
            match (enabled, h.cap.is_some()) {
                (false, _) => "off",
                (true, true) => "on",
                (true, false) => "unavailable",
            },
        )?;
        Ok(h)
    }

    fn start(&mut self, store: &Store) -> Result<()> {
        let got = if self.restarted {
            pktcap::restart()
        } else {
            pktcap::start()
        };
        match got {
            Ok(c) => {
                self.cap = Some(c);
                self.last = (Instant::now(), 0);
                self.started = Instant::now();
                store.event(now_ns(), "relay_header_on", "")?;
            }
            Err(e) => {
                eprintln!("note: relay header reading unavailable: {e:#}");
                store.event(now_ns(), "relay_header_err", &format!("{e:#}"))?;
                self.enabled = false;
            }
        }
        Ok(())
    }

    /// Feed what the packets told to the matcher. A relay's answer names a
    /// session's credential; it is tied to a player only when exactly one
    /// live player reports that relay endpoint (two players can share one
    /// relay endpoint, `IP:4379`).
    fn drain(
        &mut self,
        players: &mut playerip::Matcher,
        peers: &mut HashMap<SteamId, PeerView>,
        by_endpoint: &HashMap<SocketAddrV4, SteamId>,
        ips: &LiveIps,
        store: &Store,
    ) -> Result<()> {
        let Some(c) = &self.cap else { return Ok(()) };
        while let Ok(seen) = c.rx.try_recv() {
            match seen {
                pktcap::Seen::Wrapped {
                    t_ns,
                    relay,
                    source,
                    size,
                    cred,
                } => {
                    on_wrapped(
                        players,
                        peers,
                        &mut self.unowned,
                        ips,
                        store,
                        WrappedPacket {
                            t_ns,
                            relay,
                            player: source,
                            size,
                            cred,
                        },
                    )?;
                }
                pktcap::Seen::RelayCred { t_ns, relay, cred } => {
                    players.cred_heard(cred, t_ns);
                    if let [id] = reporters(peers, relay)[..] {
                        players.endpoint_credential(id, cred, t_ns);
                    } else if let Some(id) = players.owner_of(&cred) {
                        // Another endpoint answering with a session's
                        // credential (e.g. the relay's second port) is part
                        // of the same session.
                        add_session_relay(peers, id, relay, "credential", store, t_ns)?;
                    }
                }
                pktcap::Seen::PlayerCred { t_ns, player, cred } => {
                    on_player_cred(players, ips, store, t_ns, player, cred)?;
                }
                pktcap::Seen::Rtt {
                    t_ns,
                    remote,
                    cred,
                    rtt_ns,
                } => {
                    players.cred_heard(cred, t_ns);
                    let id = check_rtt_owner(players, peers, by_endpoint, remote, &cred, t_ns);
                    if let Some(o) = players.owner_of(&cred)
                        && valve::is_relay_address(*remote.ip())
                    {
                        add_session_relay(peers, o, remote, "credential", store, t_ns)?;
                    }
                    let rtt_ms = rtt_ns as f64 / 1e6;
                    let sample = RttSample {
                        t_ns,
                        rtt_ms,
                        source: RttSource::CheckId,
                    };
                    store.insert_rtt(id, remote, &sample)?;
                    if let Some(v) = id.and_then(|id| peers.get_mut(&id)) {
                        if t_ns - v.exact_rtt_ns > EXACT_HOLD_NS {
                            // Exact samples take over: drop the paired-by-size
                            // ones, which may include aliased values.
                            v.rtt.clear();
                        }
                        v.push_rtt(rtt_ms);
                        v.min_exact_ms = Some(v.min_exact_ms.map_or(rtt_ms, |m| m.min(rtt_ms)));
                        v.exact_rtt_ns = t_ns;
                        v.last_rtt_ns = v.last_rtt_ns.max(t_ns);
                    }
                }
            }
        }
        Ok(())
    }

    /// Pause under heavy traffic; resume after `HDR_RETRY`. Restart a capture
    /// someone else left running that delivers nothing (`HDR_SILENT`).
    fn guard(&mut self, store: &Store) -> Result<()> {
        if let Some(c) = &self.cap
            && !self.restarted
            && !c.owns_pktmon()
            && c.events.load(Ordering::Relaxed) == 0
            && self.started.elapsed() >= HDR_SILENT
        {
            self.restarted = true;
            self.cap = None;
            store.event(now_ns(), "relay_header_restart", "silent capture")?;
            self.start(store)?;
            return Ok(());
        }
        if let Some(c) = &self.cap {
            let el = self.last.0.elapsed();
            if el >= Duration::from_secs(5) {
                let n = c.events.load(Ordering::Relaxed);
                let rate = (n - self.last.1) as f64 / el.as_secs_f64();
                self.last = (Instant::now(), n);
                if rate > pktcap::MAX_EVENTS_PER_S as f64 {
                    self.tally();
                    self.cap = None;
                    self.paused_until = Some(Instant::now() + HDR_RETRY);
                    store.event(now_ns(), "relay_header_paused", &format!("{rate:.0} pkt/s"))?;
                }
            }
        } else if self.enabled && self.paused_until.is_some_and(|u| Instant::now() >= u) {
            self.paused_until = None;
            self.start(store)?;
        }
        Ok(())
    }

    /// Packet Monitor's packet events since start (E8 overhead log).
    fn packet_events(&self) -> u64 {
        self.events
            + self
                .cap
                .as_ref()
                .map_or(0, |c| c.events.load(Ordering::Relaxed))
    }

    fn tally(&mut self) {
        if let Some(c) = &self.cap {
            self.events += c.events.load(Ordering::Relaxed);
            self.wrapped += c.wrapped.load(Ordering::Relaxed);
        }
    }

    fn status(&self) -> &'static str {
        match (self.enabled, &self.cap, self.paused_until) {
            (false, _, _) => "off",
            (true, Some(_), _) => "on",
            (true, None, Some(_)) => "paused (heavy traffic)",
            (true, None, None) => "starting",
        }
    }

    fn finish(&mut self, store: &Store) -> Result<()> {
        self.tally();
        if self.enabled || self.events > 0 {
            store.event(
                now_ns(),
                "relay_header_diag",
                &format!("packets={} wrapped={}", self.events, self.wrapped),
            )?;
        }
        Ok(())
    }
}

fn live(v: &PeerView) -> bool {
    v.state.active || v.state.connecting
}

/// The player's addresses: Steam's reported remote when it isn't a relay,
/// the linked address, the addresses where a check naming its session
/// credential was seen, and those of the endpoints counted for its rates.
/// An address may come more than once.
fn own_ips(v: &PeerView) -> impl Iterator<Item = Ipv4Addr> + '_ {
    v.state
        .remote
        .map(|r| *r.ip())
        .filter(|ip| !valve::is_relay_address(*ip))
        .into_iter()
        .chain(v.player_link.map(|l| l.ip))
        .chain(v.proven.iter().copied())
        .chain(v.player_eps.iter().map(|e| *e.ip()))
}

/// The one live player `ip` belongs to, if exactly one claims it (two
/// players behind one address can't be told apart this way). The monitor
/// asks [`LiveIps`], built once a poll; this walk is the tests' reference.
#[cfg(test)]
fn peer_with_ip(peers: &HashMap<SteamId, PeerView>, ip: Ipv4Addr) -> Option<SteamId> {
    let mut it = peers
        .iter()
        .filter(|(_, v)| live(v) && own_ips(v).any(|o| o == ip))
        .map(|(id, _)| *id);
    let id = it.next()?;
    it.next().is_none().then_some(id)
}

/// Tie a relay endpoint to a live player's current session (see
/// `PeerView::session_relays`); logged once per endpoint and session, at
/// `t` (the packet's time, on the clock of every other packet row).
fn add_session_relay(
    peers: &mut HashMap<SteamId, PeerView>,
    id: SteamId,
    relay: SocketAddrV4,
    why: &str,
    store: &Store,
    t: i128,
) -> Result<()> {
    if let Some(v) = peers.get_mut(&id)
        && live(v)
        && v.state.remote != Some(relay)
        && !v.session_relays.contains(&relay)
    {
        v.session_relays.push(relay);
        let relay = store.ep_text(relay);
        store.event(t, "session_relay", &format!("{id} {relay} {why}"))?;
    }
    Ok(())
}

/// The live players Steam currently reports `ep` for. Usually one; two when
/// both are relayed through the same relay endpoint.
fn reporters(peers: &HashMap<SteamId, PeerView>, ep: SocketAddrV4) -> Vec<SteamId> {
    peers
        .iter()
        .filter(|(_, v)| live(v) && v.state.remote == Some(ep))
        .map(|(id, _)| *id)
        .collect()
}

#[allow(clippy::too_many_arguments)]
/// The block decision, every poll, for each live player and each offline
/// player still marked blocked (their rules may have to go). In order:
/// ds3sm's list or a blocked linked account (`History::block_reason`, from
/// its caches), Steam's block, then a blocked address hash.
///
/// For the last, each of the player's public addresses
/// (`enforce::own_hosts`: never a relay, never a LAN address) is hashed
/// once with the shared-exit index's salt and kept in
/// `PeerView::addr_hashes`; after that the check is a set lookup per
/// address, so the poll costs no more with address blocks than without.
///
/// Last comes block-back (`back`, `monitor/blocked_me.rs`): a player who
/// probably blocked this account, blocked for the rest of the run. It is
/// kept apart from the reasons above, which win in the alert.
///
/// Changes are logged: `local_block` (`1` list, `0` none, `group:<id>`,
/// `lender:<id>`, `address`), `block_back` (`1`, `0`), `blocked_by_me` and
/// `block_waiting` (`1`: the block was made during the session and waits
/// for its end, `monitor/block_wait.rs`; `0`: no longer).
fn update_blocks(
    current: &HashSet<SteamId>,
    peers: &mut HashMap<SteamId, PeerView>,
    steam_blocked: impl Fn(SteamId) -> bool,
    hist: Option<&History>,
    exits: Option<&ExitIndex>,
    back: &HashMap<SteamId, u32>,
    ctx: &RelayCtx<'_>,
    store: &Store,
    t: i128,
) -> Result<()> {
    let det = ctx.detectors;
    for (id, v) in peers.iter_mut() {
        let live = current.contains(id);
        if !live && !v.blocked {
            continue;
        }
        if live
            && hist.is_some()
            && let Some(x) = exits
        {
            let paths = enforce::Paths {
                remote: v.state.remote,
                remote_is_relay: v.remote_is_relay(&det),
                relay_eps: Vec::new(),
                player_ip: v.player_link.map(|l| l.ip),
                player_eps: &v.player_eps,
                proven: &v.proven,
            };
            for ip in enforce::own_hosts(&paths, |ip| ctx.is_relay_ip(ip)) {
                if !geo::is_non_public(IpAddr::V4(ip))
                    && !v.addr_hashes.iter().any(|(a, _)| *a == ip)
                {
                    v.addr_hashes.push((ip, x.ip_hash(ip)));
                }
            }
        }
        let reason = hist.and_then(|h| {
            h.block_reason(*id).or_else(|| {
                v.addr_hashes
                    .iter()
                    .any(|(_, hash)| h.ip_blocked(hash))
                    .then_some(BlockReason::Ip)
            })
        });
        if reason != v.hist_block {
            let code = match &reason {
                None => "0".to_string(),
                Some(BlockReason::Local { .. }) => "1".to_string(),
                Some(BlockReason::Group { via }) => format!("group:{via}"),
                Some(BlockReason::Lender { via }) => format!("lender:{via}"),
                Some(BlockReason::Ip) => "address".to_string(),
            };
            store.event(t, "local_block", &format!("{id} {code}"))?;
            v.hist_block = reason;
        }
        v.steam_block = steam_blocked(*id);
        let back_block = back.get(id).copied();
        if back_block.is_some() != v.back_block.is_some() {
            let on = back_block.is_some() as u8;
            store.event(t, "block_back", &format!("{id} {on}"))?;
        }
        v.back_block = back_block;
        // A block made during the session waits for its end.
        match v.session_start.filter(|_| live && HOLD_NEW_BLOCKS) {
            Some(start) => {
                let reasons = block_reasons(*id, v, hist);
                v.block_wait.step(&reasons, start);
            }
            None => v.block_wait.end(),
        }
        if v.wait_logged != v.block_wait.waiting() {
            v.wait_logged = v.block_wait.waiting();
            let on = v.wait_logged as u8;
            store.event(t, "block_waiting", &format!("{id} {on}"))?;
        }
        let blocked = v.steam_block || v.hist_block.is_some() || v.back_block.is_some();
        if blocked != v.blocked {
            v.blocked = blocked;
            if !blocked {
                v.unblocked_ns = Some(t);
            }
            store.event(t, "blocked_by_me", &format!("{id} {}", blocked as u8))?;
        }
    }
    Ok(())
}

/// A block made while the player is connected waits for the session's end
/// (`monitor/block_wait.rs`).
const HOLD_NEW_BLOCKS: bool = true;

/// What [`BlockWait`] needs to know of a connected player's blocks, from
/// the fields [`update_blocks`] has just set and the history's caches.
fn block_reasons(id: SteamId, v: &PeerView, hist: Option<&History>) -> block_wait::Reasons {
    // An entry gone from the cache meanwhile counts as made before the
    // session (enforced, as before this rule).
    let added = |id: SteamId| {
        hist.and_then(|h| h.blocked(id))
            .map_or(i128::MIN, |b| b.added_ns)
    };
    // Each reason is looked at on its own, whatever `hist_block` shows
    // (it names one): a list entry made now must not hide a link or an
    // address block made long ago.
    block_wait::Reasons {
        steam: v.steam_block,
        back: v.back_block.is_some(),
        list_ns: hist.and_then(|h| h.blocked(id)).map(|b| b.added_ns),
        link: hist
            .and_then(|h| h.linked_to_blocked(id))
            .map(|(via, lender)| (added(via), !lender)),
        address_ns: hist.and_then(|h| {
            v.addr_hashes
                .iter()
                .filter_map(|(_, hash)| h.ip_blocked_at(hash))
                .min()
        }),
    }
}

#[allow(clippy::too_many_arguments)]
/// The enforcement step (`enforce.rs`): for each live peer this account has
/// blocked, add a firewall rule for every path not yet blocked; drop the
/// relay-endpoint rules of players whose session ended, and all rules of
/// players no longer blocked (also when they are offline: their host rules
/// would otherwise keep an unblocked friend out for the rest of the run).
/// A player whose block was made during the session gets no rule until it
/// has ended (`PeerView::block_wait`, `monitor/block_wait.rs`). Each rule is
/// logged (`enforce_block`, `enforce_release`). `rates` (the game's and
/// steam.exe's traffic) are read only for a lone blocked player, for the
/// relay-endpoint fallback ([`relay_rx`]).
fn enforce_blocks(
    enf: &mut Enforcer,
    active: &[(SteamId, P2PState)],
    current: &HashSet<SteamId>,
    peers: &mut HashMap<SteamId, PeerView>,
    rates: (&HashMap<SocketAddrV4, Traffic>, &SteamSide),
    ctx: &RelayCtx<'_>,
    store: &Store,
    t: i128,
) -> Result<()> {
    let det = ctx.detectors;
    let now = Instant::now();
    let only_peer = active.len() == 1;
    // A rule whose target a player who isn't blocked now uses goes first
    // (a household member on the same address, a shared relay endpoint).
    for (owner, tg) in enf.release_in_use(|owner, tg| target_in_use_by(peers, owner, tg, false)) {
        let tg = target_text(store, tg);
        store.event(t, "enforce_release", &format!("{owner} {tg} in_use"))?;
    }
    // Removals that failed are tried again.
    for a in enf.retry_removals(now) {
        let outcome = outcome_text(a.error);
        store.event(
            t,
            "enforce_release_retry",
            &format!("{} {outcome}", target_text(store, a.target)),
        )?;
    }
    for (id, st) in active {
        let Some(v) = peers.get(id) else { continue };
        if !v.blocked {
            for tg in enf.release(*id, true) {
                let tg = target_text(store, tg);
                store.event(t, "enforce_release", &format!("{id} {tg} unblocked"))?;
            }
            continue;
        }
        // Blocked during this session: no rule until it has ended
        // (`monitor/block_wait.rs`).
        if v.block_wait.waiting() {
            continue;
        }
        let mut relay_eps = v.relay_eps.clone();
        relay_eps.extend(&v.session_relays);
        if only_peer && let Some(since) = v.session_start {
            let rx = relay_rx(rates.0, rates.1);
            relay_eps.extend(enforce::active_relay_eps(&rx, since, |ip| {
                ctx.is_relay_ip(ip)
            }));
        }
        let paths = enforce::Paths {
            remote: st.remote,
            // A one-sided session's remote is not a relay: a host rule, not a
            // relay endpoint's.
            remote_is_relay: v.remote_is_relay(&det),
            relay_eps,
            player_ip: v.player_link.map(|l| l.ip),
            player_eps: &v.player_eps,
            proven: &v.proven,
        };
        let taken = |tg: Target| target_in_use(peers, *id, tg);
        let wanted = enforce::targets(&paths, |ip| ctx.is_relay_ip(ip), taken);
        for a in enf.apply(*id, &wanted, now) {
            let outcome = outcome_text(a.error);
            let tg = target_text(store, a.target);
            store.event(t, "enforce_block", &format!("{id} {tg} {outcome}"))?;
        }
    }
    // Players with rules but no session: relay-endpoint rules go; all rules
    // go if they were unblocked meanwhile (`update_blocks` keeps `blocked`
    // current for offline players that were blocked).
    for id in enf.players() {
        if current.contains(&id) {
            continue;
        }
        let unblocked = !peers.get(&id).is_some_and(|v| v.blocked);
        let why = if unblocked {
            "unblocked"
        } else {
            "session_ended"
        };
        for tg in enf.release(id, unblocked) {
            let tg = target_text(store, tg);
            store.event(t, "enforce_release", &format!("{id} {tg} {why}"))?;
        }
    }
    for (id, v) in peers.iter_mut() {
        v.enforced = enf.count(*id);
    }
    Ok(())
}

/// A firewall rule's target as an event's text stores it
/// (`Store::addr_text`), the port kept.
fn target_text(store: &Store, tg: Target) -> String {
    match tg {
        Target::Host(ip) => store.addr_text(ip),
        Target::Endpoint(ep) => store.ep_text(ep),
    }
}

/// A firewall rule change as logged: `ok` or `failed: <error>`.
fn outcome_text(error: Option<String>) -> String {
    error.map_or_else(|| "ok".to_string(), |e| format!("failed: {e}"))
}

/// How often the blocked accounts are re-read (a block added mid-run is
/// picked up within this long; `i_blocked` is checked every poll anyway).
const BLOCKED_REFRESH: Duration = Duration::from_secs(30);
/// The same while a temporary block is tracked: the user is about to block
/// or unblock on Steam, and this read is what notices it (temporary blocks,
/// the game's refresh). `Steam::blocked_list` only reads the Steam client's
/// friend list in this process, no network request, so the shorter
/// interval costs nothing worth counting.
const BLOCKED_REFRESH_TEMP: Duration = Duration::from_secs(5);

/// How often Steam's block list is re-read: [`BLOCKED_REFRESH_TEMP`] while
/// any temporary block is tracked, [`BLOCKED_REFRESH`] otherwise.
fn blocked_refresh_every(temp_tracked: bool) -> Duration {
    if temp_tracked {
        BLOCKED_REFRESH_TEMP
    } else {
        BLOCKED_REFRESH
    }
}

/// Relay data-port endpoints and their newest receive, for the fallback
/// when the packets don't name the relay (`enforce::active_relay_eps`).
fn relay_rx(
    traffic: &HashMap<SocketAddrV4, Traffic>,
    side: &SteamSide,
) -> Vec<(SocketAddrV4, i128)> {
    traffic
        .iter()
        .chain(side.traffic.iter())
        .filter(|(ep, _)| enforce::RELAY_DATA_PORTS.contains(&ep.port()))
        .map(|(ep, tr)| (*ep, tr.last_in_ns))
        .collect()
}

/// Start a leave (`leave.rs`: the P2P traffic of `steam.exe` is cut); true if it
/// started. Logs `leave_start` (see [`leave_started`]) or `leave_failed`
/// (why; a `netsh` error names a program path, never a player's address).
/// `t` is the poll's wall time (for the events), `tm` the leave's own
/// clock ([`MonoClock`]).
fn start_leave(
    lv: &mut leave::Leaver,
    active: &[(SteamId, P2PState)],
    leave_peers: &mut Vec<SteamId>,
    tag: &str,
    store: &Store,
    (t, tm): (i128, i128),
) -> Result<bool> {
    match lv.begin(tm) {
        None => Ok(false),
        Some(Err(e)) => {
            store.event(t, "leave_failed", &e)?;
            Ok(false)
        }
        Some(Ok(())) => {
            leave_started(active, leave_peers, tag, store, t)?;
            Ok(true)
        }
    }
}

/// The bookkeeping of a leave that started, whichever way it leaves: the
/// players it ends (their sessions count as cut by us, `cut_by_us`) and
/// the `leave_start players N<tag>` event (`tag` from the optional hook).
fn leave_started(
    active: &[(SteamId, P2PState)],
    leave_peers: &mut Vec<SteamId>,
    tag: &str,
    store: &Store,
    t: i128,
) -> Result<()> {
    *leave_peers = active.iter().map(|(id, _)| *id).collect();
    store.event(t, "leave_start", &format!("players {}{tag}", active.len()))
}

/// The Valve relays Steam was seen talking to on its STUN port (answers
/// received), busiest first: the thorough check's candidates, which are
/// known to answer STUN on 3478 (`baseline::pick_relays`).
fn stun_relays(traffic: &HashMap<SocketAddrV4, Traffic>, side: &SteamSide) -> Vec<Ipv4Addr> {
    let mut eps: Vec<(Ipv4Addr, u64)> = answering_stun_relays(traffic, side)
        .map(|(ep, tr)| (*ep.ip(), tr.pkts_in))
        .collect();
    eps.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let mut out: Vec<Ipv4Addr> = Vec::new();
    for (ip, _) in eps {
        if !out.contains(&ip) {
            out.push(ip);
        }
    }
    out
}

/// One poll of a session's game traffic ("probably blocked you"): since
/// when inbound game-rate packets (`relay::GAME_IN_PPS`) have come without
/// a break while the session is active. The caller counts the session as
/// having game traffic once that lasts `blocked_me::GAME_TRAFFIC_NS`.
fn game_traffic_step(since: Option<i128>, active: bool, pps_in: f64, t: i128) -> Option<i128> {
    (active && pps_in >= relay::GAME_IN_PPS).then(|| since.unwrap_or(t))
}

/// Whether the player was seen in the game this session: once seen, it
/// stays so for the session; a "no" never overwrites a "yes"; nothing known
/// (`None`) changes nothing.
fn merge_slot(held: Option<bool>, now: Option<bool>) -> Option<bool> {
    match (held, now) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (None, n) => n,
        (h, _) => h,
    }
}

/// Which direction of each live session goes direct and which through a
/// relay (`OneSided`), from the rates on the player's own endpoints (summed
/// for a stream, the busiest one for "almost nothing") and on the session's
/// relay endpoints; logged on change (`one_sided`).
fn update_one_sided(
    peers: &mut HashMap<SteamId, PeerView>,
    traffic: &HashMap<SocketAddrV4, Traffic>,
    side: &SteamSide,
    store: &Store,
    t: i128,
) -> Result<()> {
    for (id, v) in peers.iter_mut() {
        let now = if !live(v) {
            None
        } else {
            // The session's relay endpoints, each once (a few at most).
            let mut relay_eps: Vec<SocketAddrV4> = Vec::new();
            let relay_remote = v.state.remote.filter(|r| valve::is_relay_address(*r.ip()));
            for e in v
                .relay_eps
                .iter()
                .chain(&v.session_relays)
                .chain(&relay_remote)
            {
                if !relay_eps.contains(e) {
                    relay_eps.push(*e);
                }
            }
            let (relay_in, relay_out) = relay_eps
                .iter()
                .map(|e| ep_rates(e, traffic, side, t))
                .fold((0.0, 0.0), |(i, o), (a, b)| (i + a, o + b));
            let relay_in = relay_in + v.wrapped_in.reading(t).map_or(0.0, |(pps, _)| pps);
            // The player's own endpoints: those of its own set, and Steam's
            // remote when it is not a relay (each once). A stream
            // is judged on their sum; "almost nothing" on the busiest one,
            // since each endpoint carries its own checks (about 2 a second
            // each way), which summed over several would pass the bar alone.
            let remote = v.state.remote.filter(|r| !valve::is_relay_address(*r.ip()));
            let (own_in, own_out, top_in, top_out) = v
                .player_eps
                .iter()
                .copied()
                .filter(|e| Some(*e) != remote)
                .chain(remote)
                .map(|e| ep_rates(&e, traffic, side, t))
                .fold((0.0, 0.0, 0.0, 0.0), |(i, o, mi, mo), (a, b)| {
                    (i + a, o + b, f64::max(mi, a), f64::max(mo, b))
                });
            if own_in >= relay::GAME_IN_PPS
                && top_out < OWN_GAME_PPS
                && relay_out >= relay::GAME_IN_PPS
            {
                Some(OneSided::TheirsDirect)
            } else if own_out >= relay::GAME_IN_PPS
                && top_in < OWN_GAME_PPS
                && relay_in >= relay::GAME_IN_PPS
            {
                Some(OneSided::YoursDirect)
            } else {
                None
            }
        };
        match one_sided_step(v.one_sided, &mut v.one_sided_seen, now, t) {
            OneSidedChange::None => {}
            OneSidedChange::Cleared => {
                store.event(t, "one_sided", &format!("{id} 0"))?;
                v.one_sided = None;
            }
            OneSidedChange::Held(d, since) => {
                let what = match d {
                    OneSided::TheirsDirect => "theirs_direct",
                    OneSided::YoursDirect => "yours_direct",
                };
                // Stamped when the rates first showed it, so the event marks
                // the start of the one-sided stretch.
                store.event(since, "one_sided", &format!("{id} {what}"))?;
                v.one_sided = Some(d);
            }
        }
    }
    Ok(())
}

/// How long the rates must show a one-sided path before it counts: while
/// Steam switches paths, the old and new paths overlap
/// for 0.5–10 s and look one-sided for a moment. Four 5 s rate windows.
pub const ONE_SIDED_HOLD_NS: i128 = 20_000_000_000;

#[derive(Debug, PartialEq, Eq)]
enum OneSidedChange {
    None,
    /// The counted direction no longer holds.
    Cleared,
    /// A direction held for `ONE_SIDED_HOLD_NS`, seen first at this time.
    Held(OneSided, i128),
}

/// One poll of the one-sided flag: `counted` is the flag as shown and
/// logged, `seen` what the rates showed and since when, `now` this poll's
/// reading. A counted direction clears at once when the rates stop showing
/// it; a new one counts only once held for `ONE_SIDED_HOLD_NS`.
fn one_sided_step(
    counted: Option<OneSided>,
    seen: &mut Option<(OneSided, i128)>,
    now: Option<OneSided>,
    t: i128,
) -> OneSidedChange {
    let Some(d) = now else {
        *seen = None;
        return if counted.is_some() {
            OneSidedChange::Cleared
        } else {
            OneSidedChange::None
        };
    };
    if counted.is_some() && counted != Some(d) {
        // The other direction now: the counted one has ended; the new one
        // starts its own hold.
        *seen = Some((d, t));
        return OneSidedChange::Cleared;
    }
    let since = match *seen {
        Some((s, since)) if s == d => since,
        _ => {
            *seen = Some((d, t));
            t
        }
    };
    if counted.is_none() && t - since >= ONE_SIDED_HOLD_NS {
        OneSidedChange::Held(d, since)
    } else {
        OneSidedChange::None
    }
}

/// Whether a live peer other than `id` uses `tg`: an endpoint it reports,
/// is relayed through or counts as its own, or (for a host rule) any of its
/// own addresses, the credential-proven ones included. Only live peers
/// count; `by_endpoint` keeps departed peers' relay endpoints, and relay
/// ports (4379/4380) are reused by everyone.
fn target_in_use(peers: &HashMap<SteamId, PeerView>, id: SteamId, tg: Target) -> bool {
    target_in_use_by(peers, id, tg, true)
}

/// [`target_in_use`], with `blocked` false counting only peers that are not
/// blocked themselves (a rule two blocked players share stays).
fn target_in_use_by(
    peers: &HashMap<SteamId, PeerView>,
    id: SteamId,
    tg: Target,
    blocked: bool,
) -> bool {
    peers
        .iter()
        .filter(|(o, pv)| **o != id && live(pv))
        // A player whose block waits for the session's end is not cut and
        // counts as any other player here.
        .filter(|(_, pv)| blocked || !pv.blocked || pv.block_wait.waiting())
        .any(|(_, pv)| {
            let eps = pv
                .state
                .remote
                .iter()
                .chain(&pv.relay_eps)
                .chain(&pv.session_relays)
                .chain(&pv.player_eps);
            match tg {
                Target::Endpoint(ep) => eps.into_iter().any(|e| *e == ep),
                Target::Host(ip) => {
                    eps.into_iter().any(|e| *e.ip() == ip)
                        || pv.player_link.is_some_and(|l| l.ip == ip)
                        || pv.proven.contains(&ip)
                }
            }
        })
}

/// Inbound stream rate above which a mostly-inbound, non-Valve steam.exe
/// endpoint counts as a direct sighting (DS3 sends ~12–30 a second).
const DIRECT_MIN_PPS: f64 = relay::GAME_IN_PPS;
/// Outbound rate below which the stream counts as one-way: about 2
/// connectivity checks a second (in one capture 1.9–2.1 pps, never answered
/// as checks), while a two-way direct session sends 25–55.
const DIRECT_MAX_OUT_PPS: f64 = 5.0;

/// Whether a steam.exe endpoint counts as a direct sighting: a public,
/// non-relay address sending at game rate while this PC sends (almost)
/// nothing back to it.
/// Players send from ephemeral or Steam ports, never from a well-known
/// service port (a web server on 443, say).
fn direct_stream(ep: &SocketAddrV4, pps_in: f64, pps_out: f64, is_relay: bool) -> bool {
    !is_relay
        && ep.port() >= 1024
        && !geo::is_non_public(IpAddr::V4(*ep.ip()))
        && pps_in >= DIRECT_MIN_PPS
        && pps_out < DIRECT_MAX_OUT_PPS
}

/// A stream counts as a new sighting only if it reaches game rate soon
/// after its first packet: an endpoint that trickled for minutes and then
/// sped up says nothing about when a relay episode started.
const DIRECT_FRESH_NS: i128 = 15_000_000_000;

/// When an endpoint's current use started, if within [`DIRECT_FRESH_NS`] of
/// `t` and it has received anything: the time a direct sighting carries. Its
/// use, not its first packet ever, as for relay endpoints: an entry stays
/// up to minutes idle, and a player back on the same endpoint after an idle
/// spell (`IDLE_NS`) starts a new use there.
fn fresh_stream_start(tr: &Traffic, t: i128) -> Option<i128> {
    let since = tr.active_since_ns;
    (tr.first_in_ns != 0 && since != 0 && t - since <= DIRECT_FRESH_NS).then_some(since)
}

#[allow(clippy::too_many_arguments)]
/// The player-address step, after the relay step (rules in `playerip.rs`):
/// note relay episode starts and Steam-reported player addresses, collect
/// direct streams from steam.exe's unclaimed endpoints, link, and log each
/// new sighting (`player_seen`) and link (`player_link`, event
/// `player_linked`). Then each live player's own endpoints
/// (`PeerView::player_eps`) follow the set the rules allow, one event per
/// endpoint that joins (`player_stream_attributed`) or leaves
/// (`player_stream_unattributed`); one that leaves keeps its counters and
/// stays the player's in `left`.
fn update_players(
    active: &[(SteamId, P2PState)],
    peers: &mut HashMap<SteamId, PeerView>,
    by_endpoint: &mut HashMap<SocketAddrV4, SteamId>,
    left: &mut LeftEndpoints,
    players: &mut playerip::Matcher,
    side: &SteamSide,
    ctx: &RelayCtx<'_>,
    exits: Option<&ExitIndex>,
    store: &Store,
    t: i128,
) -> Result<()> {
    let det = ctx.detectors;
    let relay_ip = |ip: Ipv4Addr| ctx.is_relay_ip(ip);
    for (id, st) in active {
        let Some(v) = peers.get_mut(id) else { continue };
        if let Some(r) = st.remote {
            v.note_remote(r);
        }
        if v.evidence.relayed(&det) {
            if v.relay_remote != st.remote {
                players.relay_start(*id, t);
                v.relay_remote = st.remote;
            }
        } else {
            v.relay_remote = None;
        }
        // A one-sided session's remote (`own_remote`) is not a relay.
        if let Some(r) = st.remote
            && !v.remote_is_relay(&det)
            && !relay_ip(*r.ip())
            && !geo::is_non_public(IpAddr::V4(*r.ip()))
        {
            players.steam_reported(*id, *r.ip(), t);
        }
    }
    for (ep, tr) in &side.traffic {
        let Some(since) = fresh_stream_start(tr, t) else {
            continue;
        };
        let (pin, pout) = (tr.rate_in.rate(t), tr.rate_out.rate(t));
        if !direct_stream(ep, pin, pout, relay_ip(*ep.ip())) {
            continue;
        }
        let s = Sighting {
            ep: *ep,
            t_ns: since,
            source: Source::Direct,
        };
        if players.sighting(s) {
            store.insert_player_seen(s.t_ns, s.ep, Source::Direct.as_str())?;
        }
    }
    for (id, l) in players.resolve(t) {
        let timing = !l.source.exact();
        store.insert_player_link(t, id, l.ip, l.source.as_str(), timing)?;
        // A shared exit: this exact address has carried another player too.
        if let (Some(x), false) = (exits, timing)
            && !geo::is_non_public(IpAddr::V4(l.ip))
        {
            let n = x.record(l.ip, id, t)?;
            if let Some(v) = peers.get_mut(&id) {
                let shared = (n >= netclass::SHARED_EXIT_PLAYERS).then_some(n);
                if shared.is_some() && v.shared_exit.is_none() {
                    store.event(t, "player_network", &format!("{id} shared_exit {n}"))?;
                }
                v.shared_exit = shared;
            }
        }
        store.event(
            t,
            "player_linked",
            &format!(
                "{id} source={} timing={}",
                l.source.as_str(),
                u8::from(timing)
            ),
        )?;
    }
    for (id, v) in peers.iter_mut() {
        v.player_link = players.link(*id);
        let is_live = live(v);
        if is_live {
            v.proven = players.proven_addrs(*id, t);
            v.proven.retain(|ip| !relay_ip(*ip));
        } else if !v.proven.is_empty() {
            v.proven.clear();
        }
        // Count the player's own endpoints for it (so their packets, rates
        // and jitter are logged under its Steam ID): exact basis only (E6),
        // never Steam's remote (any this session reported) or a relay
        // endpoint, never another player's;
        // the direct sighting only as a fallback on a relayed session. A set,
        // not a pick: with the same inputs it stays the same.
        let relayed = v.evidence.remote_is_relay(&det);
        let want: Vec<SocketAddrV4> = if is_live {
            players
                .direct_endpoints(*id, t, relayed)
                .into_iter()
                .filter(|o| {
                    let e = o.ep;
                    let owner = by_endpoint.get(&e).copied();
                    v.state.remote != Some(e)
                        && !v.session_remotes.contains(&e)
                        && !v.relay_eps.contains(&e)
                        && !relay_ip(*e.ip())
                        && counted_player_ep(Some(e), o.by_cred, v.player_link, owner, *id)
                            .is_some()
                })
                .map(|o| o.ep)
                .collect()
        } else {
            Vec::new()
        };
        if want == v.player_eps {
            continue;
        }
        for e in &v.player_eps {
            if want.contains(e) {
                continue;
            }
            // Its counters stay, and stay the player's: they continue if
            // the endpoint comes back.
            if by_endpoint.get(e) == Some(id)
                && v.state.remote != Some(*e)
                && !v.relay_eps.contains(e)
            {
                by_endpoint.remove(e);
                left.insert(*e, (*id, t));
            }
            let e = store.ep_text(*e);
            store.event(t, "player_stream_unattributed", &format!("{id} {e}"))?;
        }
        for e in &want {
            if v.player_eps.contains(e) {
                continue;
            }
            if newly_counted(Some(*e), by_endpoint.get(e).copied(), *id).is_some() {
                by_endpoint.insert(*e, *id);
            }
            left.remove(e);
            let e = store.ep_text(*e);
            store.event(t, "player_stream_attributed", &format!("{id} {e}"))?;
        }
        v.player_eps = want;
    }
    Ok(())
}

/// Whether one of a player's own endpoints counts for it: only on an exact
/// basis (its own credential, or an exact link on the same address; a
/// timing guess could belong to another player, an earlier attribution bug)
/// and when no other peer already owns the endpoint.
fn counted_player_ep(
    ep: Option<SocketAddrV4>,
    by_cred: bool,
    link: Option<playerip::Link>,
    owner: Option<SteamId>,
    id: SteamId,
) -> Option<SocketAddrV4> {
    let ep = ep?;
    // An endpoint that carried the session's credential is exact too.
    let exact = by_cred || link.is_some_and(|l| l.source.exact() && l.ip == *ep.ip());
    (exact && owner.is_none_or(|o| o == id)).then_some(ep)
}

/// The endpoint to add to `by_endpoint` for a player: `want`, unless it is
/// already mapped to that player (once Steam's remote was attributed and
/// logged again on every poll). [`update_players`] keeps Steam's remote and
/// relay endpoints out of the set and logs only an endpoint joining it, so
/// none is logged twice.
fn newly_counted(
    want: Option<SocketAddrV4>,
    owner: Option<SteamId>,
    id: SteamId,
) -> Option<SocketAddrV4> {
    want.filter(|_| owner != Some(id))
}

/// Whether an endpoint has carried both a request-sized send and a
/// reply-sized receive, in either traffic map.
fn stun_like(
    ep: &SocketAddrV4,
    traffic: &HashMap<SocketAddrV4, Traffic>,
    side: &SteamSide,
) -> bool {
    [traffic.get(ep), side.traffic.get(ep)]
        .into_iter()
        .flatten()
        .any(|tr| tr.saw_req && tr.saw_reply)
}

/// How long an ended session's relays (`PeerView::ended_relays`) stay tied
/// to its player in the relay step: until its last packets have left the
/// rate window.
const ENDED_RELAYS_NS: i128 = RATE_WINDOW_NS + RATE_LAG_NS;

/// The relay step, after each Steam poll (rules in `relay.rs`):
/// 1. run the four detectors for every live peer and log changes
///    (`relay_evidence`);
/// 2. decide each relayed peer's relay host, the one carrying the RTT
///    (Steam's remote in E2 mode, the `pick` rule in E1 mode; for a
///    one-sided session, `PeerView::own_remote`, the newest session relay,
///    never Steam's remote);
/// 3. if exactly one peer is relayed, attribute to it every endpoint
///    `relay::relay_set` accepts, on any relay host or site, except one the
///    packets tie to another player's session, live or ended less than
///    [`ENDED_RELAYS_NS`] ago (the E1 pick and the timed endpoint skip
///    those too). Added endpoints go into `by_endpoint`, so from then on
///    their packets count for the peer (pps, bytes, STUN RTT) exactly like
///    a direct peer's. Each change is logged as `relay_attributed` /
///    `relay_unattributed` (detail: `<id> <ip:port>`);
/// 4. place the relay host (site and GeoIP) when it changes.
#[allow(clippy::too_many_arguments)]
fn update_relays(
    active: &[(SteamId, P2PState)],
    peers: &mut HashMap<SteamId, PeerView>,
    by_endpoint: &mut HashMap<SocketAddrV4, SteamId>,
    traffic: &mut HashMap<SocketAddrV4, Traffic>,
    side: &SteamSide,
    ctx: &RelayCtx<'_>,
    store: &Store,
    t: i128,
) -> Result<()> {
    let det = ctx.detectors;
    let reported: HashMap<SteamId, SocketAddrV4> = active
        .iter()
        .filter_map(|(id, st)| st.remote.map(|r| (*id, r)))
        .collect();
    let all_reported: HashSet<SocketAddrV4> = reported.values().copied().collect();
    // Endpoints Steam reports for peers other than `id`.
    let others = |id: &SteamId| -> HashSet<SocketAddrV4> {
        reported
            .iter()
            .filter(|(o, _)| *o != id)
            .map(|(_, r)| *r)
            .collect()
    };

    // Candidates: steam.exe's unclaimed endpoints, endpoints already
    // attributed, and Steam's reported remotes (their packets may sit in
    // either map, so rates sum both). Only the live sessions read them: with
    // none, every step below is skipped or empty.
    let relay_addr = |ip: Ipv4Addr| ctx.is_relay_ip(ip);
    let candidates: Vec<relay::Candidate> = if active.is_empty() {
        Vec::new()
    } else {
        let mut keys: HashSet<SocketAddrV4> = side.traffic.keys().copied().collect();
        for v in peers.values() {
            keys.extend(v.relay_eps.iter().copied());
        }
        keys.extend(all_reported.iter().copied());
        let mut cands = Vec::with_capacity(keys.len());
        for ep in keys {
            let (pin, pout) = ep_rates(&ep, traffic, side, t);
            let stun = stun_like(&ep, traffic, side);
            cands.push(relay::Candidate::new(
                ep,
                pin,
                pout,
                stun,
                relay_addr(*ep.ip()),
            ));
        }
        cands
    };

    // 1. Evidence. Detector P also excludes endpoints already attributed to
    // other peers, and stays silent while another live peer is relayed by
    // Steam's flag, a relay-address remote or P's exact case, except in its
    // exact case: the player's own forwarded stream (see `relay::pattern`),
    // on an address that is this player's alone ([`LiveIps`]).
    // Each player's own forwarded stream, where there is one.
    let mut own_streams: HashMap<SteamId, f64> = HashMap::new();
    if active
        .iter()
        .any(|(id, _)| peers.get(id).is_some_and(|v| v.wrapped_in.fresh(t)))
    {
        // Not the loop's `LiveIps`: that one dates from the last poll, before
        // this poll's Steam remotes and session ends.
        let mut owners = LiveIps::default();
        owners.rebuild(peers);
        for (id, st) in active {
            if let (Some(r), Some(v)) = (st.remote, peers.get(id))
                && owners.owner(*r.ip()) == Some(*id)
                && let Some(pps) = v.wrapped_in.rate_from(*r.ip(), t)
            {
                own_streams.insert(*id, pps);
            }
        }
    }
    // Whether P's exact case holds from an earlier poll for Steam's current
    // remote (`PeerView::own_latch`): then this PC's sending rate no longer
    // gates it.
    let held =
        |id: &SteamId, r: SocketAddrV4| peers.get(id).is_some_and(|v| v.own_latch == Some(r));
    let exact: HashSet<SteamId> = active
        .iter()
        .filter(|(id, st)| {
            st.remote.is_some_and(|r| {
                relay::own_stream_pattern(r, &candidates, own_streams.get(id).copied(), held(id, r))
            })
        })
        .map(|(id, _)| *id)
        .collect();
    // A one-sided session's stream arrives on the nearby relay endpoint too,
    // so it silences the guarded rule for the others like any relayed peer.
    let relayed_by_other_signals: HashSet<SteamId> = active
        .iter()
        .filter(|(id, st)| {
            st.using_relay || exact.contains(id) || st.remote.is_some_and(|r| relay_addr(*r.ip()))
        })
        .map(|(id, _)| *id)
        .collect();
    for (id, st) in active {
        // (This loop changes no `relay_eps`, so they read as at its start.)
        let mut p_claimed = others(id);
        for (o, v) in peers.iter() {
            if o != id {
                p_claimed.extend(v.relay_eps.iter().copied());
            }
        }
        let others_relayed = relayed_by_other_signals.iter().any(|o| o != id);
        let Some(view) = peers.get_mut(id) else {
            continue;
        };
        let ip = st.remote.map(|r| *r.ip());
        let own_stream = own_streams.get(id).copied();
        let hold = st.remote.is_some() && view.own_latch == st.remote;
        let own = exact.contains(id);
        view.own_remote = det.pattern && own;
        view.own_latch = st.remote.filter(|_| own);
        let ev = Evidence {
            flag: st.using_relay,
            pattern: st.remote.is_some_and(|r| {
                relay::pattern(r, &candidates, &p_claimed, others_relayed, own_stream, hold)
            }),
            asn: ctx
                .asn
                .map(|db| ip.and_then(|ip| db.number(ip.into())) == Some(VALVE_ASN)),
            list: ip.is_some_and(valve::is_relay_address),
        };
        view.evidence = ev;
        if view.logged_evidence != Some(ev) {
            let remote = store.opt_ep_text(st.remote);
            store.event(
                t,
                "relay_evidence",
                &format!(
                    "{id} {} relayed={} remote={remote}",
                    ev.log_detail(),
                    u8::from(ev.relayed(&det))
                ),
            )?;
            view.logged_evidence = Some(ev);
        }
    }

    // 2. Which peers are relayed, and the relay host shown for each (the
    //    one carrying the RTT).
    let relayed: Vec<SteamId> = active
        .iter()
        .map(|(id, _)| *id)
        .filter(|id| peers.get(id).is_some_and(|v| v.evidence.relayed(&det)))
        .collect();
    let flag_only: Vec<SteamId> = active
        .iter()
        .map(|(id, _)| *id)
        .filter(|id| {
            peers
                .get(id)
                .is_some_and(|v| v.evidence.relayed(&det) && !v.evidence.remote_is_relay(&det))
        })
        .collect();
    // Relay endpoints the packets tie to a session (`session_relays`), and
    // those of a session that ended less than `ENDED_RELAYS_NS` ago (its
    // last packets still count in the rates), with their player. No
    // rate-based or timed step gives one of them to another player, even
    // when that player's packets tie it to its session too (then it is
    // shared, and a shared endpoint counts for nobody, as in
    // `own_session_relays`). Online: when one of two relayed players left,
    // the other was attributed the departed player's session relay for
    // 6.6 s, until its rate drained. Only the steps for a single relayed or
    // flag-only peer read them, so they are gathered only then.
    let tied: Vec<(SteamId, SocketAddrV4)> = if relayed.len() == 1 || flag_only.len() == 1 {
        peers
            .iter()
            .flat_map(|(o, v)| {
                let ended = v
                    .ended_relays
                    .iter()
                    .filter(|(_, end)| t - *end < ENDED_RELAYS_NS)
                    .map(|(e, _)| e);
                v.session_relays.iter().chain(ended).map(move |e| (*o, *e))
            })
            .collect()
    } else {
        Vec::new()
    };
    let tied_to_others = |id: SteamId| tied.iter().filter(move |(o, _)| *o != id).map(|(_, e)| *e);
    let e1_ep = match flag_only[..] {
        [id] => {
            let mut claimed = all_reported.clone();
            claimed.extend(tied_to_others(id));
            relay::pick(1, &candidates, &claimed)
        }
        _ => None,
    };
    // The one unnamed-relay session, if its relay endpoint can be timed.
    let timed: Option<(SteamId, SocketAddrV4)> = match flag_only[..] {
        [id] => {
            let mut claimed = all_reported.clone();
            claimed.extend(tied_to_others(id));
            for (o, v) in peers.iter() {
                if *o != id {
                    claimed.extend(v.relay_eps.iter().copied());
                }
            }
            let v = &peers[&id];
            let found = v.timed_relay.filter(|e| !claimed.contains(e)).or_else(|| {
                let start = v.session_start?;
                let others: Vec<i128> = peers
                    .iter()
                    .filter(|(o, _)| **o != id)
                    .filter_map(|(_, o)| o.last_session_start)
                    .collect();
                let cands: Vec<(SocketAddrV4, i128)> = candidates
                    .iter()
                    .filter(|c| {
                        c.relay_addr
                            && !claimed.contains(&c.ep)
                            && c.ep.port() != relay::STUN_SERVER_PORT
                            && c.pps > 0.0
                    })
                    .filter_map(|c| Some((c.ep, ep_active_since(&c.ep, traffic, side)?)))
                    .collect();
                timed_relay(start, &others, &cands, t)
            });
            found.map(|e| (id, e))
        }
        _ => None,
    };
    if let Some((id, ep)) = timed
        && let Some(v) = peers.get_mut(&id)
        && v.timed_relay != Some(ep)
    {
        v.timed_relay = Some(ep);
        let ep = store.ep_text(ep);
        store.event(t, "relay_timed", &format!("{id} {ep}"))?;
    }
    let mut want_ip: HashMap<SteamId, Ipv4Addr> = HashMap::new();
    for (id, st) in active {
        let Some(v) = peers.get(id) else { continue };
        if v.own_remote {
            // Steam's remote is not a relay: the relay is the newest one the
            // packets tied to this session, else unknown.
            if let Some(e) = v.session_relays.last() {
                want_ip.insert(*id, *e.ip());
            }
        } else if v.evidence.remote_is_relay(&det) {
            if let Some(r) = st.remote {
                want_ip.insert(*id, *r.ip());
            }
        } else if let Some((_, ep)) = timed.filter(|(o, _)| o == id) {
            want_ip.insert(*id, *ep.ip());
        } else if flag_only.first() == Some(id)
            && let Some(ep) = e1_ep
        {
            want_ip.insert(*id, *ep.ip());
        }
    }
    // 3 and 4. Attribute (for the single relayed peer, if there is exactly
    // one, or the unnamed-relay session's timed endpoint), and place the
    // relay. Peers that left get nothing.
    // Still connected with an address: a session winding down reports no
    // address while "connecting", which withdraws the evidence but says
    // nothing against the relay (in one run four relayed players read `direct`).
    let still_active: HashSet<SteamId> = active
        .iter()
        .filter(|(_, st)| st.active && st.remote.is_some())
        .map(|(id, _)| *id)
        .collect();
    for (id, view) in peers.iter_mut() {
        let ip = want_ip.get(id).copied();
        let want = if relayed.len() == 1 && relayed[0] == *id {
            let pick = if flag_only.first() == Some(id) {
                e1_ep
            } else {
                None
            };
            let mut claimed = others(id);
            claimed.extend(tied_to_others(*id));
            relay::relay_set(
                &candidates,
                reported.get(id).copied(),
                &claimed,
                &view.relay_eps,
                pick,
            )
        } else if let Some((_, ep)) = timed.filter(|(o, _)| o == id) {
            vec![ep]
        } else {
            Vec::new()
        };
        if want != view.relay_eps {
            for old in view.relay_eps.iter().filter(|e| !want.contains(e)) {
                // Unless another player's session took the endpoint over
                // in this poll (its mapping and counters are that
                // session's now).
                if by_endpoint.get(old).is_none_or(|o| o == id) {
                    by_endpoint.remove(old);
                    // Its counters were steam.exe's, not the game's: drop
                    // them so the relay never shows up in the game's
                    // "unattributed" list.
                    traffic.remove(old);
                }
                let old = store.ep_text(*old);
                store.event(t, "relay_unattributed", &format!("{id} {old}"))?;
            }
            for new in want.iter().filter(|e| !view.relay_eps.contains(e)) {
                by_endpoint.insert(*new, *id);
                let new = store.ep_text(*new);
                store.event(t, "relay_attributed", &format!("{id} {new}"))?;
            }
            view.relay_eps = want;
        }
        if view.relay_ip != ip {
            // The relay evidence was withdrawn while the session goes on (once
            // 4 s of pattern evidence on a direct player's address): the
            // stored relay row would otherwise label a direct player relayed.
            // A peer that left keeps its row for the summary.
            if ip.is_none() && view.relay_ip.is_some() && still_active.contains(id) {
                store.delete_geo(*id, GeoSubject::Relay)?;
            }
            view.relay_ip = ip;
            view.relay_geo = None;
            if let Some(ip) = ip {
                locate_relay(view, *id, ip, ctx, store)?;
            }
        }
    }
    Ok(())
}

/// Place a relay server: Steam's relay site if its /24 matches one (Valve's
/// published coordinates), plus the GeoIP estimate. Distance and bound are
/// to the **relay**, and stored as a `relay` geo row.
fn locate_relay(
    view: &mut PeerView,
    id: SteamId,
    ip: Ipv4Addr,
    ctx: &RelayCtx<'_>,
    store: &Store,
) -> Result<()> {
    let site = valve::site(ip);
    let g = ctx.geodb.and_then(|db| db.lookup(IpAddr::V4(ip)));
    let (distance_km, bound_ms) = distance_and_bound(ctx.home, relay_location(site, &g));
    let r = RelayGeo {
        site,
        geo: g,
        distance_km,
        bound_ms,
    };
    store.upsert_geo(id, GeoSubject::Relay, &relay_geo_row(&r))?;
    view.relay_geo = Some(r);
    Ok(())
}

/// A relay's place: its Valve site's coordinates, else GeoIP's.
fn relay_location(site: Option<&'static Pop>, g: &Option<GeoInfo>) -> Option<LatLon> {
    site.map(|p| LatLon {
        lat: p.lat,
        lon: p.lon,
    })
    .or(g.as_ref().and_then(|g| g.location))
}

/// A relay's stored `geo` row.
fn relay_geo_row(r: &RelayGeo) -> GeoRow<'_> {
    let (site, g) = (r.site, &r.geo);
    let loc = relay_location(site, g);
    GeoRow {
        country: g.as_ref().and_then(|g| g.country.as_deref()),
        city: g.as_ref().and_then(|g| g.city.as_deref()),
        lat: loc.map(|l| l.lat),
        lon: loc.map(|l| l.lon),
        // Site coordinates are Valve's own; GeoIP's radius doesn't apply.
        accuracy_km: if site.is_some() {
            None
        } else {
            g.as_ref().and_then(|g| g.accuracy_km)
        },
        distance_km: r.distance_km,
        fiber_bound_ms: r.bound_ms,
        site: site.map(|p| p.code),
    }
}

/// Write one `traffic` row per counted endpoint (peers, relays, the game's
/// other contacts): rates, running totals, the largest inbound gap, and for
/// wrapped relay endpoints the payload estimate. The STUN counters (running
/// totals) let `nrep%` be recomputed over any interval afterwards.
#[allow(clippy::too_many_arguments)]
fn log_traffic(
    traffic: &HashMap<SocketAddrV4, Traffic>,
    side: &SteamSide,
    by_endpoint: &HashMap<SocketAddrV4, SteamId>,
    left: &LeftEndpoints,
    peers: &HashMap<SteamId, PeerView>,
    matcher: &StunMatcher,
    store: &Store,
    t: i128,
) -> Result<()> {
    for (ep, tr) in traffic {
        let owner = endpoint_owner(ep, by_endpoint, left);
        let role = match owner.and_then(|id| peers.get(&id)) {
            Some(v) if v.is_relay_endpoint(ep) => Some(Role::of(stun_like(ep, traffic, side))),
            _ => None,
        };
        let direct = owner
            .and_then(|id| peers.get(&id))
            .is_some_and(|v| v.player_eps.contains(ep) && v.state.remote != Some(*ep));
        let role_str = match (role, owner) {
            (Some(r), _) => r.as_str(),
            (None, Some(_)) if direct => "player_direct",
            (None, Some(_)) => "peer",
            (None, None) => "game",
        };
        let (pps_in, pps_out) = ep_rates(ep, traffic, side, t);
        store.insert_traffic(&TrafficRow {
            t_ns: t,
            steam_id: owner,
            remote: *ep,
            role: role_str,
            pps_in,
            pps_out,
            pkts_in: tr.pkts_in,
            pkts_out: tr.pkts_out,
            bytes_in: tr.bytes_in,
            bytes_out: tr.bytes_out,
            payload: role.and_then(|r| {
                relay::payload_estimate(r, tr.bytes_in, tr.pkts_in, tr.bytes_out, tr.pkts_out)
            }),
            max_gap_in_ms: tr.max_gap_in_ns as f64 / 1e6,
            jit_in: stream_stats(&tr.jit_in, t),
            jit_out: stream_stats(&tr.jit_out, t),
            stun: matcher.counters(ep),
        })?;
    }
    Ok(())
}

/// A stream older than this at logging time is left out of the row, so an
/// endpoint that went quiet (after a path change, say) doesn't repeat its
/// last jitter forever. One log interval: a live 12 Hz stream always has a
/// packet within it, even with ETW's ~1 s batch delay.
const STREAM_STALE_NS: i128 = 5_000_000_000;

/// A stream's jitter, size and period for the log, once it has a value and
/// while it is still receiving packets.
fn stream_stats(j: &StreamJitter, t_now: i128) -> Option<StreamStats> {
    if t_now - j.last_ns()? > STREAM_STALE_NS {
        return None;
    }
    Some(StreamStats {
        jitter_ms: j.jitter_ms()?,
        size: j.size()?,
        period_ms: j.period_ms()?,
    })
}

/// The packet-selection rule described on [`drain_etw`], as a pure function
/// so it can be unit-tested: steam.exe packets count only for known peer
/// endpoints; the game's packets always count; everything else is ignored.
fn counts_packet(
    pid: u32,
    remote: SocketAddrV4,
    game_pid: u32,
    steam_pid: u32,
    by_endpoint: &HashMap<SocketAddrV4, SteamId>,
) -> bool {
    if pid == steam_pid {
        by_endpoint.contains_key(&remote)
    } else {
        pid == game_pid
    }
}

#[allow(clippy::too_many_arguments)]
/// Process every ETW event waiting in the channel (non-blocking).
///
/// `try_recv()` returns immediately: `Ok(event)` if one is queued, `Err` when
/// the queue is empty, which ends the `while let` loop. For each event:
/// decode it with the calibrated byte order, update packet counters, feed the
/// STUN matcher, and if that completes an RTT sample, store it and add it
/// to the peer's rolling statistics.
///
/// Which packets count:
/// - **steam.exe**: only packets to or from an endpoint Steam reports for a
///   live peer. The Steam client sends and receives the game's P2P traffic
///   (STUN checks included), but it also talks to Valve's servers, friends
///   chat and so on, which must stay out of the table.
/// - **the game**: every packet, so its other contacts (e.g. matchmaking
///   servers) still appear in the "unattributed" list.
/// - **steam.exe's other packets** go to `side` instead: that's where a
///   relayed peer's traffic shows up until its relay endpoint is attributed
///   (see `relay.rs`), and RTT samples there are kept per endpoint.
/// - anything else (this program's calibration packets): ignored.
fn drain_etw(
    t: &etw::UdpTrace,
    bo: ByteOrder,
    game_pid: u32,
    steam_pid: u32,
    sizes: (u32, u32),
    matcher: &mut StunMatcher,
    traffic: &mut HashMap<SocketAddrV4, Traffic>,
    side: &mut SteamSide,
    by_endpoint: &HashMap<SocketAddrV4, SteamId>,
    peers: &mut HashMap<SteamId, PeerView>,
    store: &Store,
) -> Result<()> {
    while let Ok(raw) = t.rx.try_recv() {
        let d = bo.decode(&raw);
        let counted = counts_packet(raw.pid, d.remote, game_pid, steam_pid, by_endpoint);
        let steam_other = !counted && raw.pid == steam_pid;
        if !counted && !steam_other {
            continue;
        }
        let map = if counted {
            &mut *traffic
        } else {
            &mut side.traffic
        };
        let tr = map.entry(d.remote).or_default();
        if tr.last_any_ns == 0 || d.t_ns - tr.last_any_ns > IDLE_NS {
            tr.active_since_ns = d.t_ns;
        }
        tr.last_any_ns = tr.last_any_ns.max(d.t_ns);
        match d.dir {
            Direction::Send => {
                tr.pkts_out += 1;
                tr.bytes_out += d.size as u64;
                tr.rate_out.push(d.t_ns);
                tr.jit_out.observe(d.size, d.t_ns);
                tr.saw_req |= d.size == sizes.0;
            }
            Direction::Recv => {
                tr.pkts_in += 1;
                tr.bytes_in += d.size as u64;
                tr.rate_in.push(d.t_ns);
                tr.jit_in.observe(d.size, d.t_ns);
                tr.saw_reply |= d.size == sizes.1;
                if tr.last_in_ns != 0 {
                    tr.max_gap_in_ns = tr.max_gap_in_ns.max(d.t_ns - tr.last_in_ns);
                } else {
                    tr.first_in_ns = d.t_ns;
                }
                tr.last_in_ns = d.t_ns;
            }
        }
        if let Some(m) = matcher.observe(&d) {
            let sample = RttSample {
                t_ns: m.t_ns,
                rtt_ms: m.rtt_ms,
                source: RttSource::EtwStun,
            };
            let id = if counted {
                // Not a shared relay remote, and not one of the player's own
                // endpoints: checks there test another path than the one in use.
                // Only a live player (an endpoint can outlast its session).
                by_endpoint.get(&m.remote).copied().filter(|id| {
                    peers.get(id).is_some_and(|v| {
                        live(v)
                            && !(v.shared_remote && v.state.remote == Some(m.remote))
                            && !(v.player_eps.contains(&m.remote)
                                && !v.is_relay_endpoint(&m.remote))
                    })
                })
            } else {
                None
            };
            store.insert_rtt(id, m.remote, &sample)?;
            match id.and_then(|id| peers.get_mut(&id)) {
                Some(view) => {
                    view.last_rtt_ns = view.last_rtt_ns.max(m.t_ns);
                    if m.t_ns - view.exact_rtt_ns > EXACT_HOLD_NS {
                        view.push_rtt(m.rtt_ms);
                    }
                }
                None if steam_other => side
                    .rtt
                    .entry(m.remote)
                    .or_insert_with(|| Rolling::new(side.window))
                    .push(m.rtt_ms),
                None => {}
            }
        }
    }
    Ok(())
}

/// Move TCP events from the ETW thread into the TCP fallback state
/// (on unless `--no-tcp`). Only steam.exe segments to an endpoint Steam reports for a
/// peer count; Steam's own server connection and everything else is
/// ignored. No RTT is taken from TCP (send events are stamped at
/// acknowledgement; see `tcp.rs`), so nothing reaches the RTT table.
fn drain_tcp(
    t: &etw::UdpTrace,
    bo: ByteOrder,
    steam_pid: u32,
    tcp: &mut TcpPaths,
    skip: Option<&mut etw::TcpSkip>,
    by_endpoint: &HashMap<SocketAddrV4, SteamId>,
    store: &Store,
) -> Result<()> {
    let Some(rx) = &t.tcp_rx else {
        return Ok(());
    };
    let mut skip = skip;
    if let Some(sk) = skip.as_deref_mut() {
        sk.readmit(|ep| by_endpoint.contains_key(ep));
    }
    while let Ok(raw) = rx.try_recv() {
        let s = bo.decode_tcp(&raw);
        if !tcp_seg_counts(&s, steam_pid, by_endpoint) {
            if let Some(sk) = skip.as_deref_mut()
                && !by_endpoint.contains_key(&s.remote)
            {
                sk.not_peer(&raw, s.remote);
            }
            continue;
        }
        if let Some(sk) = skip.as_deref_mut() {
            sk.peer(&raw);
        }
        let kind = match s.kind {
            etw::TcpKind::Send => "send",
            etw::TcpKind::Recv => "recv",
            etw::TcpKind::Retransmit => "retx",
            etw::TcpKind::Copy => "copy",
        };
        store.insert_tcp_seg(s.t_ns, s.remote, kind, s.size, s.send_times)?;
        tcp.observe(&s);
    }
    Ok(())
}

/// Whether a decoded TCP event counts for a peer: its remote must be an
/// endpoint Steam reports for one, and a send must carry steam.exe's PID.
/// Receives, copies and retransmits were already matched to steam.exe's
/// connections by local port in `etw.rs`: the kernel doesn't log steam.exe's
/// PID on receives, nor on a retransmit driven by TCP's own timer.
fn tcp_seg_counts(
    s: &etw::TcpSegment,
    steam_pid: u32,
    by_endpoint: &HashMap<SocketAddrV4, SteamId>,
) -> bool {
    (s.kind != etw::TcpKind::Send || s.pid == steam_pid) && by_endpoint.contains_key(&s.remote)
}

/// RTT on the TCP fallback from Windows' TCP statistics: find Steam's
/// connection to `remote` once (and switch its statistics on). The main
/// loop reads it every ~10 ms into a rolling minimum; here, every poll, the
/// latest reading is logged in `tcp_estats` and the 10 s minimum is stored
/// as a `tcp_estats` RTT sample and added to the peer's `tcp_rtt`.
fn tcp_rtt_step(
    view: &mut PeerView,
    id: SteamId,
    remote: SocketAddrV4,
    steam_pid: u32,
    store: &Store,
    t: i128,
) -> Result<()> {
    let remote_text = store.ep_text(remote);
    if view.tcp_conn.as_ref().is_none_or(|c| c.remote != remote) {
        view.tcp_conn = None;
        let Some(row) = estats::find_connection(remote, steam_pid) else {
            return Ok(());
        };
        match estats::enable(&row) {
            Ok(()) => store.event(t, "tcp_estats_on", &format!("{id} {remote_text}"))?,
            Err(e) => {
                store.event(
                    t,
                    "tcp_estats_err",
                    &format!("{id} {remote_text} enable {e}"),
                )?;
                return Ok(());
            }
        }
        view.tcp_conn = Some(TcpConn {
            remote,
            row,
            latest: None,
            min: estats::MinRtt::default(),
        });
    }
    let Some(conn) = view.tcp_conn.as_mut() else {
        return Ok(());
    };
    match estats::read(&conn.row) {
        Ok(s) => {
            conn.min.update(s, t);
            conn.latest = Some(s);
            store.insert_tcp_estats(t, remote, &s)?;
            if let Some(min) = conn.min.min() {
                let sample = RttSample {
                    t_ns: t,
                    rtt_ms: min,
                    source: RttSource::TcpEstats,
                };
                store.insert_rtt(Some(id), remote, &sample)?;
                view.tcp_rtt.push(min);
                view.rtt_seq += 1;
            }
        }
        Err(e) => {
            // The connection closed or changed: look it up again next poll.
            store.event(t, "tcp_estats_err", &format!("{id} {remote_text} read {e}"))?;
            view.tcp_conn = None;
        }
    }
    Ok(())
}

/// One `traffic` row per TCP fallback path, role `peer_tcp`, with the TCP
/// matcher's counters in the STUN columns. Written next to the UDP rows,
/// which are unchanged.
fn log_tcp_traffic(
    tcp: &TcpPaths,
    by_endpoint: &HashMap<SocketAddrV4, SteamId>,
    store: &Store,
    t: i128,
) -> Result<()> {
    for (ep, p) in tcp.paths() {
        store.insert_traffic(&TrafficRow {
            t_ns: t,
            steam_id: by_endpoint.get(ep).copied(),
            remote: *ep,
            role: "peer_tcp",
            pps_in: p.rate_in.rate(t),
            pps_out: p.rate_out.rate(t),
            pkts_in: p.pkts_in,
            pkts_out: p.pkts_out,
            bytes_in: p.bytes_in,
            bytes_out: p.bytes_out,
            payload: None,
            max_gap_in_ms: p.max_gap_in_ns as f64 / 1e6,
            jit_in: stream_stats(&p.jit_in, t),
            jit_out: stream_stats(&p.jit_out, t),
            stun: tcp.counters(ep),
        })?;
    }
    Ok(())
}

/// Look up a peer's location once and store it, computing the distance and
/// speed-of-light bound if the user gave their own coordinates. Private and
/// LAN addresses are skipped (GeoIP can't place them).
/// `let Some(db) = geodb else { return Ok(()) };` is *let-else*: bind the
/// value if present, otherwise leave the function early. Events are stamped
/// with the poll's time `t`.
fn locate(
    view: &mut PeerView,
    id: SteamId,
    remote: SocketAddrV4,
    ctx: &RelayCtx<'_>,
    store: &Store,
    t: i128,
) -> Result<()> {
    let (geodb, home) = (ctx.geodb, ctx.home);
    let ip = IpAddr::V4(*remote.ip());
    // Remember the address even if the lookup finds nothing, so it isn't
    // retried on every poll; a new address triggers a new lookup.
    view.geo_ip = Some(*remote.ip());
    view.min_exact_ms = None;
    view.geo = None;
    view.geo_alt = None;
    view.geo_filled = false;
    view.distance_km = None;
    view.bound_ms = None;
    view.net_kind = None;
    view.inflated = false;
    if geo::is_non_public(ip) {
        return Ok(());
    }
    // A listed VPN, datacenter or satellite network: GeoIP places the
    // network, not the player, so the row says so (and leaves out the
    // inflation).
    let asn = ctx.asn.and_then(|db| db.lookup(ip));
    view.net_kind = geo::classify(
        *remote.ip(),
        asn.as_ref().map(|(n, org)| (*n, org.as_deref())),
        ctx.lists,
    );
    if let Some(k) = view.net_kind {
        store.event(t, "player_network", &format!("{id} {}", k.log_name()))?;
    }
    let Some(db) = geodb else { return Ok(()) };
    if let Some(mut g) = db.lookup(ip) {
        if let Some(g2) = ctx.geodb2.and_then(|d| d.lookup(ip)) {
            if geo::disagree(&g, &g2) {
                let c = |g: &GeoInfo| g.country.clone().unwrap_or_else(|| "?".into());
                store.event(
                    t,
                    "geo_disagree",
                    &format!(
                        "{id} {}={} {}={}",
                        ctx.geo_labels.0,
                        c(&g),
                        ctx.geo_labels.1,
                        c(&g2)
                    ),
                )?;
                view.geo_alt = Some(g2.clone());
            }
            // The database in use is the one shown, in full. When it knows
            // only the country and the other names the same country and
            // more, the other's place is shown, marked as uncertain; the
            // distance and the bound follow the place shown.
            if let Some(full) = geo::fill_in(&g, &g2) {
                store.event(t, "geo_filled", &format!("{id} {}", ctx.geo_labels.1))?;
                view.geo_alt = Some(std::mem::replace(&mut g, full));
                view.geo_filled = true;
            }
        }
        (view.distance_km, view.bound_ms) = distance_and_bound(home, g.location);
        store.upsert_geo(
            id,
            GeoSubject::Peer,
            &peer_geo_row(&g, view.distance_km, view.bound_ms),
        )?;
        view.geo = Some(g);
    }
    Ok(())
}

/// The distance from home to `loc` and its fiber bound, when both are known.
fn distance_and_bound(home: Option<LatLon>, loc: Option<LatLon>) -> (Option<f64>, Option<f64>) {
    match (home, loc) {
        (Some(h), Some(l)) => {
            let d = geo::great_circle_km(h, l);
            (Some(d), Some(geo::fiber_rtt_lower_bound_ms(d)))
        }
        _ => (None, None),
    }
}

/// A player's stored `geo` row.
fn peer_geo_row(g: &GeoInfo, distance_km: Option<f64>, bound_ms: Option<f64>) -> GeoRow<'_> {
    GeoRow {
        country: g.country.as_deref(),
        // A player's city is not stored; the database's coordinates
        // are, for the distance and bound columns.
        city: None,
        lat: g.location.map(|l| l.lat),
        lon: g.location.map(|l| l.lon),
        accuracy_km: g.accuracy_km,
        distance_km,
        fiber_bound_ms: bound_ms,
        site: None,
    }
}

/// A new home location: a located player's distance and bound, and its
/// relay's, follow from the places already found. Nothing is looked up or
/// logged again, and the lowest exact ping found so far (which caps the
/// distance shown) is kept.
fn rehome(view: &mut PeerView, id: SteamId, home: Option<LatLon>, store: &Store) -> Result<()> {
    if let Some(g) = &view.geo {
        (view.distance_km, view.bound_ms) = distance_and_bound(home, g.location);
        store.upsert_geo(
            id,
            GeoSubject::Peer,
            &peer_geo_row(g, view.distance_km, view.bound_ms),
        )?;
    }
    if let Some(r) = view.relay_geo.as_mut() {
        (r.distance_km, r.bound_ms) = distance_and_bound(home, relay_location(r.site, &r.geo));
        store.upsert_geo(id, GeoSubject::Relay, &relay_geo_row(r))?;
    }
    Ok(())
}

/// Format an optional number with `prec` decimals, or "-" when unknown.
/// `{x:.prec$}` takes the precision from the variable `prec`.
fn opt(v: Option<f64>, prec: usize) -> String {
    v.map(|x| format!("{x:.prec$}"))
        .unwrap_or_else(|| "-".into())
}

/// The relay's place: Valve's site code and city (e.g. `ams Amsterdam`), else
/// the GeoIP country and province/state. A site of Valve's list is Valve's
/// server, so its city is always shown; an address not on that list gets
/// no more detail than a player's place does.
fn relay_label(r: &RelayGeo) -> String {
    let precise = false;
    match (r.site, &r.geo) {
        (Some(p), _) => format!("{} {}", p.code, p.desc.split(" (").next().unwrap_or(p.desc)),
        (None, Some(g)) => format!("? {}", geo::place_label(g, precise)),
        (None, None) => "?".into(),
    }
}

/// Write to the player history what this session newly shows about each
/// live player: their character name (from the game's slots), their place
/// (country and region, labelled when it is a VPN, datacenter or satellite
/// network's) and the salted hashes of their addresses. Each value once per
/// session (`PeerView::hist_noted`).
fn note_history(
    h: &History,
    current: &[SteamId],
    peers: &mut HashMap<SteamId, PeerView>,
    game: &GameHook,
    t: i128,
) -> Result<()> {
    // What is unchanged since the last poll is skipped before anything is
    // formatted (`PeerView::hist_place_key` and the rest).
    for id in current {
        let Some(v) = peers.get_mut(id) else { continue };
        let mut new: Vec<(&'static str, String)> = Vec::new();
        if let Some(name) = game.char_name(*id)
            && !v
                .hist_noted
                .iter()
                .any(|(k, n)| *k == history::CHAR_NAME && n == name)
        {
            new.push((history::CHAR_NAME, name.to_string()));
        }
        // The player's game reported another ID than their account: once
        // per session, under the account, and the reported ID itself when
        // it reads (shown beside the real one).
        if let Some(class) = game.id_altered(*id)
            && !v.hist_noted.iter().any(|(k, _)| *k == history::ID_ALTERED)
        {
            new.push((history::ID_ALTERED, class.to_string()));
        }
        if let Some(reported) = game.id_reported(*id) {
            new.push((history::ID_REPORTED, reported.to_string()));
        }
        // Attributes the game's rules don't allow (the stat check): once
        // per session, with the numbers.
        if !v
            .hist_noted
            .iter()
            .any(|(k, _)| *k == history::INVALID_STATS)
            && let Some(found) = game.invalid_stats(*id)
        {
            new.push((history::INVALID_STATS, found));
        }
        let place_key = (v.geo_ip, v.net_kind, v.geo.is_some());
        if v.hist_place_key != Some(place_key) {
            v.hist_place_key = Some(place_key);
            if let Some(g) = &v.geo {
                let mut place = geo::place_label(g, false);
                if let Some(k) = v.net_kind {
                    place = format!("{place} {}", k.label());
                }
                new.push((history::PLACE, place));
            }
        }
        // Salted hashes of the player's public addresses (made in
        // `update_blocks` when the shared-exit index is on), never the
        // addresses. The list only grows within a session.
        for (_, hash) in v.addr_hashes.iter().skip(v.hist_hashes) {
            new.push((history::IP_HASH, history::hex(hash)));
        }
        v.hist_hashes = v.addr_hashes.len();
        for key in new {
            if !v.hist_noted.contains(&key) {
                h.record(*id, key.0, &key.1, t)?;
                v.hist_noted.insert(key);
            }
        }
    }
    Ok(())
}

/// The status lines above the table: home, your own connection, and a
/// recent "several players stalled" verdict.
fn status_lines(
    home: HomeSource,
    base: &HashMap<ProbeTarget, Recent>,
    prober: Option<&Prober>,
    stall: Option<&Stall>,
    t: i128,
) -> Vec<String> {
    let mut v = vec![home.text()];
    let part = |tg: ProbeTarget, label: String| {
        base.get(&tg)
            .and_then(Recent::summary)
            .map(|(med, lost, n)| {
                let m = if med.is_nan() {
                    "-".into()
                } else {
                    format!("{med:.0} ms")
                };
                format!("{label} {m} (lost {lost}/{n})")
            })
    };
    let relay_label = prober.and_then(Prober::relay).map_or("relay".into(), |ip| {
        valve::site(ip).map_or("Valve relay".into(), |s| format!("relay {}", s.code))
    });
    let parts: Vec<String> = [
        part(ProbeTarget::Router, "router".into()),
        part(ProbeTarget::Relay, relay_label),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !parts.is_empty() {
        v.push(format!("your connection (last 30 s): {}", parts.join(", ")));
    }
    if let Some(s) = stall
        && (s.active || t - s.at < 60_000_000_000)
    {
        let when = (t - s.at) / 1_000_000_000;
        v.push(format!(
            "!! {} players stalled at once ({when} s ago): {}",
            s.n,
            s.verdict.text()
        ));
    }
    v
}

/// Your own connection as figures, for a front end (`status_lines` gives
/// the same as text).
fn own_connection(
    base: &HashMap<ProbeTarget, Recent>,
    prober: Option<&Prober>,
    stall: Option<&Stall>,
    t: i128,
) -> OwnConnection {
    let probe = |tg: ProbeTarget| {
        let recent = base.get(&tg)?;
        let (med, lost, sent) = recent.summary()?;
        Some(ProbeView {
            median_ms: (!med.is_nan()).then_some(med),
            lost,
            sent,
            newest: recent
                .newest()
                .map(|p| p.map(|(at_ns, ms)| ProbeSample { at_ns, ms })),
        })
    };
    OwnConnection {
        router: probe(ProbeTarget::Router),
        relay: probe(ProbeTarget::Relay),
        relay_site: prober
            .and_then(Prober::relay)
            .and_then(valve::site)
            .map(|s| s.code),
        stall: stall
            .filter(|s| s.active || t - s.at < 60_000_000_000)
            .map(|s| StallView {
                players: s.n,
                secs_ago: (t - s.at) / 1_000_000_000,
                active: s.active,
                verdict: s.verdict,
            }),
    }
}

/// Cut a label to `w` characters for a fixed-width column.
fn trunc(s: &str, w: usize) -> String {
    s.chars().take(w).collect()
}

// ---------------------------------------------------------------------------
// The live table: `snapshot` decides, `render` formats (see `view.rs`)
// ---------------------------------------------------------------------------

/// Hand a snapshot to the front end, or print it on the command line.
/// Handing over never blocks and replaces a frame the front end hasn't
/// taken yet (`view::Latest`), so the loop never waits on it and nothing
/// piles up.
fn publish(ctl: &Control, snap: Snapshot) {
    match &ctl.snapshots {
        Some(slot) => slot.put(snap),
        None => print!("{}", render(&snap)),
    }
}

/// How often Steam is asked for a player's avatar before giving up (once
/// per table, so about a minute).
const AVATAR_TRIES: u32 = 60;

/// The avatars of the players in the session, for a front end. Steam has
/// a picture ready or not yet; it is asked again each table until it has,
/// at most [`AVATAR_TRIES`] times, and never again once it gave one.
#[derive(Default)]
struct Avatars {
    got: HashMap<SteamId, Arc<AvatarImage>>,
    tries: HashMap<SteamId, u32>,
}

impl Avatars {
    /// Forget the players who left and ask (`read`) for the pictures still
    /// missing.
    fn refresh(
        &mut self,
        current: &[SteamId],
        mut read: impl FnMut(SteamId) -> Option<AvatarImage>,
    ) {
        self.got.retain(|id, _| current.contains(id));
        self.tries.retain(|id, _| current.contains(id));
        for id in current {
            if self.got.contains_key(id) {
                continue;
            }
            let tries = self.tries.entry(*id).or_default();
            if *tries >= AVATAR_TRIES {
                continue;
            }
            *tries += 1;
            if let Some(image) = read(*id) {
                self.got.insert(*id, Arc::new(image));
            }
        }
    }

    /// Give each row its player's picture.
    fn fill(&self, snap: &mut Snapshot) {
        for p in &mut snap.peers {
            p.avatar = self.got.get(&p.steam_id).cloned();
        }
    }
}

/// The most names Steam is asked for in one table for the accounts on its
/// block list (a long list is named over a few seconds, not at once).
const BLOCK_NAME_ASKS: usize = 8;

/// Steam's block list with names, for a front end's block page. The list
/// is the one the monitor already reads; the names come from Steam's own
/// cache, asked for a few accounts per table, in turn: an account Steam
/// has no name for waits until every other unnamed account has been asked,
/// so a few it never names can't keep the rest waiting. The shared copy is
/// made again only when the list or a name changed.
#[derive(Default)]
struct SteamBlockNames {
    names: HashMap<SteamId, String>,
    /// The unnamed accounts asked in this round, which Steam had no name
    /// for; the round starts again once none is left to ask.
    asked: HashSet<SteamId>,
    shown: Arc<Vec<Who>>,
}

impl SteamBlockNames {
    fn refresh(
        &mut self,
        blocked: &HashSet<SteamId>,
        mut name: impl FnMut(SteamId) -> Option<String>,
    ) {
        let mut changed = self.shown.len() != blocked.len()
            || self.shown.iter().any(|w| !blocked.contains(&w.steam_id));
        let mut asks = 0;
        for id in blocked {
            if asks == BLOCK_NAME_ASKS {
                break;
            }
            if self.names.contains_key(id) || self.asked.contains(id) {
                continue;
            }
            asks += 1;
            match name(*id) {
                Some(n) => {
                    self.names.insert(*id, n);
                    changed = true;
                }
                None => {
                    self.asked.insert(*id);
                }
            }
        }
        // Every unnamed account had its turn: the next table starts a new
        // round.
        if asks < BLOCK_NAME_ASKS {
            self.asked.clear();
        }
        if !changed {
            return;
        }
        self.names.retain(|id, _| blocked.contains(id));
        let mut list: Vec<Who> = blocked
            .iter()
            .map(|id| Who {
                steam_id: *id,
                name: self.names.get(id).cloned(),
            })
            .collect();
        list.sort_by_key(|w| w.steam_id);
        self.shown = Arc::new(list);
    }
}

/// A set for a front end's snapshot: the shared copy `shown` again while
/// `now` equals it (compared without allocating), a new one when it changed.
fn share_unchanged<T: Clone + PartialEq>(
    shown: &mut Option<Arc<T>>,
    now: Option<&T>,
) -> Option<Arc<T>> {
    if shown.as_deref() != now {
        *shown = now.map(|s| Arc::new(s.clone()));
    }
    shown.clone()
}

/// Read every request a front end sent since the last poll. `Block` and
/// `Unblock` are carried out here: they change ds3sm's block list
/// (`command` event; the block caches reload at once, so the next poll
/// enforces it), or without the player history are logged as
/// `command_unhandled`. The others (`Leave`, `ClearBlockedMe`,
/// `ThoroughCheck`, `TempBlock`, `ReloadSettings` and, with the `actions`
/// feature, `RefreshBlockList`) are returned, in order, for the main loop to
/// carry out once the poll's state is known; it logs them.
fn drain_commands(
    rx: Option<&Receiver<Command>>,
    mut hist: Option<&mut History>,
    store: &Store,
    t: i128,
) -> Result<Vec<Command>> {
    let mut rest = Vec::new();
    let Some(rx) = rx else { return Ok(rest) };
    while let Ok(cmd) = rx.try_recv() {
        let done = match (cmd, hist.as_deref_mut()) {
            (Command::Block(id), Some(h)) => {
                h.add_block(id, "", t)?;
                true
            }
            (Command::Unblock(id), Some(h)) => {
                h.remove_block(id)?;
                true
            }
            (Command::Block(_) | Command::Unblock(_), None) => false,
            (other, _) => {
                rest.push(other);
                continue;
            }
        };
        let kind = if done { "command" } else { "command_unhandled" };
        store.event(t, kind, &cmd.log_detail())?;
    }
    Ok(rest)
}

#[allow(clippy::too_many_arguments)]
/// Everything the live table shows, derived from the loop's state at
/// `t_now`. Every decision is made here (status codes, the relay column,
/// rates with the wrapped-stream override, inflation, place tags, alerts,
/// relay endpoint roles); [`render`] only formats the result.
///
/// Below the rows come, for relayed peers, the relay server and each relay
/// endpoint; then "unattributed" endpoints: addresses the game exchanges
/// packets with that no Steam session claims (matchmaking servers,
/// or peers missing from the coplay list). Players' addresses are left out.
fn snapshot(
    peers: &HashMap<SteamId, PeerView>,
    current: &[SteamId],
    traffic: &HashMap<SocketAddrV4, Traffic>,
    side: &SteamSide,
    by_endpoint: &HashMap<SocketAddrV4, SteamId>,
    left: &LeftEndpoints,
    matcher: &StunMatcher,
    ctx: &RelayCtx<'_>,
    etw_on: bool,
    tcp: Option<&TcpPaths>,
    relay_header: &'static str,
    game: &GameHook,
    owners: &SharedCopies,
    status: Vec<String>,
    t_now: i128,
) -> Snapshot {
    let shown: Vec<(SteamId, &PeerView)> = current
        .iter()
        .filter_map(|id| peers.get(id).map(|v| (*id, v)))
        .collect();
    let any_relayed = shown
        .iter()
        .any(|(_, v)| v.evidence.relayed(&ctx.detectors));
    let mut snap = Snapshot {
        phase: Phase::Running,
        relay_header,
        status,
        // Filled in by the main loop (`run`), which owns the probes.
        own: OwnConnection::default(),
        peers: shown
            .iter()
            .map(|(id, v)| peer_row(*id, v, traffic, side, matcher, ctx, tcp, t_now))
            .collect(),
        #[cfg(feature = "game")]
        game_rows: Vec::new(),
        #[cfg(feature = "game")]
        conn_rows: Vec::new(),
        #[cfg(feature = "game")]
        session_role: None,
        #[cfg(feature = "game")]
        recent: Vec::new(),
        #[cfg(feature = "game")]
        join_method: None,
        #[cfg(feature = "game")]
        searching_invasion: None,
        #[cfg(feature = "game")]
        game_block_count: None,
        #[cfg(feature = "game")]
        game_block_refresh_s: None,
        #[cfg(feature = "actions")]
        actions_on: false,
        #[cfg(feature = "actions")]
        actions: Default::default(),
        #[cfg(feature = "gui")]
        blocked_me_run: Vec::new(),
        steam_missing: false,
        alerts: alerts(&shown, ctx, game, owners, t_now),
        relays: relay_details(&shown, traffic, side, t_now),
        unattributed_relay: if etw_on && any_relayed {
            unclaimed_relays(traffic, side, by_endpoint, t_now)
        } else {
            Vec::new()
        },
        other_endpoints: if etw_on {
            other_endpoints(traffic, by_endpoint, left, ctx)
        } else {
            Vec::new()
        },
        // Filled in by the main loop (`run`), which owns their state.
        leaving: None,
        check: None,
        temp_blocks: Vec::new(),
        steam_blocks: Arc::default(),
        game_blocked: None,
        // Filled in by the main loop (`run`), set once at its start.
        history_off: None,
        started: None,
    };
    // The game's view: each row's character, a row for each player in a
    // game slot with no Steam session, and the game-wide facts (session
    // role, Recently Played With, join method, invasion search) for front
    // ends (`game` feature; nothing otherwise).
    game.annotate(&mut snap);
    // Each row's owner state (shared copies), for a front end.
    owners.annotate(&mut snap);
    snap
}

/// Who an alert is about.
fn who(id: SteamId, v: &PeerView) -> Who {
    Who {
        steam_id: id,
        name: v.persona.clone(),
    }
}

#[allow(clippy::too_many_arguments)]
/// One table row (see [`snapshot`]).
fn peer_row(
    id: SteamId,
    v: &PeerView,
    traffic: &HashMap<SocketAddrV4, Traffic>,
    side: &SteamSide,
    matcher: &StunMatcher,
    ctx: &RelayCtx<'_>,
    tcp: Option<&TcpPaths>,
    t_now: i128,
) -> PeerRow {
    let det = &ctx.detectors;
    // On Steam's TCP fallback (on unless `--no-tcp`), the row is measured from TCP:
    // jitter from the framed stream, the loss column shows outbound
    // resends, and RTT comes from Windows' TCP statistics (whole ms).
    // Otherwise UDP, as always.
    let tcp_path = if v.on_tcp {
        tcp.zip(v.state.remote).and_then(|(tp, r)| tp.path(&r))
    } else {
        None
    };
    let rtt = if tcp_path.is_some() {
        v.tcp_rtt.summary()
    } else {
        v.rtt.summary()
    };
    let state = if v.state.active && path_unseen(v.unseen_since, t_now) {
        SessionState::Unseen
    } else if v.state.active {
        SessionState::Active
    } else if v.state.connecting {
        SessionState::Connecting
    } else {
        SessionState::Ended
    };
    let stun_ep = v.stun_endpoint(matcher);
    let relayed = v.evidence.relayed(det);
    let inferred =
        !v.relay_eps.is_empty() || !v.session_relays.is_empty() || v.evidence.remote_is_relay(det);
    let relay = match (relayed, inferred) {
        (true, true) => RelayKind::Relayed,
        (true, false) => RelayKind::FlagOnly,
        _ => RelayKind::Direct,
    };
    let noreply = stun_ep
        .filter(|_| !v.shared_remote)
        .and_then(|r| session_noreply(matcher.counters(&r), v.stun_base.get(&r)));
    let (pin, pout) = peer_pps(v, traffic, side, t_now);
    let mut jit = peer_jitter(v.endpoints(), traffic, side, t_now, matcher.reply_size());
    // The player's own forwarded packets, counted per player: exact even
    // when their relay endpoint carries other players too.
    if let Some((_, wj)) = v.wrapped_in.reading(t_now)
        && (v.relay_eps.is_empty() || v.shared_remote || jit.is_none())
    {
        jit = wj.or(jit);
    }
    let (relay, loss, pps_in, pps_out, jitter_ms) = match tcp_path {
        Some(p) => (
            RelayKind::Tcp,
            Loss::TcpResend(p.retransmit_share(t_now).map(|x| 100.0 * x)),
            Some(p.rate_in.rate(t_now)),
            Some(p.rate_out.rate(t_now)),
            stream_stats(&p.jit_in, t_now).map(|j| j.jitter_ms),
        ),
        None => (relay, Loss::NoReply(noreply), pin, pout, jit),
    };
    // Two separate places: the player's (country and province/state)
    // and the Valve relay in use, if any.
    let place = v.geo.as_ref().map(|g| geo::place_label(g, false));
    let place_name = v.geo.as_ref().map(|g| geo::place_name(g, false));
    let mut tags = Vec::new();
    if let Some(k) = v.net_kind {
        tags.push(PlaceTag::Network(k));
    }
    if v.shared_exit.is_some() {
        tags.push(PlaceTag::SharedExit);
    }
    if v.inflated {
        tags.push(PlaceTag::Inflated);
    }
    if v.geo_alt.is_some() {
        tags.push(PlaceTag::Uncertain);
    }
    // A typical ping below the fiber bound means GeoIP's place can't be
    // the player's (`geo::max_distance_km`).
    let place_ruled_out = matches!((rtt, v.bound_ms), (Some(s), Some(b)) if s.median < b);
    let infl = match (rtt, v.bound_ms, &v.geo) {
        (Some(s), Some(b), Some(_)) if b > 0.5 && v.net_kind.is_none() && !place_ruled_out => {
            Some(s.median / b)
        }
        _ => None,
    };
    PeerRow {
        steam_id: id,
        name: v.persona.clone(),
        state,
        blocked: v.blocked,
        relay,
        evidence: v.evidence,
        rtt,
        jitter_ms,
        loss,
        pps_in,
        pps_out,
        place,
        place_name,
        tags,
        relay_place: v.relay_geo.as_ref().map(relay_label),
        distance_km: v.distance_km,
        bound_ms: v.bound_ms,
        infl,
        place_ruled_out,
        avatar: None,
        rtt_seq: v.rtt_seq,
        #[cfg(feature = "game")]
        character: crate::view::CharState::NotRead,
        owner: crate::view::OwnerState::Unknown,
    }
}

/// The alerts and notes below the table, in display order (see
/// [`snapshot`]).
fn alerts(
    shown: &[(SteamId, &PeerView)],
    ctx: &RelayCtx<'_>,
    game: &GameHook,
    owners: &SharedCopies,
    t_now: i128,
) -> Vec<Alert> {
    let det = &ctx.detectors;
    // Why each `G` row has no session; blocked IDs in the game (spoofed).
    let mut out = game.alerts();
    for (id, v) in shown
        .iter()
        .filter(|(_, v)| v.state.active && path_unseen(v.unseen_since, t_now))
    {
        let secs = v.unseen_since.map_or(0, |s| (t_now - s) / 1_000_000_000);
        out.push(Alert::Unseen {
            who: who(*id, v),
            secs,
        });
    }
    if shown.iter().any(|(_, v)| v.on_tcp) {
        out.push(Alert::TcpNote);
    }
    if shown.iter().any(|(_, v)| v.evidence.relayed(det)) {
        out.push(Alert::RelayNote { deciding: *det });
    }
    if shown
        .iter()
        .any(|(_, v)| v.geo.is_none() && v.relay_geo.is_some())
    {
        out.push(Alert::PlaceUnknownNote);
    }
    for (id, v) in shown.iter().filter(|(_, v)| v.shared_remote) {
        out.push(Alert::SharedRelay { who: who(*id, v) });
    }
    // Blocked players: whether the block is being enforced (`enforce.rs`).
    // The list names the reason first, then Steam's block, then a link or an
    // address block, then block-back.
    for (id, v) in shown.iter().filter(|(_, v)| v.blocked) {
        let by = match &v.hist_block {
            Some(BlockReason::Local { note }) => BlockedBy::List { note: note.clone() },
            None => match v.back_block {
                Some(attempts) if !v.steam_block => BlockedBy::BlockedMe { attempts },
                _ => BlockedBy::Steam,
            },
            Some(_) if v.steam_block => BlockedBy::Steam,
            Some(BlockReason::Group { via }) => BlockedBy::Linked {
                via: *via,
                lender: false,
            },
            Some(BlockReason::Lender { via }) => BlockedBy::Linked {
                via: *via,
                lender: true,
            },
            Some(BlockReason::Ip) => BlockedBy::Address,
        };
        out.push(Alert::Blocked {
            who: who(*id, v),
            by,
            rules: v.enforced,
            waiting: v.block_wait.waiting(),
        });
    }
    // Returning players (`history.rs`).
    for (id, v) in shown {
        if let Some(p) = &v.prior {
            out.push(Alert::MetBefore {
                who: who(*id, v),
                prior: p.clone(),
            });
        }
    }
    // Each player's ping summary, made once for the alerts below.
    let rtts: Vec<Option<Summary>> = shown.iter().map(|(_, v)| v.rtt.summary()).collect();
    // Sessions whose two directions take different paths.
    for ((id, v), &s) in shown.iter().zip(&rtts) {
        let Some(path) = v.one_sided else { continue };
        out.push(Alert::OneSided {
            who: who(*id, v),
            path,
            relay: v.relay_geo.as_ref().map(relay_label),
            ping_ms: s.map(|s| s.median),
        });
    }
    // Where GeoIP can't be trusted, the ping still caps the distance.
    for ((id, v), &s) in shown.iter().zip(&rtts) {
        let loc_bad = matches!((s, v.bound_ms), (Some(s), Some(b)) if s.median < b);
        if v.net_kind.is_none() && !loc_bad {
            continue;
        }
        // Above half the Earth's circumference the cap rules nothing out.
        // The lowest exact ping for this address, so the cap doesn't drift
        // with the sliding window (paired-by-size samples can alias low, so
        // they only stand in until exact ones arrive).
        let cap_km = v
            .min_exact_ms
            .or(s.map(|s| s.min))
            .and_then(geo::useful_distance_cap_km);
        out.push(Alert::PlaceUntrusted {
            who: who(*id, v),
            cause: v
                .net_kind
                .map_or(PlaceCause::PingRulesOut, PlaceCause::Network),
            cap_km,
        });
    }
    // Invisible players (`hooks_game::looks_invisible`, `game` feature).
    out.extend(game.peer_alerts(shown, t_now));
    // Players on a lent copy of the game (shared copies).
    out.extend(owners.alerts(shown));
    // Places the two GeoIP databases disagree on.
    let precise = false; // country and province/state only
    for (id, v) in shown {
        if let (Some(a), Some(b)) = (&v.geo, &v.geo_alt) {
            // `geo` is the place shown: the second database's when it
            // filled in for the first.
            let (a, b) = if v.geo_filled { (b, a) } else { (a, b) };
            out.push(Alert::PlacesDisagree {
                who: who(*id, v),
                first: (ctx.geo_labels.0, geo::place_label(a, precise)),
                second: (ctx.geo_labels.1, geo::place_label(b, precise)),
                filled: v.geo_filled,
            });
        }
    }
    // The two signals from ds3sm's own data (labelled, never called certain).
    for ((id, v), &s) in shown.iter().zip(&rtts) {
        if let Some(n) = v.shared_exit {
            out.push(Alert::SharedExit {
                who: who(*id, v),
                players: n,
            });
        }
        if v.inflated {
            let detail = match (s, v.bound_ms, v.distance_km) {
                (Some(s), Some(b), Some(km)) => Some(InflDetail {
                    min_ms: s.min,
                    bound_ms: b,
                    km,
                }),
                _ => None,
            };
            out.push(Alert::InflatedPing {
                who: who(*id, v),
                detail,
            });
        }
    }
    out
}

/// The relay server and every endpoint counted for each relayed peer (see
/// [`snapshot`]).
fn relay_details(
    shown: &[(SteamId, &PeerView)],
    traffic: &HashMap<SocketAddrV4, Traffic>,
    side: &SteamSide,
    t_now: i128,
) -> Vec<RelayDetail> {
    shown
        .iter()
        .filter_map(|(id, v)| {
            let relay_ip = v.relay_ip?;
            let place = v.relay_geo.as_ref().map(|r| RelayPlace {
                site: r.site.map(|p| RelaySite {
                    code: p.code,
                    desc: p.desc,
                    valve_hosted: p.valve_hosted,
                }),
                geoip: r.geo.as_ref().map(|g| RelayGeoIp {
                    country: g.country.clone(),
                    city: g.city.clone(),
                }),
                distance_km: r.distance_km,
                bound_ms: r.bound_ms,
            });
            // Every relay endpoint, on any host or site (the two allocations
            // of a relayed session can sit on different relay hosts), the
            // session's own relay endpoints included (`own_relays`).
            let mut eps: Vec<SocketAddrV4> = v
                .endpoints()
                .filter(|e| v.is_relay_endpoint(e))
                .chain(v.own_relays.iter().copied())
                .collect();
            eps.sort();
            let endpoints = eps
                .into_iter()
                .map(|e| {
                    let (pps_in, pps_out) = ep_rates(&e, traffic, side, t_now);
                    let (mut bi, mut bo, mut ni, mut no) = (0u64, 0u64, 0u64, 0u64);
                    for tr in [traffic.get(&e), side.traffic.get(&e)]
                        .into_iter()
                        .flatten()
                    {
                        bi += tr.bytes_in;
                        bo += tr.bytes_out;
                        ni += tr.pkts_in;
                        no += tr.pkts_out;
                    }
                    let role = Role::of(stun_like(&e, traffic, side));
                    RelayEndpoint {
                        endpoint: e,
                        role,
                        steam_remote: Some(e) == v.state.remote,
                        site: valve::site(*e.ip()).map(|p| p.code),
                        pps_in,
                        pps_out,
                        bytes_in: bi,
                        bytes_out: bo,
                        payload: relay::payload_estimate(role, bi, ni, bo, no),
                    }
                })
                .collect();
            Some(RelayDetail {
                who: who(*id, v),
                relay_ip,
                place,
                evidence: v.evidence,
                link: v.player_link.map(|l| l.source),
                endpoints,
            })
        })
        .collect()
}

/// Game-rate steam.exe endpoints that no peer claims (e.g. with several
/// relayed peers, whose relay traffic can't be split), busiest first.
fn unclaimed_relays(
    traffic: &HashMap<SocketAddrV4, Traffic>,
    side: &SteamSide,
    by_endpoint: &HashMap<SocketAddrV4, SteamId>,
    t_now: i128,
) -> Vec<UnclaimedRelay> {
    let mut rows: Vec<(SocketAddrV4, f64, f64)> = side
        .traffic
        .keys()
        .filter(|ep| !by_endpoint.contains_key(ep) && ep.port() != relay::STUN_SERVER_PORT)
        .filter_map(|&ep| {
            let (pin, pout) = ep_rates(&ep, traffic, side, t_now);
            (pin + pout >= relay::MIN_RELAY_PPS).then_some((ep, pin, pout))
        })
        .collect();
    rows.sort_by(|a, b| (b.1 + b.2).total_cmp(&(a.1 + a.2)));
    rows.into_iter()
        .take(5)
        .map(|(ep, pps_in, pps_out)| UnclaimedRelay {
            endpoint: visible_ep(ep, valve::is_relay_address(*ep.ip())),
            pps_in,
            pps_out,
            rtt: side.rtt.get(&ep).and_then(|r| r.summary()),
        })
        .collect()
}

/// Endpoints the game talks to that no Steam session claims or claimed
/// (matchmaking servers, peers missing from the coplay list), busiest
/// first, with the network that owns each address when the ASN database is
/// loaded. A player who left keeps its endpoints (`left`): they are not
/// listed here.
fn other_endpoints(
    traffic: &HashMap<SocketAddrV4, Traffic>,
    by_endpoint: &HashMap<SocketAddrV4, SteamId>,
    left: &LeftEndpoints,
    ctx: &RelayCtx<'_>,
) -> Vec<OtherEndpoint> {
    let mut other: Vec<(&SocketAddrV4, &Traffic)> = traffic
        .iter()
        .filter(|(ep, _)| endpoint_owner(ep, by_endpoint, left).is_none())
        .collect();
    // The six busiest, without sorting every endpoint met this run (the
    // ties broken by address, so the order holds from frame to frame).
    const SHOWN: usize = 6;
    let busiest =
        |(ep, t): &(&SocketAddrV4, &Traffic)| (std::cmp::Reverse(t.pkts_in + t.pkts_out), **ep);
    if other.len() > SHOWN {
        other.select_nth_unstable_by_key(SHOWN - 1, busiest);
        other.truncate(SHOWN);
    }
    other.sort_by_key(busiest);
    other
        .into_iter()
        .map(|(ep, t)| OtherEndpoint {
            endpoint: visible_ep(*ep, valve::is_relay_address(*ep.ip())),
            pkts_in: t.pkts_in,
            pkts_out: t.pkts_out,
            max_gap_ms: t.max_gap_in_ns as f64 / 1e6,
            owner: ctx.asn.and_then(|db| db.lookup(IpAddr::V4(*ep.ip()))),
        })
        .collect()
}

/// Width of the table's `char` column (character name, level, team).
#[cfg(feature = "game")]
const CHAR_W: usize = 24;

/// The `char` column's text for a row.
#[cfg(feature = "game")]
fn char_text(c: &crate::view::CharState) -> String {
    use crate::view::CharState;
    match c {
        CharState::NotRead => "-".into(),
        CharState::Unmatched { was_in_world } => {
            crate::gameview::unmatched_label(*was_in_world).into()
        }
        CharState::InWorld(p) => crate::gameview::char_label(p),
        CharState::Altered(p) => crate::gameview::altered_label(p),
        CharState::Paired(p) => crate::gameview::paired_label(p),
    }
}

/// Format a snapshot as the terminal shows it.
///
/// The whole screen is built into one `String` and printed at once, which
/// avoids flicker. `\x1b[2J\x1b[H` is the ANSI escape sequence for "clear
/// screen, move cursor to top-left". Nothing is decided here: every value
/// comes from [`snapshot`].
fn render(s: &Snapshot) -> String {
    match s.phase {
        Phase::WaitingForGame if s.steam_missing => {
            return format!("waiting for {} ... (Steam is not running)\n", win::DS3_EXE);
        }
        Phase::WaitingForGame => return format!("waiting for {} ...\n", win::DS3_EXE),
        Phase::GameExited => return format!("{} exited; stopping.\n", win::DS3_EXE),
        Phase::Running => {}
    }
    let mut out = String::new();
    out.push_str("\x1b[2J\x1b[H");
    out.push_str(&format!(
        "DS3SessionManager - passive monitor (Ctrl+C to stop); relay header reading: {}\n",
        s.relay_header
    ));
    // A row matched to a slot that reports another ID, or paired with a
    // slot by timing, adds its mark's line.
    #[cfg(feature = "game")]
    let char_legend = {
        let any = |f: fn(&crate::view::CharState) -> bool| s.peers.iter().any(|p| f(&p.character));
        format!(
            "char = the player's character from the game (name, soul level, team); st G = in the game with no Steam session; st L = leaving the world; st N = in the game's connection list, no Steam session yet\n{}{}",
            if any(|c| matches!(c, crate::view::CharState::Altered(_))) {
                crate::gameview::ALTERED_LEGEND
            } else {
                ""
            },
            if any(|c| matches!(c, crate::view::CharState::Paired(_))) {
                crate::gameview::PAIRED_LEGEND
            } else {
                ""
            }
        )
    };
    #[cfg(not(feature = "game"))]
    let char_legend = "";
    out.push_str(&format!(
        "RTT/jit/pps/nrep = {} (ETW); player/relay_loc/km/bound/infl = {} (GeoIP); '-' = {}\n\
         sd/ipdv = RTT variation; jit = RFC 3550 jitter of the player's 12 Hz inbound stream (ms)\n\
         player = the player's own rough location; relay_loc = the Valve relay in use; km/bound/infl are to the player\n\
         {char_legend}\n",
        Provenance::Measured.as_str(),
        Provenance::Estimated.as_str(),
        Provenance::Unknown.as_str(),
    ));
    for line in &s.status {
        out.push_str(line);
        out.push('\n');
    }
    if !s.status.is_empty() {
        out.push('\n');
    }
    // No address column; the player column fits country and province/state.
    let (remote_head, loc_w) = ("", 22);
    // The `char` column (`game` feature; empty otherwise), with its separator.
    #[cfg(feature = "game")]
    let char_head = format!("{:<CHAR_W$} ", "char");
    #[cfg(not(feature = "game"))]
    let char_head = "";
    out.push_str(&format!(
        "{:<17} {:<16} {char_head}{:<3} {:<5} {:<4} {remote_head}{:>6} {:>6} {:>6} {:>6} {:>6} {:>5} {:>5} {:>7} {:>7} {:<loc_w$} {:<14} {:>6} {:>6} {:>5}\n",
        "steam_id", "name", "st", "relay", "via", "last", "med", "p95", "sd", "ipdv",
        "jit", "nrep%", "pps_in", "pps_out", "player", "relay_loc", "km", "bound", "infl"
    ));
    for p in &s.peers {
        let st = match p.state {
            SessionState::Unseen => "A!",
            SessionState::Active => "A",
            SessionState::Connecting => "C",
            SessionState::Ended => "-",
        };
        // `B`: this account has blocked the player.
        let st = format!("{st}{}", if p.blocked { "B" } else { "" });
        let relay_col = match p.relay {
            RelayKind::Relayed => "yes*",
            RelayKind::FlagOnly => "yes",
            RelayKind::Direct => "no",
            RelayKind::Tcp => "tcp",
        };
        let loss_col = match p.loss {
            Loss::NoReply(x) => opt(x, 0),
            Loss::TcpResend(x) => x.map_or("-".into(), |x| format!("{x:.0}r")),
        };
        let mut player = p.place.clone().unwrap_or_else(|| "-".into());
        for tag in &p.tags {
            match tag {
                PlaceTag::Network(k) => player = format!("{player} {}", k.label()),
                PlaceTag::SharedExit => player.push_str(" shared"),
                PlaceTag::Inflated => player.push_str(" infl+"),
                PlaceTag::Uncertain => player.push_str(" geo?"),
            }
        }
        let infl_col = if p.place_ruled_out {
            "loc?".into()
        } else {
            opt(p.infl, 1)
        };
        let name: String = p
            .name
            .clone()
            .unwrap_or_else(|| "?".into())
            .chars()
            .take(16)
            .collect();
        let remote = "";
        // The game's view of the player (`game` feature; empty otherwise).
        #[cfg(feature = "game")]
        let char_col = format!("{:<CHAR_W$} ", trunc(&char_text(&p.character), CHAR_W));
        #[cfg(not(feature = "game"))]
        let char_col = "";
        let r = p.rtt;
        out.push_str(&format!(
            "{:<17} {:<16} {char_col}{:<3} {:<5} {:<4} {remote}{:>6} {:>6} {:>6} {:>6} {:>6} {:>5} {:>5} {:>7} {:>7} {:<loc_w$} {:<14} {:>6} {:>6} {:>5}\n",
            p.steam_id.to_string(),
            name,
            st,
            relay_col,
            p.evidence.letters(),
            opt(r.map(|s| s.last), 1),
            opt(r.map(|s| s.median), 1),
            opt(r.map(|s| s.p95), 1),
            opt(r.map(|s| s.stddev), 1),
            opt(r.map(|s| s.ipdv), 1),
            opt(p.jitter_ms, 1),
            loss_col,
            opt(p.pps_in, 0),
            opt(p.pps_out, 0),
            trunc(&player, loc_w),
            trunc(p.relay_place.as_deref().unwrap_or("-"), 14),
            opt(p.distance_km, 0),
            opt(p.bound_ms, 1),
            infl_col,
        ));
    }
    // Players in a game slot with no Steam session (st `G`; a slot paired
    // with a session by timing shows on that session's row instead) or
    // leaving the world (st `L`): a row each, so there is one row per player
    // either way (`game` feature).
    #[cfg(feature = "game")]
    for g in &s.game_rows {
        let d = &g.player.data;
        let sid = d
            .steam_id
            .map_or_else(|| format!("?{}", d.steam_id_text), |s| s.to_string());
        let (label, st) = if g.leaving {
            (format!("Leaving world... {}", d.name), "L")
        } else {
            (crate::gameview::char_label(&g.player), "G")
        };
        out.push_str(&format!(
            "{:<17} {:<16} {:<CHAR_W$} {:<3}\n",
            trunc(&sid, 17),
            "-",
            trunc(&label, CHAR_W),
            st
        ));
    }
    // Players in the game's connection list with no Steam session yet (st
    // `N`): the session's own row replaces it once Steam reports one.
    #[cfg(feature = "game")]
    for w in &s.conn_rows {
        let name: String = w
            .name
            .clone()
            .unwrap_or_else(|| "-".into())
            .chars()
            .take(16)
            .collect();
        let remote = "";
        out.push_str(&format!(
            "{:<17} {:<16} {:<CHAR_W$} {:<3} {:<5} {:<4} {remote}{:>6} {:>6} {:>6} {:>6} {:>6} {:>5} {:>5} {:>7} {:>7} {:<loc_w$} {:<14} {:>6} {:>6} {:>5}\n",
            w.steam_id.to_string(),
            name,
            crate::gameview::unmatched_label(false),
            "N",
            "-",
            "-",
            "-",
            "-",
            "-",
            "-",
            "-",
            "-",
            "-",
            "-",
            "-",
            "-",
            "-",
            "-",
            "-",
            "-",
        ));
    }
    #[cfg(feature = "game")]
    let no_rows = s.peers.is_empty() && s.game_rows.is_empty() && s.conn_rows.is_empty();
    #[cfg(not(feature = "game"))]
    let no_rows = s.peers.is_empty();
    if no_rows {
        out.push_str("(no active P2P sessions)\n");
    }
    for a in &s.alerts {
        out.push_str(&alert_text(a));
    }
    for d in &s.relays {
        relay_text(d, &mut out);
    }
    if !s.unattributed_relay.is_empty() {
        out.push_str("\nUnattributed relay-like endpoints (steam.exe, game-rate traffic):\n");
    }
    for e in &s.unattributed_relay {
        out.push_str(&format!(
            "  {:<21} pps in {:>4.0} out {:>4.0}  RTT med {:>6} p95 {:>6}\n",
            shown_text(e.endpoint),
            e.pps_in,
            e.pps_out,
            opt(e.rtt.map(|s| s.median), 1),
            opt(e.rtt.map(|s| s.p95), 1),
        ));
    }
    if !s.other_endpoints.is_empty() {
        out.push_str("\nOther UDP endpoints of the game (unattributed):\n");
    }
    for e in &s.other_endpoints {
        let owner = e
            .owner
            .as_ref()
            .map(|(n, org)| format!("  AS{n} {}", org.as_deref().unwrap_or_default()))
            .unwrap_or_default();
        out.push_str(&format!(
            "  {:<21} in {:>7} pkts  out {:>7} pkts  max_gap {:>6.0} ms{owner}\n",
            shown_text(e.endpoint),
            e.pkts_in,
            e.pkts_out,
            e.max_gap_ms
        ));
    }
    out
}

/// An endpoint as shown: the address, or `(hidden)` where it was left out.
fn shown_text(ep: Option<SocketAddrV4>) -> String {
    ep.map_or_else(|| "(hidden)".into(), |e| e.to_string())
}

/// One alert or note, as a line.
fn alert_text(a: &Alert) -> String {
    let name = |w: &Who| w.name.clone().unwrap_or_else(|| "?".into());
    match a {
        Alert::Unseen { who, secs } => format!(
            "A! {}: Steam says the session is active, but no UDP has arrived from them for {secs} s. \
             The traffic has probably moved somewhere ds3sm can't see (Steam's TCP fallback is followed \
             unless --no-tcp is set); RTT, jit and nrep% are stale.\n",
            name(who)
        ),
        Alert::TcpNote => "tcp = Steam moved this connection to its TCP fallback (direct, not a relay): RTT is the lowest of \
             Windows' own TCP measurements over 10 s (whole ms); jit includes TCP's resend delay; nrep% shows outbound resends (r)\n"
            .into(),
        Alert::RelayNote { deciding } => format!(
            "via: relay evidence (F Steam flag, P traffic pattern, A ASN, L Valve list; deciding: {deciding})\n\
             yes* = relayed, relay endpoints inferred by ds3sm; yes = Steam's flag only, relay not found\n"
        ),
        Alert::PlaceUnknownNote => {
            "player '-' on a relayed row: the player's location isn't known yet\n".into()
        }
        Alert::SharedRelay { who } => format!(
            "shared relay: {} uses the same relay endpoint as another player; their checks can't be told apart by \
             size and timing there, so only exact (relay header reading) ping samples count, and nrep% is held back\n",
            name(who)
        ),
        Alert::Blocked {
            who,
            by,
            rules,
            waiting,
        } => {
            let why = match by {
                BlockedBy::List { note } if note.is_empty() => "on your ds3sm block list".to_string(),
                BlockedBy::List { note } => format!("on your ds3sm block list ({note})"),
                BlockedBy::Steam => "you blocked this player on Steam".to_string(),
                BlockedBy::Linked { via, lender: false } => {
                    format!("linked to {via} on your ds3sm block list (one person)")
                }
                BlockedBy::Linked { via, lender: true } => {
                    format!("linked through a shared lender to {via} on your ds3sm block list")
                }
                BlockedBy::Address => "plays from an address you blocked".to_string(),
                BlockedBy::BlockedMe { attempts } => format!(
                    "probably blocked you ({attempts} short failed sessions), so blocked back for this run"
                ),
            };
            if *waiting {
                format!(
                    "BLOCKED {}: {why}; blocked while connected, so it applies once this session with them has ended\n",
                    name(who)
                )
            } else if *rules > 0 {
                format!(
                    "BLOCKED {}: {why}; enforcing with {rules} firewall rule(s) on every known path\n",
                    name(who)
                )
            } else {
                format!(
                    "BLOCKED {}: {why}; no path to block yet (or enforcement off)\n",
                    name(who)
                )
            }
        }
        Alert::MetBefore { who, prior } => format!(
            "{}\n",
            history::prior_line(&name(who), prior, who.name.as_deref())
        ),
        Alert::OneSided {
            who,
            path,
            relay,
            ping_ms,
        } => {
            let relay = relay
                .as_ref()
                .map_or_else(|| "a relay".into(), |r| format!("relay {r}"));
            let ping = ping_ms.map_or_else(|| "?".into(), |p| format!("{p:.0} ms"));
            let text = match path {
                OneSided::TheirsDirect => format!(
                    "their packets come straight to you, yours go through {relay}. Your ping ({ping}) \
                     times the relayed loop; their own ping times the direct one, which can't be timed \
                     from here"
                ),
                OneSided::YoursDirect => format!(
                    "your packets go straight to them, theirs come through {relay}. Your ping ({ping}) \
                     times the direct loop; their own ping times the relayed one"
                ),
            };
            format!(
                "ONE-SIDED {}: {text}. Whoever's packets take the faster path is seen sooner.\n",
                name(who)
            )
        }
        Alert::PlaceUntrusted { who, cause, cap_km } => {
            let what = match cause {
                PlaceCause::Network(NetKind::Vpn) => "on a listed VPN network",
                PlaceCause::Network(NetKind::Datacenter) => {
                    "in a datacenter (a VPN, cloud server or gaming accelerator)"
                }
                PlaceCause::Network(NetKind::Satellite) => {
                    "a satellite ISP's (located at its ground station)"
                }
                PlaceCause::PingRulesOut => "a place the ping rules out",
            };
            let cap = cap_km.map_or_else(String::new, |km| {
                format!("; from the ping, the player is within {km:.0} km")
            });
            format!(
                "{}: the address is {what}, so the player's own location is unknown and infl is left out{cap}\n",
                name(who)
            )
        }
        Alert::PlacesDisagree {
            who,
            first,
            second,
            filled: true,
        } => format!(
            "{}: location uncertain, {} knows only the country ({}); the place is {}'s: {}\n",
            name(who),
            first.0,
            first.1,
            second.0,
            second.1
        ),
        Alert::PlacesDisagree {
            who, first, second, ..
        } => format!(
            "{}: location uncertain, the databases disagree: {} says {}, {} says {}\n",
            name(who),
            first.0,
            first.1,
            second.0,
            second.1
        ),
        Alert::SharedExit { who, players } => format!(
            "{}: shared exit, this address has carried {players} different players (this run or earlier): \
             likely a VPN, or a mobile carrier's or household's shared address\n",
            name(who)
        ),
        Alert::InflatedPing { who, detail } => {
            let detail = detail.map_or_else(String::new, |d| {
                format!(
                    " (lowest ping {:.0} ms against {:.1} ms for {:.0} km)",
                    d.min_ms, d.bound_ms, d.km
                )
            });
            format!(
                "{}: inflated ping{detail}: likely a VPN exit far from the player, or a long detour\n",
                name(who)
            )
        }
        Alert::ProbablyBlockedYou {
            who,
            attempts,
            blocked_back,
        } => {
            let then = if *blocked_back {
                "blocked back by firewall for the rest of this run (not a Steam block; \
                 the game may keep retrying until you block them on Steam: \
                 `ds3sm-cli block temp <name>` opens their profile and reminds you to unblock later)"
            } else {
                "the game may keep retrying until you block them on Steam: \
                 `ds3sm-cli block temp <name>` opens their profile and reminds you to unblock later"
            };
            format!(
                "PROBABLY BLOCKED YOU {}: {attempts} sessions in a row ended within seconds with no game data \
                 (likely a block on their side, possibly a bad connection); {then}\n",
                name(who)
            )
        }
        #[cfg(feature = "game")]
        Alert::GameOnly {
            name, unreadable, ..
        } => {
            let why = if *unreadable {
                "its Steam ID in the game doesn't read as a valid ID"
            } else {
                "Steam has no session with the ID the game holds (still connecting, or a spoofed or hidden identity)"
            };
            format!("G {name}: in the game, but {why}\n")
        }
        #[cfg(feature = "game")]
        Alert::BlockedIdInGame { name, slot } => format!(
            "BLOCKED ID IN GAME {name}: slot {slot} carries a Steam ID you blocked, but Steam has no session with it \
             (asked directly: a spoofed or hidden identity); alert only, no firewall rules\n"
        ),
        #[cfg(feature = "game")]
        Alert::IdMismatch { who, reported } => {
            let other = reported.map_or_else(String::new, |r| format!(" ({r})"));
            format!(
                "ID MISMATCH {}: the game reports another Steam ID{other} for this player (possibly \
                 spoofed); the game's connection list names this account\n",
                name(who)
            )
        }
        #[cfg(feature = "game")]
        Alert::Invisible { who, secs } => {
            let mut s = format!(
                "!! {} may be INVISIBLE to you: almost no game data from them for {secs}+ s while connected, and never loaded by \
                 your game.",
                name(who)
            );
            s.push('\n');
            s
        }
        Alert::SharedCopy {
            who,
            lender,
            remembered,
        } => format!(
            "{}: playing a copy shared by {}{}\n",
            name(who),
            lender
                .name
                .clone()
                .unwrap_or_else(|| lender.steam_id.to_string()),
            if *remembered { " (remembered)" } else { "" }
        ),
    }
}

/// Whether the player's location is known, for the relay details.
fn player_line(d: &RelayDetail) -> String {
    if d.link.is_some() {
        "known".into()
    } else {
        "not known yet".into()
    }
}

/// One relayed player's relay details, appended to `out`.
fn relay_text(d: &RelayDetail, out: &mut String) {
    let name = d.who.name.clone().unwrap_or_else(|| "?".into());
    // The relay address passes the table's rule too ([`visible_ep`]): the
    // relay detectors can fire on an address that is a player's.
    let relay = visible_ep(
        SocketAddrV4::new(d.relay_ip, 0),
        valve::is_relay_address(d.relay_ip),
    );
    let place = match &d.place {
        Some(r) => {
            let site = r
                .site
                .map(|p| {
                    let host = if p.valve_hosted {
                        ""
                    } else {
                        ", partner-hosted"
                    };
                    format!("site {} {}{host}", p.code, p.desc)
                })
                .unwrap_or_else(|| "site unknown".into());
            let g = r
                .geoip
                .as_ref()
                .map(|g| {
                    format!(
                        "GeoIP {} {}",
                        g.country.as_deref().unwrap_or("?"),
                        g.city.as_deref().filter(|_| relay.is_some()).unwrap_or("")
                    )
                })
                .unwrap_or_default();
            let km = match (r.distance_km, r.bound_ms) {
                (Some(km), Some(b)) => format!("; {km:.0} km away, bound {b:.1} ms"),
                _ => String::new(),
            };
            format!("{site}; {g}{km}")
        }
        None => "location unknown".into(),
    };
    out.push_str(&format!(
        "\nRelay for {name}: {} ({place}); evidence {}\n",
        relay.map_or_else(|| "(hidden)".into(), |e| e.ip().to_string()),
        d.evidence.log_detail()
    ));
    out.push_str(&format!("  player location: {}\n", player_line(d)));
    out.push_str(&format!(
        "  {:<21} {:<8} {:<5} {:>6} {:>6} {:>9} {:>9} {:>11} {:>11}\n",
        "endpoint", "role", "site", "pps_in", "out", "KB_in", "KB_out", "payload_in", "payload_out"
    ));
    let kb = |b: u64| format!("{:.1}", b as f64 / 1024.0);
    for e in &d.endpoints {
        let tag = if e.steam_remote {
            format!("{}(S)", if e.role == Role::Stun { "stun" } else { "wrap" })
        } else if e.role == Role::Stun {
            "stun".into()
        } else {
            "wrapped".into()
        };
        out.push_str(&format!(
            "  {:<21} {:<8} {:<5} {:>6.0} {:>6.0} {:>9} {:>9} {:>11} {:>11}\n",
            show_ep(e.endpoint, valve::is_relay_address(*e.endpoint.ip())),
            tag,
            e.site.unwrap_or("-"),
            e.pps_in,
            e.pps_out,
            kb(e.bytes_in),
            kb(e.bytes_out),
            e.payload.map(|p| kb(p.0)).unwrap_or_else(|| "-".into()),
            e.payload.map(|p| kb(p.1)).unwrap_or_else(|| "-".into()),
        ));
    }
    out.push_str(
        "  (S) = Steam's reported remote; payload = KB minus relay headers (44 B in, 64 B out per packet; estimated)\n",
    );
}

// ---------------------------------------------------------------------------
// Unit tests: the Ctrl+C guard, which packets count towards a peer, the
// relay step and packet rates.
// ---------------------------------------------------------------------------
#[cfg(test)]
mod guard_tests {
    use super::*;

    #[test]
    fn ctrl_c_needs_a_second_press_within_3_s() {
        assert!(!ctrlc_confirms(0, 10_000));
        assert!(ctrlc_confirms(10_000, 12_000));
        assert!(!ctrlc_confirms(10_000, 14_000));
    }

    /// The "press it again" line shows for 3 s after a first press; a clock
    /// set back since then hides it instead of overflowing.
    #[test]
    fn the_ctrl_c_reminder_survives_a_clock_set_back() {
        assert!(!ctrlc_pending(0, 10_000));
        assert!(ctrlc_pending(10_000, 11_000));
        assert!(!ctrlc_pending(10_000, 13_000));
        assert!(ctrlc_pending(10_000, 9_000));
    }

    /// 10 ms passes only while a TCP fallback connection is read; else at
    /// most 100 ms, and never past the next poll.
    #[test]
    fn the_loop_sleeps_long_unless_tcp_is_read() {
        let ms = Duration::from_millis;
        assert_eq!(loop_sleep(true, ms(400)), ms(10));
        assert_eq!(loop_sleep(false, ms(400)), ms(100));
        assert_eq!(loop_sleep(false, ms(30)), ms(30));
        assert_eq!(loop_sleep(true, ms(3)), ms(3));
    }

    /// The leave's clock follows elapsed time from the wall time at start.
    #[test]
    fn the_leave_clock_starts_at_wall_time_and_never_steps_back() {
        let c = MonoClock::new();
        let a = c.ns();
        let b = c.ns();
        assert!(b >= a);
        assert!((a - now_ns()).abs() < 5_000_000_000);
    }

    /// The Ctrl+C handler acts on the run that installed it last: a second
    /// run in the same process gets its own flags.
    #[test]
    fn ctrl_c_acts_on_the_current_run() {
        let (stop1, armed1) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU64::new(0)),
        );
        // (The handler itself isn't installed here: the test run keeps its
        // own Ctrl+C.)
        set_ctrlc_run(Arc::clone(&stop1), Arc::clone(&armed1));
        on_ctrlc();
        on_ctrlc();
        assert!(stop1.load(Ordering::SeqCst));
        let (stop2, armed2) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU64::new(0)),
        );
        set_ctrlc_run(Arc::clone(&stop2), Arc::clone(&armed2));
        on_ctrlc();
        assert!(!stop2.load(Ordering::SeqCst));
        assert!(armed2.load(Ordering::SeqCst) > 0);
        on_ctrlc();
        assert!(stop2.load(Ordering::SeqCst));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn a_stall_of_the_main_loop_is_logged_as_a_poll_gap_a_bounded_number_of_times() {
        let mut g = PollGaps::default();
        let half = Duration::from_millis(500);
        let t0 = Instant::now();
        // The first poll has nothing before it; normal polls and a late
        // one within POLL_GAP are no gap.
        assert_eq!(g.poll(t0, half), None);
        assert_eq!(g.poll(t0 + half, half), None);
        assert_eq!(g.poll(t0 + half + POLL_GAP, half), None);
        // A stall of 543 s: one line with its length.
        let after = t0 + half + POLL_GAP + Duration::from_secs(543);
        assert_eq!(g.poll(after, half).as_deref(), Some("543.0"));
        // A long interval raises the bar to four intervals.
        let mut g = PollGaps::default();
        let slow = Duration::from_secs(1);
        assert_eq!(g.poll(t0, slow), None);
        assert_eq!(g.poll(t0 + slow * 4, slow), None);
        assert!(g.poll(t0 + slow * 9, slow).is_some());
        // Bounded: up to the cap, then one note, then nothing.
        let mut g = PollGaps::default();
        let mut at = t0;
        let mut lines = Vec::new();
        g.poll(at, half);
        for _ in 0..POLL_GAPS_PER_RUN + 5 {
            at += Duration::from_secs(3);
            lines.extend(g.poll(at, half));
        }
        assert_eq!(lines.len(), POLL_GAPS_PER_RUN + 1);
        assert_eq!(lines.last().map(String::as_str), Some("capped"));
    }

    /// The relay lines print only Valve's relay addresses: a "relay" that
    /// is a player's address (the detectors fired on a direct player) is
    /// hidden, its endpoints too, and so is its city.
    #[test]
    fn relay_lines_hide_an_address_that_is_not_valves() {
        let endpoint = |e: SocketAddrV4| crate::view::RelayEndpoint {
            endpoint: e,
            role: Role::Stun,
            steam_remote: true,
            site: None,
            pps_in: 2.0,
            pps_out: 2.0,
            bytes_in: 0,
            bytes_out: 0,
            payload: None,
        };
        let detail = |e: SocketAddrV4| RelayDetail {
            who: Who {
                steam_id: SteamId(76561198000000001),
                name: Some("Solaire".into()),
            },
            relay_ip: *e.ip(),
            place: Some(crate::view::RelayPlace {
                site: None,
                geoip: Some(crate::view::RelayGeoIp {
                    country: Some("FR".into()),
                    city: Some("Paris".into()),
                }),
                distance_km: None,
                bound_ms: None,
            }),
            evidence: Default::default(),
            link: None,
            endpoints: vec![endpoint(e)],
        };
        let player = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 20), 51609);
        let mut out = String::new();
        relay_text(&detail(player), &mut out);
        assert!(!out.contains("198.51.100.20"), "{out}");
        assert!(!out.contains("Paris"), "{out}");
        assert!(out.contains("Relay for Solaire: (hidden)"), "{out}");
        assert!(out.contains("player location: not known yet"), "{out}");
        let valve = SocketAddrV4::new(Ipv4Addr::new(155, 133, 230, 34), 27031);
        let mut out = String::new();
        relay_text(&detail(valve), &mut out);
        assert!(out.contains("Relay for Solaire: 155.133.230.34 "), "{out}");
        assert!(out.contains("155.133.230.34:27031"), "{out}");
    }

    /// A new home moves the distances only: the place found, the address
    /// it was found for and the lowest exact ping all stay.
    #[test]
    fn a_new_home_recomputes_distances_without_locating_again() {
        let paris = LatLon {
            lat: 48.8566,
            lon: 2.3522,
        };
        let state = P2PState {
            active: true,
            connecting: false,
            error: 0,
            using_relay: false,
            bytes_queued: 0,
            packets_queued: 0,
            remote: None,
        };
        let mut v = PeerView::new(state, 20);
        let id = SteamId(76561198000000001);
        v.geo = Some(GeoInfo {
            country: Some("FR".into()),
            city: None,
            region: None,
            country_name: None,
            region_name: None,
            location: Some(paris),
            accuracy_km: Some(20),
        });
        v.geo_ip = Some(Ipv4Addr::new(198, 51, 100, 20));
        v.min_exact_ms = Some(4.0);
        let dir = std::env::temp_dir().join(format!("ds3sm-rehome-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let st = Store::open(&dir.join("run.sqlite")).unwrap();
        rehome(&mut v, id, Some(paris), &st).unwrap();
        assert!(v.distance_km.is_some_and(|d| d < 1.0));
        let far = LatLon {
            lat: 51.5074,
            lon: -0.1278,
        };
        rehome(&mut v, id, Some(far), &st).unwrap();
        let d = v.distance_km.unwrap();
        assert!((300.0..400.0).contains(&d), "{d}");
        assert_eq!(v.bound_ms, Some(geo::fiber_rtt_lower_bound_ms(d)));
        assert_eq!(v.geo_ip, Some(Ipv4Addr::new(198, 51, 100, 20)));
        assert_eq!(v.min_exact_ms, Some(4.0));
        let stored: f64 = st
            .conn_for_tests()
            .query_row(
                "SELECT distance_km FROM geo WHERE subject = 'peer'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stored, d);
        drop(st);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A direct sighting starts when the endpoint's current use did: a
    /// player back on the same endpoint after an idle spell is sighted again.
    #[test]
    fn a_player_back_on_the_same_endpoint_is_a_fresh_stream_again() {
        const S: i128 = 1_000_000_000;
        let mut tr = Traffic::default();
        assert_eq!(fresh_stream_start(&tr, 0), None);
        tr.first_in_ns = 100 * S;
        tr.active_since_ns = 100 * S;
        assert_eq!(fresh_stream_start(&tr, 110 * S), Some(100 * S));
        assert_eq!(fresh_stream_start(&tr, 116 * S), None, "no longer fresh");
        // Idle, then back two minutes later: a new use of the endpoint.
        tr.active_since_ns = 240 * S;
        assert_eq!(fresh_stream_start(&tr, 245 * S), Some(240 * S));
        // Only sends so far: nothing received, no stream.
        let sent_only = Traffic {
            active_since_ns: 240 * S,
            ..Traffic::default()
        };
        assert_eq!(fresh_stream_start(&sent_only, 245 * S), None);
    }

    /// Only a send needs steam.exe's PID: a retransmit by TCP's own timer
    /// runs in the kernel and is kept like a receive (`etw.rs` matched it
    /// by steam.exe's local port). Every event needs a peer's endpoint.
    #[test]
    fn tcp_retransmits_without_steams_pid_count_for_a_peer() {
        let peer = SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 15), 49202);
        let other = SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 16), 443);
        let by_endpoint = HashMap::from([(peer, SteamId(76561198000000001))]);
        let seg = |kind, pid, remote| etw::TcpSegment {
            t_ns: 0,
            pid,
            kind,
            remote,
            size: 87,
            send_times: None,
        };
        let (steam, kernel) = (4242, 4);
        use etw::TcpKind::*;
        for kind in [Send, Recv, Retransmit, Copy] {
            assert!(tcp_seg_counts(&seg(kind, steam, peer), steam, &by_endpoint));
            assert!(!tcp_seg_counts(
                &seg(kind, steam, other),
                steam,
                &by_endpoint
            ));
        }
        for kind in [Recv, Retransmit, Copy] {
            assert!(tcp_seg_counts(
                &seg(kind, kernel, peer),
                steam,
                &by_endpoint
            ));
        }
        assert!(!tcp_seg_counts(
            &seg(Send, kernel, peer),
            steam,
            &by_endpoint
        ));
    }

    /// Seen in a run: a direct sighting is ~30 pps inbound while this PC sends only
    /// Steam's ~2 checks a second back; a two-way session, a LAN
    /// address, a relay or a web server on 443 is not such a stream.
    #[test]
    fn direct_stream_is_one_way_game_rate_from_a_public_player_port() {
        let player = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 20), 53559);
        assert!(direct_stream(&player, 31.0, 2.1, false));
        assert!(
            !direct_stream(&player, 31.0, 30.0, false),
            "two-way: a direct peer"
        );
        assert!(!direct_stream(&player, 3.0, 0.0, false), "below game rate");
        assert!(!direct_stream(&player, 31.0, 2.1, true), "a relay address");
        let lan = SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 14), 53559);
        assert!(!direct_stream(&lan, 31.0, 0.0, false));
        let web = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 20), 443);
        assert!(!direct_stream(&web, 31.0, 0.0, false));
    }

    #[test]
    fn player_stream_counted_only_on_an_exact_link() {
        use playerip::{Link, Source};
        let ep = SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 9), 61020);
        let (me, other) = (SteamId(1), SteamId(2));
        let link = |source| {
            Some(Link {
                ip: *ep.ip(),
                source,
            })
        };
        // E6: a credential-linked VPN exit carries the whole inbound stream.
        assert_eq!(
            counted_player_ep(Some(ep), false, link(Source::Credential), None, me),
            Some(ep)
        );
        assert_eq!(
            counted_player_ep(Some(ep), false, link(Source::Steam), Some(me), me),
            Some(ep)
        );
        // A timing guess could be another player's stream (an earlier bug).
        assert_eq!(
            counted_player_ep(Some(ep), false, link(Source::Direct), None, me),
            None
        );
        assert_eq!(
            counted_player_ep(Some(ep), false, link(Source::Wrapper), None, me),
            None
        );
        // Never take an endpoint another peer owns, or one at another address.
        assert_eq!(
            counted_player_ep(Some(ep), false, link(Source::Credential), Some(other), me),
            None
        );
        let elsewhere = Some(Link {
            ip: Ipv4Addr::new(198, 51, 100, 1),
            source: Source::Credential,
        });
        assert_eq!(
            counted_player_ep(Some(ep), false, elsewhere, None, me),
            None
        );
        assert_eq!(
            counted_player_ep(None, false, link(Source::Credential), None, me),
            None
        );
    }

    #[test]
    fn stream_already_counted_for_the_player_is_not_attributed_again() {
        let ep = SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 9), 65052);
        let me = SteamId(1);
        // Seen in a run: the stream was Steam's remote, already counted for
        // the player, and was logged as attributed on every poll.
        assert_eq!(newly_counted(Some(ep), Some(me), me), None);
        assert_eq!(newly_counted(Some(ep), None, me), Some(ep));
        assert_eq!(newly_counted(None, None, me), None);
    }

    #[test]
    fn one_sided_counts_only_after_the_hold() {
        use OneSided::{TheirsDirect as Theirs, YoursDirect as Yours};
        let s = 1_000_000_000i128;
        let mut seen = None;
        // A 10 s overlap while Steam switches paths never counts.
        for k in 0..=20 {
            assert_eq!(
                one_sided_step(None, &mut seen, Some(Theirs), k * s / 2),
                OneSidedChange::None
            );
        }
        assert_eq!(
            one_sided_step(None, &mut seen, None, 11 * s),
            OneSidedChange::None
        );
        assert_eq!(seen, None);
        // Held 20 s: counted, stamped at its start.
        for k in 0..40 {
            let t = 12 * s + k * s / 2;
            assert_eq!(
                one_sided_step(None, &mut seen, Some(Theirs), t),
                OneSidedChange::None
            );
        }
        assert_eq!(
            one_sided_step(None, &mut seen, Some(Theirs), 32 * s),
            OneSidedChange::Held(Theirs, 12 * s)
        );
        // Stays counted without logging again.
        assert_eq!(
            one_sided_step(Some(Theirs), &mut seen, Some(Theirs), 40 * s),
            OneSidedChange::None
        );
        // The other direction: the counted one clears at once, and the new
        // one waits for its own hold.
        assert_eq!(
            one_sided_step(Some(Theirs), &mut seen, Some(Yours), 50 * s),
            OneSidedChange::Cleared
        );
        assert_eq!(
            one_sided_step(None, &mut seen, Some(Yours), 60 * s),
            OneSidedChange::None
        );
        assert_eq!(
            one_sided_step(None, &mut seen, Some(Yours), 70 * s),
            OneSidedChange::Held(Yours, 50 * s)
        );
        // Back to both directions on one path: cleared at once.
        assert_eq!(
            one_sided_step(Some(Yours), &mut seen, None, 71 * s),
            OneSidedChange::Cleared
        );
    }

    #[test]
    fn player_endpoints_print_as_hidden() {
        let player = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 20), 50704);
        let relay = SocketAddrV4::new(Ipv4Addr::new(205, 196, 6, 1), 4380);
        assert_eq!(show_ep(relay, true), relay.to_string());
        assert_eq!(show_ep(player, false), "(hidden)");
    }

    const GAME: u32 = 100;
    const STEAM: u32 = 200;

    fn peer_map() -> (SocketAddrV4, HashMap<SocketAddrV4, SteamId>) {
        let peer = SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 15), 61060);
        let mut m = HashMap::new();
        m.insert(peer, SteamId(76561198000000001));
        (peer, m)
    }

    #[test]
    fn steam_packets_count_only_for_known_peers() {
        let (peer, m) = peer_map();
        let valve = SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 9), 27019);
        assert!(counts_packet(STEAM, peer, GAME, STEAM, &m));
        assert!(!counts_packet(STEAM, valve, GAME, STEAM, &m));
    }

    #[test]
    fn game_packets_always_count_others_never() {
        let (peer, m) = peer_map();
        let server = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 7), 50003);
        assert!(counts_packet(GAME, server, GAME, STEAM, &m));
        assert!(counts_packet(GAME, peer, GAME, STEAM, &m));
        assert!(!counts_packet(999, peer, GAME, STEAM, &m));
    }

    #[test]
    fn missing_steam_pid_matches_nothing() {
        let (peer, m) = peer_map();
        assert!(!counts_packet(STEAM, peer, GAME, u32::MAX, &m));
    }

    /// E3: Steam said "active" while the traffic had left UDP. The path
    /// counts as unseen only after UNSEEN_HOLD_NS of zero inbound rate; any
    /// packet, or the session connecting or ending, clears it.
    #[test]
    fn unseen_path_needs_sustained_silence_on_an_active_session() {
        let s = 1_000_000_000;
        let mut since = unseen_step(None, true, 0.0, 10 * s);
        assert_eq!(since, Some(10 * s));
        since = unseen_step(since, true, 0.0, 12 * s);
        assert!(!path_unseen(since, 12 * s));
        since = unseen_step(since, true, 0.0, 13 * s);
        assert!(path_unseen(since, 13 * s));
        assert_eq!(unseen_step(since, true, 0.2, 14 * s), None);
        assert_eq!(unseen_step(since, false, 0.0, 14 * s), None);
        assert!(!path_unseen(None, 99 * s));
    }

    /// TCP takes over only when UDP is silent and TCP is receiving; any UDP
    /// keeps the row on the main method.
    #[test]
    fn enforcement_follows_the_setting_mid_run() {
        use EnforceChange::*;
        assert_eq!(enforce_change(true, false, true), Start);
        // Not elevated: no rule can be added, so nothing starts.
        assert_eq!(enforce_change(true, false, false), Keep);
        assert_eq!(enforce_change(false, true, true), Stop);
        assert_eq!(enforce_change(true, true, true), Keep);
        assert_eq!(enforce_change(false, false, true), Keep);
    }

    #[test]
    fn tcp_fallback_only_without_udp() {
        assert!(on_tcp_fallback(0.0, true));
        assert!(!on_tcp_fallback(0.2, true));
        assert!(!on_tcp_fallback(17.0, true));
        assert!(!on_tcp_fallback(0.0, false));
    }

    /// E3 Block C: an endpoint abandoned after a relay switch kept logging
    /// its last jitter in every row; a quiet stream is now left out.
    #[test]
    fn a_quiet_stream_is_not_logged() {
        let mut j = StreamJitter::default();
        let period = 83_333_333;
        for i in 0..20 {
            j.observe(85, i * period);
        }
        let last = 19 * period;
        assert!(stream_stats(&j, last + 1_000_000_000).is_some());
        assert!(stream_stats(&j, last + STREAM_STALE_NS).is_some());
        assert!(stream_stats(&j, last + STREAM_STALE_NS + 1).is_none());
    }
}

// ---------------------------------------------------------------------------
// Unit tests: the relay step on synthetic traffic (E1 and E2 layouts).
// ---------------------------------------------------------------------------
#[cfg(test)]
mod relay_step_tests {
    use super::*;

    const T: i128 = 1_000_000_000_000_000;

    fn state(relay: bool, remote: SocketAddrV4) -> P2PState {
        P2PState {
            active: true,
            connecting: false,
            error: 0,
            using_relay: relay,
            bytes_queued: 0,
            packets_queued: 0,
            remote: Some(remote),
        }
    }

    /// Seen in a run: Steam named no relay; one relay endpoint became active
    /// 0.1 s before the session started. Credited only after the settle
    /// time, and never when another session started in the window or two
    /// endpoints fit.
    #[test]
    fn an_unnamed_relay_is_timed_to_its_session() {
        const S: i128 = 1_000_000_000;
        let a: SocketAddrV4 = "205.196.6.134:4380".parse().unwrap();
        let b: SocketAddrV4 = "155.133.244.50:4379".parse().unwrap();
        let start = 3329 * S;
        let fits = [(a, start - S / 10), (b, 3000 * S)];
        assert_eq!(
            timed_relay(start, &[2861 * S], &fits, start + 5 * S),
            None,
            "settling"
        );
        assert_eq!(
            timed_relay(start, &[2861 * S], &fits, start + 10 * S),
            Some(a)
        );
        assert_eq!(
            timed_relay(start, &[start + S], &fits, start + 10 * S),
            None,
            "another session started then"
        );
        let two = [(a, start), (b, start + S)];
        assert_eq!(
            timed_relay(start, &[], &two, start + 10 * S),
            None,
            "two fit"
        );
        // An endpoint that became active 5 min earlier (another session's).
        assert_eq!(
            timed_relay(start, &[], &[(a, start - 300 * S)], start + 10 * S),
            None
        );
    }

    /// [`credit_wrapped`] as the relay header reading calls it, with the
    /// owner from a freshly built [`LiveIps`].
    fn credit(
        peers: &mut HashMap<SteamId, PeerView>,
        unowned: &mut Unowned,
        player: SocketAddrV4,
        size: u32,
        t: i128,
    ) -> Option<SteamId> {
        let mut ips = LiveIps::default();
        ips.rebuild(peers);
        let (owner, handover) =
            wrapped_owner(&playerip::Matcher::default(), peers, &ips, player, None);
        assert_eq!(owner, peer_with_ip(peers, *player.ip()));
        credit_wrapped(peers, unowned, owner, handover, player, size, t)
    }

    /// Seen in a run: a player moved to the next port before the link; the stream
    /// waiting on the old port is handed over too, not left unclaimed.
    #[test]
    fn a_waiting_stream_on_another_port_is_handed_over() {
        const MS: i128 = 1_000_000;
        let relay: SocketAddrV4 = "155.133.230.36:4379".parse().unwrap();
        let old: SocketAddrV4 = "198.51.100.9:30458".parse().unwrap();
        let new: SocketAddrV4 = "198.51.100.9:30459".parse().unwrap();
        let id = SteamId(1);
        let mut peers: HashMap<SteamId, PeerView> = HashMap::new();
        peers.insert(id, PeerView::new(state(true, relay), 20));
        let mut unowned = Unowned::default();
        let mut t = 0;
        while t < 10_000 * MS {
            credit(&mut peers, &mut unowned, old, 161, t);
            t += 40 * MS;
        }
        peers.get_mut(&id).unwrap().player_link = Some(playerip::Link {
            ip: *old.ip(),
            source: playerip::Source::Wrapper,
        });
        assert_eq!(credit(&mut peers, &mut unowned, new, 161, t), Some(id));
        assert!(unowned.is_empty());
        assert_eq!(peers[&id].wrapped_in.pkts, 251);
    }

    /// Seen in two runs: a player seen only through the relay is linked ~21 s into the
    /// session. The packets before that wait and are handed to the player at
    /// the link, and a stream nobody claims is still logged (without a
    /// player) so missed streams show up.
    #[test]
    fn wrapped_packets_before_the_link_are_handed_over() {
        const MS: i128 = 1_000_000;
        let relay: SocketAddrV4 = "155.133.230.36:4379".parse().unwrap();
        let addr: SocketAddrV4 = "198.51.100.9:51609".parse().unwrap();
        let stray: SocketAddrV4 = "203.0.113.7:40000".parse().unwrap();
        let id = SteamId(1);
        let mut peers: HashMap<SteamId, PeerView> = HashMap::new();
        peers.insert(id, PeerView::new(state(true, relay), 20));
        let mut unowned = Unowned::default();
        // 20 s of a 12 Hz stream before the link: nobody owns it.
        let mut t = 0;
        while t < 20_000 * MS {
            assert_eq!(credit(&mut peers, &mut unowned, addr, 161, t), None);
            credit(&mut peers, &mut unowned, stray, 161, t);
            t += 83 * MS;
        }
        assert!(peers[&id].wrapped_in.reading(t).is_none());
        assert_eq!(unowned.get(&addr).unwrap().pkts, 241);
        // The link arrives; the next packet takes the waiting stream along.
        peers.get_mut(&id).unwrap().player_link = Some(playerip::Link {
            ip: *addr.ip(),
            source: playerip::Source::Wrapper,
        });
        assert_eq!(credit(&mut peers, &mut unowned, addr, 161, t), Some(id));
        let w = &peers[&id].wrapped_in;
        assert_eq!(w.pkts, 242);
        assert!(w.reading(t).is_some_and(|(_, j)| j.is_some()));
        assert_eq!(unowned.on(*addr.ip()), 0);
        // Logged: the player's stream with its ID, the stray one without.
        let dir = std::env::temp_dir().join(format!("ds3sm-wrapped-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let st = Store::open(&dir.join("run.sqlite")).unwrap();
        log_wrapped(&peers, &mut unowned, &st, t).unwrap();
        let rows: Vec<(Option<i64>, i64)> = st
            .conn_for_tests()
            .prepare("SELECT steam_id, remote_port FROM traffic WHERE role='player_wrapped' ORDER BY remote_port")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(rows, vec![(None, 40000), (Some(1), 51609)]);
        // A stray stream silent for over a minute is forgotten.
        log_wrapped(&peers, &mut unowned, &st, t + 61_000 * MS).unwrap();
        assert!(unowned.is_empty());
        drop(st);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Enforcement spares only what a *live* other peer uses: its endpoints,
    /// and for host rules any of its addresses. A departed peer on the same
    /// relay endpoint (ports 4379/4380 are reused) doesn't count.
    #[test]
    fn enforcement_spares_only_live_peers_targets() {
        let relay: SocketAddrV4 = "155.133.230.36:4379".parse().unwrap();
        let home: SocketAddrV4 = "198.51.100.9:51609".parse().unwrap();
        let (me, other) = (SteamId(1), SteamId(2));
        let mut peers: HashMap<SteamId, PeerView> = HashMap::new();
        peers.insert(me, PeerView::new(state(true, relay), 20));
        peers.insert(other, PeerView::new(state(false, home), 20));
        assert!(target_in_use(&peers, me, Target::Host(*home.ip())));
        assert!(target_in_use(
            &peers,
            me,
            Target::Endpoint("198.51.100.9:51609".parse().unwrap())
        ));
        // My own targets are never "in use by another".
        assert!(!target_in_use(&peers, me, Target::Endpoint(relay)));
        // The other peer relayed on the same endpoint, then left.
        peers.get_mut(&other).unwrap().relay_eps = vec![relay];
        assert!(target_in_use(&peers, me, Target::Endpoint(relay)));
        peers.get_mut(&other).unwrap().state.active = false;
        assert!(!target_in_use(&peers, me, Target::Endpoint(relay)));
        assert!(!target_in_use(&peers, me, Target::Host(*home.ip())));
    }

    /// Relay mode B: a relay endpoint tied to a live player's session
    /// by its packets belongs to that session, with any number of other
    /// relayed players; never for a departed player or a link two players
    /// share.
    #[test]
    fn wrapped_packets_tie_the_relay_to_the_player() {
        let mut r = Rig::new("sessrelay");
        let g2: SocketAddrV4 = "198.51.100.9:55032".parse().unwrap();
        let other: SocketAddrV4 = "155.133.230.52:4379".parse().unwrap();
        let relay: SocketAddrV4 = "205.196.6.148:4380".parse().unwrap();
        let (a, b) = (SteamId(1), SteamId(2));
        r.peers.insert(a, PeerView::new(state(true, g2), 20));
        r.peers.insert(b, PeerView::new(state(true, other), 20));
        // Steam's remote for `b` is a relay: not an address of `b`.
        assert_eq!(peer_with_ip(&r.peers, *other.ip()), None);
        assert_eq!(peer_with_ip(&r.peers, *g2.ip()), Some(a));
        add_session_relay(&mut r.peers, a, relay, "wrapper", &r.store, T).unwrap();
        add_session_relay(&mut r.peers, a, relay, "wrapper", &r.store, T).unwrap();
        // Steam's own remote is never listed again.
        add_session_relay(&mut r.peers, a, g2, "wrapper", &r.store, T).unwrap();
        assert_eq!(r.peers[&a].session_relays, vec![relay]);
        // The relay is now "in use" by `a`: `b` can't get a rule on it.
        assert!(target_in_use(&r.peers, b, Target::Endpoint(relay)));
        // A second player behind the same address: ambiguous.
        r.peers
            .insert(SteamId(3), PeerView::new(state(false, g2), 20));
        assert_eq!(peer_with_ip(&r.peers, *g2.ip()), None);
        // A departed player gets nothing new.
        r.peers.get_mut(&a).unwrap().state.active = false;
        let late: SocketAddrV4 = "205.196.6.134:4380".parse().unwrap();
        add_session_relay(&mut r.peers, a, late, "wrapper", &r.store, T).unwrap();
        assert_eq!(r.peers[&a].session_relays, vec![relay]);
        // Logged at the packet's time, not the clock's.
        let at: i64 = r
            .store
            .conn_for_tests()
            .query_row(
                "SELECT t_ns FROM event WHERE kind='session_relay'",
                [],
                |x| x.get(0),
            )
            .unwrap();
        assert_eq!(at as i128, T);
    }

    /// A session relay endpoint counts for its player's rates, relay
    /// details and invisible check, but one another live player uses (a
    /// shared session relay, or the other's Steam remote) counts for nobody.
    #[test]
    fn session_relays_count_once_for_their_own_player() {
        let mut r = Rig::new("ownrelays");
        let (a, b) = (SteamId(1), SteamId(2));
        let (ra, rb) = (relay(4380), relay(4381));
        let (own, shared) = (relay(4390), relay(4391));
        r.peers.insert(a, PeerView::new(state(true, ra), 20));
        r.peers.insert(b, PeerView::new(state(true, rb), 20));
        r.peers.get_mut(&a).unwrap().session_relays = vec![own, shared, rb];
        r.peers.get_mut(&b).unwrap().session_relays = vec![shared];
        r.traffic.insert(ra, tr(2, 50, true));
        r.traffic.insert(own, tr(30, 30, false));
        r.traffic.insert(shared, tr(40, 40, false));
        own_session_relays(&mut r.peers);
        assert_eq!(r.peers[&a].own_relays, vec![own]);
        assert!(r.peers[&b].own_relays.is_empty());
        let (pin, _) = peer_pps(&r.peers[&a], &r.traffic, &r.side, T);
        assert!((pin.unwrap() - 32.0).abs() < 2.0, "{pin:?}");
        // The relay details list it beside Steam's remote.
        let v = r.peers.get_mut(&a).unwrap();
        v.relay_ip = Some(*ra.ip());
        let shown = [(a, &r.peers[&a])];
        let d = relay_details(&shown, &r.traffic, &r.side, T);
        let eps: Vec<SocketAddrV4> = d[0].endpoints.iter().map(|e| e.endpoint).collect();
        assert_eq!(eps, vec![ra, own]);
        // Once `b` leaves, the shared one is `a`'s alone; a departed
        // player keeps nothing.
        r.peers.get_mut(&b).unwrap().state.active = false;
        own_session_relays(&mut r.peers);
        assert_eq!(r.peers[&a].own_relays, vec![own, shared, rb]);
        assert!(r.peers[&b].own_relays.is_empty());
    }

    /// A departed player's own endpoints and Steam remote stop counting for
    /// it, unless another player or the relay step holds them. Every own
    /// endpoint is returned (one event each); their counters stay.
    #[test]
    fn a_departed_players_endpoints_are_released() {
        let mut r = Rig::new("release");
        let (a, b) = (SteamId(1), SteamId(2));
        let remote: SocketAddrV4 = "198.51.100.9:27015".parse().unwrap();
        let stream: SocketAddrV4 = "198.51.100.9:27016".parse().unwrap();
        let stream2: SocketAddrV4 = "198.51.100.9:27018".parse().unwrap();
        let mut v = PeerView::new(state(false, remote), 20);
        v.player_eps = vec![stream, stream2];
        v.proven = vec![*remote.ip()];
        r.by_endpoint.insert(remote, a);
        r.by_endpoint.insert(stream, a);
        r.by_endpoint.insert(stream2, a);
        r.traffic.insert(stream, tr(30, 30, false));
        let mut left = LeftEndpoints::new();
        assert_eq!(
            release_departed(a, &mut v, &mut r.by_endpoint, &mut left, T),
            vec![stream, stream2]
        );
        assert!(r.by_endpoint.is_empty());
        assert!(r.traffic.contains_key(&stream), "counters kept");
        assert!(v.player_eps.is_empty() && v.proven.is_empty());
        // All stay known as the departed player's own.
        assert_eq!(
            left,
            HashMap::from([(remote, (a, T)), (stream, (a, T)), (stream2, (a, T))])
        );
        left.clear();
        // Another player reports the remote now; the relay step holds a
        // relay endpoint itself.
        r.by_endpoint.insert(remote, b);
        let rl = relay(4380);
        let mut w = PeerView::new(state(true, rl), 20);
        w.relay_eps = vec![rl];
        r.by_endpoint.insert(rl, a);
        assert!(release_departed(a, &mut v, &mut r.by_endpoint, &mut left, T).is_empty());
        assert!(release_departed(a, &mut w, &mut r.by_endpoint, &mut left, T).is_empty());
        assert_eq!(r.by_endpoint.get(&remote), Some(&b));
        assert_eq!(r.by_endpoint.get(&rl), Some(&a));
        assert!(left.is_empty());
        // A relay endpoint the relay step no longer holds is released, but
        // never remembered: every relayed player shares it.
        w.relay_eps.clear();
        release_departed(a, &mut w, &mut r.by_endpoint, &mut left, T);
        assert!(!r.by_endpoint.contains_key(&rl) && left.is_empty());
    }

    /// The endpoint of a player who left stays that player's: its counters
    /// and the game's last packets on it are not listed as an unattributed
    /// contact of the game, and a player using it later takes it over.
    #[test]
    fn a_departed_players_endpoint_is_not_listed_as_unattributed() {
        const S: i128 = 1_000_000_000;
        let mut r = Rig::new("left-listed");
        let (a, b) = (SteamId(1), SteamId(2));
        let remote: SocketAddrV4 = "198.51.100.9:27015".parse().unwrap();
        let server: SocketAddrV4 = "203.0.113.50:50002".parse().unwrap();
        let mut v = PeerView::new(state(false, remote), 20);
        r.by_endpoint.insert(remote, a);
        r.traffic.insert(remote, tr(30, 30, false));
        r.traffic.insert(server, tr(1, 1, false));
        let mut left = LeftEndpoints::new();
        v.state.active = false;
        release_departed(a, &mut v, &mut r.by_endpoint, &mut left, T);
        r.peers.insert(a, v);
        // The session's counters are still there, and still the player's.
        assert!(r.traffic.contains_key(&remote) && !r.by_endpoint.contains_key(&remote));
        assert_eq!(endpoint_owner(&remote, &r.by_endpoint, &left), Some(a));
        assert_eq!(endpoint_owner(&server, &r.by_endpoint, &left), None);
        let lists = NetLists::default();
        let ctx = RelayCtx {
            detectors: Detectors::ALL,
            asn: None,
            geodb: None,
            geodb2: None,
            geo_labels: ("GeoLite2", "DB-IP"),
            home: None,
            lists: &lists,
            relay_cache: Default::default(),
        };
        // Only the server is listed (by its packet count, which is always
        // shown).
        let listed: Vec<u64> = other_endpoints(&r.traffic, &r.by_endpoint, &left, &ctx)
            .iter()
            .map(|e| e.pkts_in)
            .collect();
        assert_eq!(listed, vec![r.traffic[&server].pkts_in]);
        assert_ne!(r.traffic[&server].pkts_in, r.traffic[&remote].pkts_in);
        // Without the memory it would be listed too (the regression).
        let none = LeftEndpoints::new();
        assert_eq!(
            other_endpoints(&r.traffic, &r.by_endpoint, &none, &ctx).len(),
            2
        );
        // Another player on the endpoint takes it over.
        r.by_endpoint.insert(remote, b);
        assert_eq!(endpoint_owner(&remote, &r.by_endpoint, &left), Some(b));
        r.by_endpoint.remove(&remote);
        // Remembered while its counters are, and for the prune window after
        // the session's end when it has none.
        let quiet: SocketAddrV4 = "198.51.100.10:27015".parse().unwrap();
        left.insert(quiet, (a, T));
        let now = T + 200 * S;
        r.traffic.get_mut(&remote).unwrap().last_any_ns = now;
        r.traffic.get_mut(&server).unwrap().last_any_ns = now;
        prune_idle(
            &mut r.traffic,
            &mut r.side,
            &mut r.by_endpoint,
            &mut left,
            &r.peers,
            now,
        );
        assert_eq!(left.len(), 2);
        let later = T + 301 * S;
        prune_idle(
            &mut r.traffic,
            &mut r.side,
            &mut r.by_endpoint,
            &mut left,
            &r.peers,
            later,
        );
        assert_eq!(left.keys().copied().collect::<Vec<_>>(), vec![remote]);
        let gone = prune_idle(
            &mut r.traffic,
            &mut r.side,
            &mut r.by_endpoint,
            &mut left,
            &r.peers,
            now + 301 * S,
        );
        assert!(gone.contains(&remote) && left.is_empty());
        r.store.forget_endpoints(&gone);
    }

    /// An address of the documentation range, as a player's.
    fn pl(last: u8, port: u16) -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, last), port)
    }

    /// A live session whose remote the detectors call a relay, as the relay
    /// step leaves it (its relay episode already noted).
    fn relayed_view(remote: SocketAddrV4) -> PeerView {
        let mut v = PeerView::new(state(true, remote), 20);
        v.evidence.pattern = true;
        v.relay_remote = Some(remote);
        v
    }

    /// Checks naming a relayed player's session credential, seen another way
    /// with two, then three ports in turn: nothing is attributed or released,
    /// poll after poll; the address still counts for the player.
    #[test]
    fn alternating_header_ports_attribute_nothing() {
        const S: i128 = 1_000_000_000;
        let mut r = Rig::new("eps-wrapped");
        let id = SteamId(1);
        let c = [1u8; 16];
        r.peers
            .insert(id, PeerView::new(state(true, relay(4379)), 20));
        r.players.relay_credential(id, c);
        for i in 0..60i128 {
            let t = T + i * S / 2;
            let port = if i < 30 {
                50000 + (i % 2) as u16 * 2
            } else {
                50000 + (i % 3) as u16 * 2
            };
            r.players
                .player_credential(pl(9, port), c, playerip::Heard::Wrapped, t);
            r.players_step(t);
            assert!(r.peers[&id].player_eps.is_empty());
        }
        assert!(r.events("player_stream_attributed").is_empty());
        assert!(r.events("player_stream_unattributed").is_empty());
        assert!(r.by_endpoint.is_empty());
        let v = &r.peers[&id];
        assert_eq!(v.proven, vec![*pl(9, 0).ip()]);
        assert!(own_ips(v).any(|ip| ip == *pl(9, 0).ip()));
        let mut ips = LiveIps::default();
        ips.rebuild(&r.peers);
        assert_eq!(ips.owner(*pl(9, 0).ip()), Some(id));
        // A second live player claiming the address makes it nobody's.
        r.peers
            .insert(SteamId(2), PeerView::new(state(false, pl(9, 27015)), 20));
        ips.rebuild(&r.peers);
        assert_eq!(ips.owner(*pl(9, 0).ip()), None);
    }

    /// A player's two direct endpoints both count: in `by_endpoint`, as
    /// `player_direct` traffic rows, in the row's rate, and in the
    /// one-sided check (5 packets/s on each read as 10). Polls with the
    /// same inputs change nothing and log nothing more; the departure lets
    /// both go, one event each.
    #[test]
    fn two_direct_endpoints_count_together() {
        const S: i128 = 1_000_000_000;
        let mut r = Rig::new("eps-two");
        let id = SteamId(1);
        let c = [1u8; 16];
        let (e1, e2) = (pl(9, 1000), pl(9, 1002));
        r.peers
            .insert(id, PeerView::new(state(true, relay(4379)), 20));
        r.traffic.insert(relay(4379), tr(2, 33, true));
        r.traffic.insert(e1, tr(5, 0, false));
        r.traffic.insert(e2, tr(5, 0, false));
        r.players.relay_credential(id, c);
        for k in 0..10i128 {
            let t = T + k * S / 2;
            for e in [e1, e2] {
                r.players
                    .player_credential(e, c, playerip::Heard::Direct, t);
            }
            r.players_step(t);
            assert_eq!(r.peers[&id].player_eps, vec![e1, e2]);
        }
        assert_eq!(r.by_endpoint.get(&e1), Some(&id));
        assert_eq!(r.by_endpoint.get(&e2), Some(&id));
        assert_eq!(
            r.events("player_stream_attributed"),
            vec![
                format!("1 {}", r.store.ep_text(e1)),
                format!("1 {}", r.store.ep_text(e2))
            ]
        );
        assert!(r.events("player_stream_unattributed").is_empty());
        let (pin, _) = peer_pps(&r.peers[&id], &r.traffic, &r.side, T);
        assert!((pin.unwrap() - 12.0).abs() < 1.5, "{pin:?}");
        // Both are logged as the player's direct endpoints.
        let matcher = StunMatcher::new(StunConfig::default());
        log_traffic(
            &r.traffic,
            &r.side,
            &r.by_endpoint,
            &r.left,
            &r.peers,
            &matcher,
            &r.store,
            T,
        )
        .unwrap();
        let ports: Vec<i64> = r
            .store
            .conn_for_tests()
            .prepare("SELECT remote_port FROM traffic WHERE role = 'player_direct' AND steam_id = 1 ORDER BY remote_port")
            .unwrap()
            .query_map([], |x| x.get(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(ports, vec![1000, 1002]);
        // The one-sided check reads the sum: theirs direct.
        update_one_sided(&mut r.peers, &r.traffic, &r.side, &r.store, T).unwrap();
        assert_eq!(
            r.peers[&id].one_sided_seen.map(|(d, _)| d),
            Some(OneSided::TheirsDirect)
        );
        // One of them alone (5 packets/s) would not be.
        r.peers.get_mut(&id).unwrap().player_eps = vec![e1];
        update_one_sided(&mut r.peers, &r.traffic, &r.side, &r.store, T).unwrap();
        assert!(r.peers[&id].one_sided_seen.is_none());
        r.peers.get_mut(&id).unwrap().player_eps = vec![e1, e2];
        // The player leaves: both go, one event each from the caller.
        let v = r.peers.get_mut(&id).unwrap();
        v.state.active = false;
        let gone = release_departed(id, v, &mut r.by_endpoint, &mut r.left, T + 5 * S);
        assert_eq!(gone, vec![e1, e2]);
        assert!(!r.by_endpoint.contains_key(&e1) && !r.by_endpoint.contains_key(&e2));
        assert!(r.traffic.contains_key(&e1) && r.traffic.contains_key(&e2));
        // Not live: nothing more on later polls.
        r.players_step(T + 6 * S);
        assert!(r.events("player_stream_unattributed").is_empty());
        assert!(r.peers[&id].proven.is_empty());
    }

    /// A direct player's last poll before the session ends: Steam reads
    /// connecting with no remote, while the former remote carried the
    /// session's credential moments ago. It never joins the player's own
    /// set (no event either way); at the end it is let go like Steam's
    /// remote and stays the player's `peer` row, never `player_direct`.
    #[test]
    fn a_former_remote_never_joins_the_own_set() {
        const S: i128 = 1_000_000_000;
        let mut r = Rig::new("eps-former-remote");
        let id = SteamId(1);
        let c = [1u8; 16];
        let remote = pl(9, 27015);
        r.peers.insert(id, PeerView::new(state(false, remote), 20));
        r.traffic.insert(remote, tr(12, 12, true));
        r.by_endpoint.insert(remote, id);
        r.players.relay_credential(id, c);
        for k in 0..4i128 {
            let t = T + k * S / 2;
            r.players
                .player_credential(remote, c, playerip::Heard::Direct, t);
            r.players_step(t);
            assert!(r.peers[&id].player_eps.is_empty());
        }
        // The last poll: connecting, no remote; the credential still heard.
        let v = r.peers.get_mut(&id).unwrap();
        v.state.active = false;
        v.state.connecting = true;
        v.state.remote = None;
        let last = T + 2 * S;
        r.players
            .player_credential(remote, c, playerip::Heard::Direct, last);
        r.players_step(last);
        assert!(r.peers[&id].player_eps.is_empty());
        assert!(r.events("player_stream_attributed").is_empty());
        assert!(r.events("player_stream_unattributed").is_empty());
        let matcher = StunMatcher::new(StunConfig::default());
        let role = |r: &Rig, t: i128| -> Vec<String> {
            log_traffic(
                &r.traffic,
                &r.side,
                &r.by_endpoint,
                &r.left,
                &r.peers,
                &matcher,
                &r.store,
                t,
            )
            .unwrap();
            r.store
                .conn_for_tests()
                .prepare("SELECT role FROM traffic WHERE t_ns = ?1 AND steam_id = 1")
                .unwrap()
                .query_map([t as i64], |x| x.get(0))
                .unwrap()
                .collect::<std::result::Result<_, _>>()
                .unwrap()
        };
        assert_eq!(role(&r, last), vec!["peer".to_string()]);
        // The session ends: the former remote is let go and stays the
        // player's through `left`.
        let v = r.peers.get_mut(&id).unwrap();
        v.state.connecting = false;
        let gone = release_departed(id, v, &mut r.by_endpoint, &mut r.left, last + S);
        assert!(gone.is_empty());
        assert!(r.peers[&id].session_remotes.is_empty());
        assert!(!r.by_endpoint.contains_key(&remote));
        assert_eq!(endpoint_owner(&remote, &r.by_endpoint, &r.left), Some(id));
        // The game's last packets on it (an unchanged row is not rewritten).
        r.traffic.get_mut(&remote).unwrap().pkts_in += 1;
        assert_eq!(role(&r, last + S), vec!["peer".to_string()]);
        assert!(r.events("player_stream_unattributed").is_empty());
    }

    /// Three own endpoints, each with its own checks (2 packets/s out), and
    /// the stream (12 packets/s in) on one: still theirs direct. The checks
    /// sum to 6 packets/s out, but no endpoint carries a stream out; the
    /// "almost nothing" bar is per endpoint, the stream bar on the sum.
    #[test]
    fn checks_on_several_own_endpoints_are_no_stream() {
        let mut r = Rig::new("one-sided-checks");
        let id = SteamId(1);
        let eps = [pl(9, 1000), pl(9, 1002), pl(9, 1004)];
        let mut v = PeerView::new(state(true, relay(4379)), 20);
        v.player_eps = eps.to_vec();
        r.peers.insert(id, v);
        r.traffic.insert(relay(4379), tr(2, 33, true));
        r.traffic.insert(eps[0], tr(12, 2, false));
        r.traffic.insert(eps[1], tr(2, 2, false));
        r.traffic.insert(eps[2], tr(2, 2, false));
        update_one_sided(&mut r.peers, &r.traffic, &r.side, &r.store, T).unwrap();
        assert_eq!(
            r.peers[&id].one_sided_seen.map(|(d, _)| d),
            Some(OneSided::TheirsDirect)
        );
        // One of them sending a stream out is not.
        r.traffic.insert(eps[1], tr(2, 12, false));
        let v = r.peers.get_mut(&id).unwrap();
        v.one_sided_seen = None;
        update_one_sided(&mut r.peers, &r.traffic, &r.side, &r.store, T).unwrap();
        assert!(r.peers[&id].one_sided_seen.is_none());
    }

    /// A direct endpoint not heard for [`playerip::OWN_EP_LIVE_NS`] leaves the
    /// set and comes back when heard again: one event each way, and its
    /// counters are kept and stay the player's meanwhile (not listed as a
    /// contact of the game).
    #[test]
    fn a_direct_endpoint_ages_out_and_returns() {
        const S: i128 = 1_000_000_000;
        let mut r = Rig::new("eps-return");
        let id = SteamId(1);
        let c = [1u8; 16];
        let e = pl(9, 1000);
        r.peers
            .insert(id, PeerView::new(state(true, relay(4379)), 20));
        r.traffic.insert(e, tr(5, 0, false));
        r.players.relay_credential(id, c);
        r.players
            .player_credential(e, c, playerip::Heard::Direct, T);
        r.players_step(T);
        assert_eq!(r.peers[&id].player_eps, vec![e]);
        let pkts = r.traffic[&e].pkts_in;
        // Unheard for longer than the window: out.
        let out = T + playerip::OWN_EP_LIVE_NS + S;
        r.players_step(out);
        r.players_step(out + S / 2);
        assert!(r.peers[&id].player_eps.is_empty());
        assert!(!r.by_endpoint.contains_key(&e));
        assert_eq!(r.traffic[&e].pkts_in, pkts, "counters kept");
        assert_eq!(endpoint_owner(&e, &r.by_endpoint, &r.left), Some(id));
        let lists = NetLists::default();
        let ctx = RelayCtx {
            detectors: Detectors::ALL,
            asn: None,
            geodb: None,
            geodb2: None,
            geo_labels: ("GeoLite2", "DB-IP"),
            home: None,
            lists: &lists,
            relay_cache: Default::default(),
        };
        assert!(other_endpoints(&r.traffic, &r.by_endpoint, &r.left, &ctx).is_empty());
        // Heard again: back, on the same counters.
        r.players
            .player_credential(e, c, playerip::Heard::Direct, out + S);
        r.players_step(out + S);
        r.players_step(out + S + S / 2);
        assert_eq!(r.peers[&id].player_eps, vec![e]);
        assert_eq!(r.by_endpoint.get(&e), Some(&id));
        assert!(!r.left.contains_key(&e));
        assert_eq!(r.traffic[&e].pkts_in, pkts);
        assert_eq!(
            r.events("player_stream_attributed"),
            vec![format!("1 {}", r.store.ep_text(e)); 2]
        );
        assert_eq!(
            r.events("player_stream_unattributed"),
            vec![format!("1 {}", r.store.ep_text(e))]
        );
    }

    /// What never joins a player's set: an endpoint another player owns,
    /// Steam's remote, a relay endpoint (attributed or by address); and a
    /// player that is not live has none.
    #[test]
    fn the_set_keeps_every_guard() {
        let mut r = Rig::new("eps-guards");
        let (a, b, d) = (SteamId(1), SteamId(2), SteamId(3));
        let (ca, cd) = ([1u8; 16], [3u8; 16]);
        let theirs = pl(20, 27015);
        let own_remote = pl(30, 27015);
        r.peers
            .insert(a, PeerView::new(state(true, relay(4379)), 20));
        r.peers.get_mut(&a).unwrap().relay_eps = vec![relay(4380)];
        r.peers.insert(b, PeerView::new(state(false, theirs), 20));
        r.peers
            .insert(d, PeerView::new(state(false, own_remote), 20));
        r.by_endpoint.insert(theirs, b);
        r.by_endpoint.insert(own_remote, d);
        r.by_endpoint.insert(relay(4380), a);
        r.players.relay_credential(a, ca);
        r.players.relay_credential(d, cd);
        let mine = pl(9, 1000);
        for (e, c) in [
            (theirs, ca),
            (relay(4380), ca),
            (relay(4390), ca),
            (mine, ca),
            (own_remote, cd),
        ] {
            r.players
                .player_credential(e, c, playerip::Heard::Direct, T);
        }
        r.players_step(T);
        assert_eq!(r.peers[&a].player_eps, vec![mine]);
        assert_eq!(r.by_endpoint.get(&theirs), Some(&b));
        // An ordinary direct player: its checks come from Steam's remote,
        // which counts for it already; nothing joins, nothing is logged.
        assert!(r.peers[&d].player_eps.is_empty());
        assert_eq!(r.by_endpoint.get(&own_remote), Some(&d));
        assert_eq!(
            r.events("player_stream_attributed"),
            vec![format!("1 {}", r.store.ep_text(mine))]
        );
        // A player no longer live has an empty set.
        r.peers.get_mut(&a).unwrap().state.active = false;
        r.players_step(T);
        assert!(r.peers[&a].player_eps.is_empty() && r.peers[&a].proven.is_empty());
        assert_eq!(
            r.events("player_stream_unattributed"),
            vec![format!("1 {}", r.store.ep_text(mine))]
        );
    }

    /// A player linked by timing gets no endpoint from its direct
    /// sighting (it could be another player's stream); once its address is
    /// known exactly, the sighting on that address counts.
    #[test]
    fn a_timing_link_counts_no_sighting() {
        const S: i128 = 1_000_000_000;
        let mut r = Rig::new("eps-timing");
        let id = SteamId(1);
        let stream = pl(40, 2000);
        r.peers.insert(id, relayed_view(relay(4379)));
        r.players.relay_start(id, T);
        r.players.sighting(Sighting {
            ep: stream,
            t_ns: T - S,
            source: Source::Direct,
        });
        let t = T + playerip::SETTLE_NS;
        r.players_step(t);
        let l = r.peers[&id].player_link.unwrap();
        assert_eq!((l.ip, l.source.exact()), (*stream.ip(), false));
        assert_eq!(
            r.players.direct_endpoints(id, t, true),
            vec![playerip::OwnEp {
                ep: stream,
                by_cred: false
            }]
        );
        assert!(r.peers[&id].player_eps.is_empty());
        assert!(r.events("player_stream_attributed").is_empty());
        // A check naming the player's session credential from that address:
        // the link is exact, and with no credential endpoint of its own the
        // relayed player's sighting on it counts (the fallback, E6).
        let c = [1u8; 16];
        r.players.relay_credential(id, c);
        r.players
            .player_credential(pl(40, 2002), c, playerip::Heard::Wrapped, t + S);
        r.players_step(t + S);
        assert!(r.peers[&id].player_link.unwrap().source.exact());
        assert_eq!(r.peers[&id].player_eps, vec![stream]);
    }

    /// The direct sighting on the linked address is only a fallback: a
    /// direct (not relayed) player with an exact link gets no endpoint from
    /// it, and a relayed player with an endpoint that carried its credential
    /// does not get it beside that one.
    #[test]
    fn the_sighting_counts_only_as_a_relayed_fallback() {
        const S: i128 = 1_000_000_000;
        let mut r = Rig::new("eps-fallback");
        let (a, b) = (SteamId(1), SteamId(2));
        let cb = [2u8; 16];
        // A direct player, its address reported by Steam (an exact link),
        // and a direct stream on that address.
        r.peers
            .insert(a, PeerView::new(state(false, pl(40, 27015)), 20));
        // A relayed player whose check came straight from its address.
        r.peers.insert(b, relayed_view(relay(4380)));
        r.players.relay_credential(b, cb);
        r.players
            .player_credential(pl(41, 1000), cb, playerip::Heard::Direct, T);
        for s in [pl(40, 2000), pl(41, 2000)] {
            r.players.sighting(Sighting {
                ep: s,
                t_ns: T,
                source: Source::Direct,
            });
        }
        r.players_step(T);
        r.players_step(T + S);
        assert!(r.peers[&a].player_link.unwrap().source.exact());
        assert!(r.peers[&a].player_eps.is_empty());
        assert!(!r.by_endpoint.contains_key(&pl(40, 2000)));
        assert_eq!(r.peers[&b].player_eps, vec![pl(41, 1000)]);
        assert!(!r.by_endpoint.contains_key(&pl(41, 2000)));
        assert_eq!(
            r.events("player_stream_attributed"),
            vec![format!("2 {}", r.store.ep_text(pl(41, 1000)))]
        );
    }

    /// Two players behind one address, one direct (Steam reports the
    /// address: an exact link), one relayed whose direct stream comes from
    /// that address: the stream's endpoint is never the direct player's,
    /// while the relayed player's check proves it and after that check has
    /// aged out (its sighting, the fallback).
    #[test]
    fn a_shared_address_gives_the_direct_player_nothing() {
        const S: i128 = 1_000_000_000;
        let mut r = Rig::new("eps-shared");
        let (a, b) = (SteamId(1), SteamId(2));
        let cb = [2u8; 16];
        let stream = pl(40, 3000);
        r.peers
            .insert(a, PeerView::new(state(false, pl(40, 27015)), 20));
        r.peers.insert(b, relayed_view(relay(4380)));
        r.players.relay_credential(b, cb);
        r.players.sighting(Sighting {
            ep: stream,
            t_ns: T,
            source: Source::Direct,
        });
        let end = T + playerip::OWN_EP_LIVE_NS + 20 * S;
        let mut t = T;
        while t < end {
            // The relayed player's checks come from 2 s on, for 8 s.
            let checks = (T + 2 * S..T + 10 * S).contains(&t);
            if checks {
                r.players
                    .player_credential(stream, cb, playerip::Heard::Direct, t);
            }
            r.players_step(t);
            assert!(r.peers[&a].player_eps.is_empty(), "at {t}");
            assert_ne!(r.by_endpoint.get(&stream), Some(&a));
            if t >= T + 2 * S {
                assert_eq!(r.peers[&b].player_eps, vec![stream], "at {t}");
            }
            t += S / 2;
        }
        assert!(r.peers[&b].player_link.unwrap().source.exact());
        assert_eq!(r.by_endpoint.get(&stream), Some(&b));
        assert!(r.events("player_stream_unattributed").is_empty());
    }

    /// A relayed player's stream whose endpoint moves between three ports: one
    /// stream with running totals, logged under one row key (the session's
    /// first endpoint); `player_ports` once at the second port and once at the
    /// session's end with the final count.
    #[test]
    fn rotating_header_ports_make_one_stream_and_one_row() {
        const MS: i128 = 1_000_000;
        let mut r = Rig::new("wr-rotate");
        let id = SteamId(1);
        let c = [1u8; 16];
        r.peers
            .insert(id, PeerView::new(state(true, relay(4379)), 20));
        r.players.relay_credential(id, c);
        let ports = [50000u16, 50002, 50004];
        let mut t = T;
        for i in 0..180i128 {
            t = T + i * 83 * MS;
            let port = ports[(i / 20 % 3) as usize];
            // Every sixth packet is a check carrying the credential.
            let cred = (i % 6 == 0).then_some(c);
            assert_eq!(r.wrapped(pl(9, port), cred, t), Some(id), "packet {i}");
            assert_eq!(r.peers[&id].wrapped_in.pkts, i as u64 + 1);
            if i % 6 == 0 {
                r.players_step(t);
                log_wrapped(&r.peers, &mut r.unowned, &r.store, t).unwrap();
            }
        }
        assert!(r.unowned.is_empty());
        assert!(r.peers[&id].player_eps.is_empty());
        assert_eq!(
            r.wrapped_keys(),
            vec![(
                Some(1),
                r.store.addr_text(Ipv4Addr::new(198, 51, 100, 9)),
                50000
            )]
        );
        let totals: Vec<i64> = r
            .store
            .conn_for_tests()
            .prepare("SELECT pkts_in FROM traffic WHERE role = 'player_wrapped' ORDER BY rowid")
            .unwrap()
            .query_map([], |x| x.get(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert!(totals.len() > 20 && totals.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(r.events("player_ports"), vec!["1 2"]);
        // The session ends: the final count, then the stream starts over.
        let v = r.peers.get_mut(&id).unwrap();
        v.state.active = false;
        log_session_ports(id, v, &r.store, t).unwrap();
        v.end_session(t);
        assert!(v.wrapped_in.first.is_none() && v.wrapped_in.ports.is_empty());
        assert_eq!(r.events("player_ports"), vec!["1 2", "1 3"]);
    }

    /// A check naming a live player's session credential counts for that
    /// player from an address no single live player claims; from another
    /// player's address it counts for that player and the credential is
    /// trusted no more. A credential of an ended session, of a player no
    /// longer live, or in conflict names nobody.
    #[test]
    fn a_live_credential_names_its_player_only_where_the_address_does_not() {
        const MS: i128 = 1_000_000;
        const S: i128 = 1_000_000_000;
        let mut r = Rig::new("wr-cred");
        let (x, y, z, w) = (SteamId(1), SteamId(2), SteamId(3), SteamId(4));
        let (p, q) = (SteamId(5), SteamId(6));
        let (cx, cx2, cy, cz, cw, cc) = (
            [1u8; 16], [7u8; 16], [2u8; 16], [3u8; 16], [5u8; 16], [4u8; 16],
        );
        let (cp, cq) = ([8u8; 16], [9u8; 16]);
        let y_remote = pl(20, 27015);
        r.peers
            .insert(x, PeerView::new(state(true, relay(4379)), 20));
        r.peers.insert(y, PeerView::new(state(false, y_remote), 20));
        r.peers
            .insert(z, PeerView::new(state(true, relay(4380)), 20));
        r.peers
            .insert(w, PeerView::new(state(true, relay(4381)), 20));
        // Two players on one address.
        r.peers
            .insert(p, PeerView::new(state(false, pl(50, 27015)), 20));
        r.peers
            .insert(q, PeerView::new(state(false, pl(50, 27016)), 20));
        r.by_endpoint.insert(y_remote, y);
        for (id, c) in [
            (x, cx),
            (x, cx2),
            (y, cy),
            (z, cz),
            (w, cw),
            (p, cp),
            (q, cq),
        ] {
            r.players.relay_credential(id, c);
        }
        r.players_step(T);
        // An address nobody claims: X's at once, then X's by address too.
        let second = pl(30, 40000);
        assert_eq!(r.wrapped(second, Some(cx), T), Some(x));
        assert_eq!(r.peers[&x].wrapped_in.pkts, 1);
        r.players_step(T + S);
        assert!(r.peers[&x].proven.contains(second.ip()));
        assert_eq!(r.wrapped(second, None, T + S), Some(x));
        // An address two players claim: each by its own credential; a packet
        // without one waits, and stays waiting.
        let mut ips = LiveIps::default();
        ips.rebuild(&r.peers);
        assert_eq!(ips.owner(*pl(50, 0).ip()), None);
        assert_eq!(r.wrapped(pl(50, 40000), None, T + S), None);
        assert_eq!(r.wrapped(pl(50, 40002), Some(cp), T + S + MS), Some(p));
        assert_eq!(r.wrapped(pl(50, 40004), Some(cq), T + S + 2 * MS), Some(q));
        assert_eq!(r.players.owner_of(&cp), Some(p));
        assert_eq!(r.players.owner_of(&cq), Some(q));
        assert_eq!(r.unowned.get(&pl(50, 40000)).map(|w| w.pkts), Some(1));
        assert_eq!(
            (r.peers[&p].wrapped_in.pkts, r.peers[&q].wrapped_in.pkts),
            (1, 1)
        );
        // X's credential in a check from Y's address (Y's alone): Y's by address,
        // and X's credential is trusted no more.
        let x_pkts = r.peers[&x].wrapped_in.pkts;
        let shared = pl(20, 50000);
        assert_eq!(r.wrapped(shared, Some(cx2), T + 2 * S), Some(y));
        assert_eq!(r.players.owner_of(&cx2), None);
        assert_eq!(r.peers[&x].wrapped_in.pkts, x_pkts);
        assert_eq!(r.peers[&y].wrapped_in.pkts, 1);
        // X's direct check from Y's address: the same.
        on_player_cred(&mut r.players, &ips, &r.store, T + 2 * S, y_remote, cx).unwrap();
        assert_eq!(r.players.owner_of(&cx), None);
        // Y's stream and address are untouched; X gains neither.
        r.players_step(T + 2 * S);
        assert!(!r.peers[&x].proven.contains(shared.ip()));
        assert!(r.peers[&x].player_eps.is_empty());
        assert_eq!(r.by_endpoint.get(&y_remote), Some(&y));
        ips.rebuild(&r.peers);
        assert_eq!(ips.owner(*shared.ip()), Some(y));
        assert_eq!(r.players.owner_of(&cy), Some(y));
        // Z's session ended: its credential names nobody.
        r.peers.get_mut(&z).unwrap().state.active = false;
        r.players.session_ended(z, T + 3 * S);
        assert_eq!(r.players.owner_of(&cz), None);
        assert_eq!(r.wrapped(pl(40, 40000), Some(cz), T + 3 * S), None);
        // W is no longer live but still holds its credential: nobody.
        r.peers.get_mut(&w).unwrap().state.active = false;
        assert_eq!(r.players.owner_of(&cw), Some(w));
        assert_eq!(live_cred_owner(&r.players, &r.peers, &cw), None);
        assert_eq!(r.wrapped(pl(41, 40000), Some(cw), T + 3 * S), None);
        // A credential in conflict: nobody.
        r.players.relay_credential(p, cc);
        r.players.relay_credential(q, cc);
        assert_eq!(r.players.owner_of(&cc), None);
        assert_eq!(r.wrapped(pl(42, 40000), Some(cc), T + 3 * S), None);
    }

    /// A credential first credited to one player, then named in checks from
    /// the address Steam reports for a second player (in either order): the
    /// credential is trusted no more, the second player keeps its packets and
    /// relay, the first gains nothing of the second's.
    #[test]
    fn a_weakly_owned_credential_takes_nothing_from_the_addresses_player() {
        const S: i128 = 1_000_000_000;
        for direct_first in [true, false] {
            let mut r = Rig::new(if direct_first {
                "wr-weak-d"
            } else {
                "wr-weak-w"
            });
            let (a, b) = (SteamId(1), SteamId(2));
            let cb = [2u8; 16];
            let b_addr = pl(20, 27015);
            let b_relay = relay(4380);
            r.peers
                .insert(a, PeerView::new(state(true, relay(4379)), 20));
            r.peers.insert(b, PeerView::new(state(false, b_addr), 20));
            r.by_endpoint.insert(b_addr, b);
            r.players.endpoint_credential(a, cb, T);
            assert_eq!(r.players.owner_of(&cb), Some(a));
            r.players_step(T);
            let mut ips = LiveIps::default();
            ips.rebuild(&r.peers);
            let t = T + S;
            if direct_first {
                on_player_cred(&mut r.players, &ips, &r.store, t, b_addr, cb).unwrap();
                assert_eq!(r.players.owner_of(&cb), None);
            }
            assert_eq!(r.wrapped_via(b_relay, b_addr, Some(cb), t), Some(b));
            if !direct_first {
                assert_eq!(r.players.owner_of(&cb), None);
                on_player_cred(&mut r.players, &ips, &r.store, t, b_addr, cb).unwrap();
            }
            assert_eq!(r.players.owner_of(&cb), None);
            // In conflict for good: a later answer gives it to nobody.
            r.players.relay_credential(a, cb);
            assert_eq!(r.players.owner_of(&cb), None);
            assert_eq!(r.peers[&a].wrapped_in.pkts, 0);
            assert_eq!(r.peers[&b].wrapped_in.pkts, 1);
            assert!(!r.peers[&a].session_relays.contains(&b_relay));
            assert!(r.peers[&b].session_relays.contains(&b_relay));
            assert!(!r.players.proven_addrs(a, t).contains(b_addr.ip()));
            r.players_step(t);
            assert!(!r.peers[&a].proven.contains(b_addr.ip()));
            assert!(r.peers[&a].player_eps.is_empty());
            assert_eq!(r.by_endpoint.get(&b_addr), Some(&b));
        }
    }

    /// Streams nobody owns yet wait one per endpoint, each with its own rate
    /// and log row; at most [`WAITING_PER_ADDR`] per address, the one silent
    /// the longest going first. At the link the newest is handed over and the
    /// others are dropped; one silent for a minute is forgotten.
    #[test]
    fn waiting_streams_are_per_endpoint() {
        const MS: i128 = 1_000_000;
        let mut r = Rig::new("wr-unowned");
        let id = SteamId(1);
        r.peers
            .insert(id, PeerView::new(state(true, relay(4379)), 20));
        let (e1, e2) = (pl(60, 40000), pl(60, 40002));
        let mut t = T;
        for i in 0..120i128 {
            t = T + i * 83 * MS;
            assert_eq!(r.wrapped(e1, None, t), None);
            if i % 2 == 0 {
                assert_eq!(r.wrapped(e2, None, t), None);
            }
            if i % 6 == 5 {
                log_wrapped(&r.peers, &mut r.unowned, &r.store, t).unwrap();
            }
        }
        assert_eq!(r.unowned.on(*e1.ip()), 2);
        let (w1, w2) = (r.unowned.get(&e1).unwrap(), r.unowned.get(&e2).unwrap());
        assert_eq!((w1.pkts, w2.pkts), (120, 60));
        let (r1, r2) = (w1.rate.rate(t), w2.rate.rate(t));
        assert!(
            (r1 - 12.0).abs() < 1.5 && (r2 - 6.0).abs() < 1.0,
            "{r1} {r2}"
        );
        assert_eq!(
            r.wrapped_keys(),
            vec![
                (
                    None,
                    r.store.addr_text(Ipv4Addr::new(198, 51, 100, 60)),
                    40000
                ),
                (
                    None,
                    r.store.addr_text(Ipv4Addr::new(198, 51, 100, 60)),
                    40002
                )
            ]
        );
        // Three more ports: the fifth stream replaces the one silent the
        // longest (the second, last heard one packet earlier).
        for (k, port) in [40004u16, 40006, 40008].into_iter().enumerate() {
            let k = k as i128 + 1;
            assert_eq!(r.wrapped(pl(60, port), None, t + k * MS), None);
        }
        assert_eq!(r.unowned.on(*e1.ip()), WAITING_PER_ADDR);
        assert!(r.unowned.get(&e2).is_none());
        assert_eq!(r.unowned.get(&e1).map(|w| w.pkts), Some(120));
        // The address is linked: the next packet, on another port, takes
        // the newest waiting stream along; the others go.
        r.peers.get_mut(&id).unwrap().player_link = Some(playerip::Link {
            ip: *e1.ip(),
            source: Source::Wrapper,
        });
        assert_eq!(r.wrapped(pl(60, 40010), None, t + 4 * MS), Some(id));
        assert!(r.unowned.is_empty());
        let w = &r.peers[&id].wrapped_in;
        assert_eq!(
            (w.pkts, w.ports.len(), w.first),
            (2, 2, Some(pl(60, 40008)))
        );
        // Another address nobody claims, silent for over a minute: gone.
        assert_eq!(r.wrapped(pl(61, 40000), None, t), None);
        log_wrapped(
            &r.peers,
            &mut r.unowned,
            &r.store,
            t + WRAPPED_UNOWNED_KEEP_NS + MS,
        )
        .unwrap();
        assert!(r.unowned.is_empty());
    }

    /// An exact RTT sample (by check ID) on one of a player's own endpoints
    /// is not credited to the player by the endpoint (its checks test
    /// another path, as on the ETW path); by its credential it is, and the
    /// session's relay endpoint still credits by endpoint.
    #[test]
    fn an_exact_rtt_on_an_own_endpoint_is_not_credited_by_endpoint() {
        let mut r = Rig::new("rtt-own");
        let id = SteamId(1);
        let own = pl(9, 1000);
        let mut v = PeerView::new(state(true, relay(4379)), 20);
        v.player_eps = vec![own];
        r.peers.insert(id, v);
        r.by_endpoint.insert(own, id);
        r.by_endpoint.insert(relay(4379), id);
        let (c, owned) = ([1u8; 16], [2u8; 16]);
        let rtt = |r: &Rig, remote, cred: &crate::gturn::Cred| {
            check_rtt_owner(&r.players, &r.peers, &r.by_endpoint, remote, cred, T)
        };
        assert_eq!(rtt(&r, own, &c), None);
        assert_eq!(rtt(&r, relay(4379), &c), Some(id));
        r.players.relay_credential(id, owned);
        assert_eq!(rtt(&r, own, &owned), Some(id));
        // The endpoint mapped without being one of the player's own: credited.
        r.peers.get_mut(&id).unwrap().player_eps.clear();
        assert_eq!(rtt(&r, own, &c), Some(id));
    }

    /// A stream bounded at [`WRAPPED_PORTS_MAX`] endpoints reads `16+`.
    #[test]
    fn the_port_count_is_bounded() {
        let mut w = WrappedStream::default();
        for p in 0..20u16 {
            w.observe(pl(9, 50000 + p), 129, T + i128::from(p));
        }
        assert_eq!(w.ports.len(), WRAPPED_PORTS_MAX);
        assert_eq!(w.ports_text(), "16+");
        assert_eq!(w.ports_due().as_deref(), Some("16+"));
        assert_eq!(w.ports_due(), None);
    }

    /// The `nrep%` endpoint is never one of the player's own endpoints
    /// (their checks test another path), even with more checks there: the
    /// relay endpoint, 5 checks, 4 answered.
    #[test]
    fn the_check_endpoint_is_never_the_players_own() {
        const S: i128 = 1_000_000_000;
        let r = Rig::new("nrep-own");
        let own = pl(9, 1000);
        let mut v = PeerView::new(state(true, relay(4379)), 20);
        v.player_eps = vec![own];
        let mut matcher = StunMatcher::new(StunConfig::default());
        let d = |remote, t_ns, dir, size| crate::stun::Datagram {
            t_ns,
            dir,
            remote,
            size,
        };
        for i in 0..10i128 {
            let t = T - 10 * S + i * S;
            matcher.observe(&d(own, t, Direction::Send, 56));
            matcher.observe(&d(own, t + 30_000_000, Direction::Recv, 68));
            if i < 5 {
                matcher.observe(&d(relay(4379), t, Direction::Send, 56));
                if i < 4 {
                    matcher.observe(&d(relay(4379), t + 40_000_000, Direction::Recv, 68));
                }
            }
        }
        assert_eq!(v.stun_endpoint(&matcher), Some(relay(4379)));
        let lists = NetLists::default();
        let ctx = RelayCtx {
            detectors: Detectors::ALL,
            asn: None,
            geodb: None,
            geodb2: None,
            geo_labels: ("GeoIP", ""),
            home: None,
            lists: &lists,
            relay_cache: Default::default(),
        };
        let row = peer_row(SteamId(1), &v, &r.traffic, &r.side, &matcher, &ctx, None, T);
        assert_eq!(row.loss, Loss::NoReply(Some(20.0)));
    }

    /// Idle endpoint state goes from every map once no live player uses
    /// it; a live player's endpoints and recent ones stay.
    #[test]
    fn idle_endpoints_are_pruned() {
        const S: i128 = 1_000_000_000;
        let mut r = Rig::new("prune");
        let (a, gone_id) = (SteamId(1), SteamId(2));
        let live_ep: SocketAddrV4 = "198.51.100.9:27015".parse().unwrap();
        let old: SocketAddrV4 = "203.0.113.7:40000".parse().unwrap();
        let fresh: SocketAddrV4 = "203.0.113.8:40000".parse().unwrap();
        let (old_relay, sess) = (relay(4380), relay(4390));
        r.peers.insert(a, PeerView::new(state(false, live_ep), 20));
        r.peers.get_mut(&a).unwrap().session_relays = vec![sess];
        let mut left = PeerView::new(state(false, old), 20);
        left.state.active = false;
        r.peers.insert(gone_id, left);
        let at = |ns: i128| Traffic {
            last_any_ns: ns,
            ..Default::default()
        };
        r.traffic.insert(live_ep, at(T - 600 * S));
        r.traffic.insert(old, at(T - 600 * S));
        r.traffic.insert(fresh, at(T - 10 * S));
        r.side.traffic.insert(old_relay, at(T - 301 * S));
        r.side.traffic.insert(sess, at(T - 900 * S));
        r.side.rtt.insert(old_relay, Rolling::new(20));
        r.by_endpoint.insert(live_ep, a);
        r.by_endpoint.insert(old, gone_id);
        let gone = prune_idle(
            &mut r.traffic,
            &mut r.side,
            &mut r.by_endpoint,
            &mut LeftEndpoints::new(),
            &r.peers,
            T,
        );
        assert_eq!(gone, HashSet::from([old, old_relay]));
        let mut kept: Vec<SocketAddrV4> = r.traffic.keys().copied().collect();
        kept.sort();
        assert_eq!(kept, vec![live_ep, fresh]);
        assert_eq!(
            r.side.traffic.keys().copied().collect::<Vec<_>>(),
            vec![sess]
        );
        assert!(r.side.rtt.is_empty());
        assert_eq!(r.by_endpoint.len(), 1);
        // The players themselves stay.
        assert_eq!(r.peers.len(), 2);
        r.store.forget_endpoints(&gone);
    }

    /// `nrep%` counts this session's checks only: the last session's are
    /// subtracted, and a session with no check yet shows nothing.
    #[test]
    fn nrep_counts_this_session_only() {
        let c = |requests, matched| EndpointCounters {
            requests,
            matched,
            ..Default::default()
        };
        assert_eq!(session_noreply(c(20, 14), None), Some(30.0));
        assert_eq!(session_noreply(c(20, 14), Some(&c(10, 5))), Some(10.0));
        assert_eq!(session_noreply(c(10, 5), Some(&c(10, 5))), None);
        // Late replies to the last session's checks never go negative.
        assert_eq!(session_noreply(c(14, 13), Some(&c(10, 5))), Some(0.0));
    }

    /// Nothing measured in a session carries over to the next: the RTT
    /// windows, the stall clock, the exact-sample hold, the lowest exact
    /// RTT and the relay episode all start over.
    #[test]
    fn a_new_session_starts_from_nothing() {
        let mut v = PeerView::new(state(true, relay(4380)), 20);
        v.session_start = Some(T);
        v.rtt.push(40.0);
        v.tcp_rtt.push(41.0);
        v.last_rtt_ns = T;
        v.exact_rtt_ns = T;
        v.min_exact_ms = Some(38.0);
        v.relay_remote = Some(relay(4380));
        v.session_relays = vec![relay(4390)];
        v.own_relays = vec![relay(4390)];
        v.own_latch = Some(relay(4380));
        v.end_session(T);
        assert!(v.rtt.summary().is_none() && v.tcp_rtt.summary().is_none());
        assert_eq!((v.last_rtt_ns, v.exact_rtt_ns), (0, 0));
        assert!(v.min_exact_ms.is_none() && v.relay_remote.is_none());
        assert!(v.session_start.is_none() && v.own_latch.is_none());
        assert!(v.session_relays.is_empty() && v.own_relays.is_empty());
        // The session's relays stay known as its own for a while.
        assert_eq!(v.ended_relays, [(relay(4390), T)]);
        // A second session ending within the window adds its own; one
        // ending later drops those past the window.
        v.session_relays = vec![relay(4391)];
        v.end_session(T + SEC);
        assert_eq!(v.ended_relays, [(relay(4390), T), (relay(4391), T + SEC)]);
        v.session_relays = vec![relay(4392)];
        v.end_session(T + ENDED_RELAYS_NS + 2 * SEC);
        assert_eq!(
            v.ended_relays,
            [(relay(4392), T + ENDED_RELAYS_NS + 2 * SEC)]
        );
    }

    /// The `peer` row is written at a session's start, on a name change and
    /// every 30 s, not every poll.
    #[test]
    fn the_peer_row_is_written_only_when_due() {
        let mut v = PeerView::new(state(true, relay(4380)), 20);
        assert!(peer_row_due(&v, None, T), "new session");
        v.session_start = Some(T);
        v.persona = Some("Griefer".into());
        v.peer_row_ns = T;
        assert!(!peer_row_due(&v, Some("Griefer"), T + 500_000_000));
        assert!(!peer_row_due(&v, None, T + 500_000_000));
        assert!(peer_row_due(&v, Some("Griefer2"), T + 500_000_000));
        assert!(peer_row_due(&v, None, T + PEER_ROW_EVERY_NS));
    }

    /// Traffic at `pin`/`pout` packets/s over the 10 s before `T`.
    fn tr(pin: i128, pout: i128, stun: bool) -> Traffic {
        let mut t = Traffic {
            saw_req: stun,
            saw_reply: stun,
            ..Default::default()
        };
        for i in 0..(10 * pin) {
            t.rate_in.push(T - 10_000_000_000 + i * 1_000_000_000 / pin);
            t.pkts_in += 1;
            t.bytes_in += 129;
        }
        for i in 0..(10 * pout) {
            t.rate_out
                .push(T - 10_000_000_000 + i * 1_000_000_000 / pout);
            t.pkts_out += 1;
        }
        t
    }

    struct Rig {
        peers: HashMap<SteamId, PeerView>,
        by_endpoint: HashMap<SocketAddrV4, SteamId>,
        traffic: HashMap<SocketAddrV4, Traffic>,
        side: SteamSide,
        store: Store,
        dir: std::path::PathBuf,
        /// For [`Rig::players_step`].
        players: playerip::Matcher,
        left: LeftEndpoints,
        /// For [`Rig::wrapped`].
        unowned: Unowned,
    }

    impl Rig {
        fn new(tag: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("ds3sm-relay-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let store = Store::open(&dir.join("run.sqlite")).unwrap();
            Rig {
                peers: HashMap::new(),
                by_endpoint: HashMap::new(),
                traffic: HashMap::new(),
                side: SteamSide {
                    traffic: HashMap::new(),
                    rtt: HashMap::new(),
                    window: 20,
                },
                store,
                dir,
                players: playerip::Matcher::default(),
                left: LeftEndpoints::new(),
                unowned: Unowned::default(),
            }
        }

        /// One wrapped packet from `player` (a check when `cred` is set),
        /// forwarded by `relay(4379)`, handled as the relay header reading
        /// does, with [`LiveIps`] built from the peers as they are now.
        fn wrapped(
            &mut self,
            player: SocketAddrV4,
            cred: Option<crate::gturn::Cred>,
            t: i128,
        ) -> Option<SteamId> {
            self.wrapped_via(relay(4379), player, cred, t)
        }

        /// [`Rig::wrapped`] forwarded by `via`.
        fn wrapped_via(
            &mut self,
            via: SocketAddrV4,
            player: SocketAddrV4,
            cred: Option<crate::gturn::Cred>,
            t: i128,
        ) -> Option<SteamId> {
            let mut ips = LiveIps::default();
            ips.rebuild(&self.peers);
            on_wrapped(
                &mut self.players,
                &mut self.peers,
                &mut self.unowned,
                &ips,
                &self.store,
                WrappedPacket {
                    t_ns: t,
                    relay: via,
                    player,
                    size: 129,
                    cred,
                },
            )
            .unwrap()
        }

        /// The `player_wrapped` row keys written, each once, sorted.
        fn wrapped_keys(&self) -> Vec<(Option<i64>, String, i64)> {
            self.store
                .conn_for_tests()
                .prepare(
                    "SELECT DISTINCT steam_id, remote_ip, remote_port FROM traffic
                     WHERE role = 'player_wrapped' ORDER BY steam_id, remote_ip, remote_port",
                )
                .unwrap()
                .query_map([], |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?)))
                .unwrap()
                .collect::<std::result::Result<_, _>>()
                .unwrap()
        }

        /// Run the player-address step at `t` as the poll loop does, for
        /// the peers that are live.
        fn players_step(&mut self, t: i128) {
            let active: Vec<(SteamId, P2PState)> = self
                .peers
                .iter()
                .filter(|(_, v)| live(v))
                .map(|(id, v)| (*id, v.state.clone()))
                .collect();
            let lists = NetLists::default();
            let ctx = RelayCtx {
                detectors: Detectors::ALL,
                asn: None,
                geodb: None,
                geodb2: None,
                geo_labels: ("GeoIP", ""),
                home: None,
                lists: &lists,
                relay_cache: Default::default(),
            };
            update_players(
                &active,
                &mut self.peers,
                &mut self.by_endpoint,
                &mut self.left,
                &mut self.players,
                &self.side,
                &ctx,
                None,
                &self.store,
                t,
            )
            .unwrap();
        }

        /// Register live peers as the poll loop does, then run the relay step.
        fn step(&mut self, active: &[(SteamId, P2PState)], det: &str) {
            for (id, st) in active {
                self.peers
                    .entry(*id)
                    .or_insert_with(|| PeerView::new(st.clone(), 20))
                    .state = st.clone();
                if let Some(r) = st.remote {
                    self.by_endpoint.insert(r, *id);
                }
            }
            let ctx = RelayCtx {
                detectors: det.parse().unwrap(),
                asn: None,
                geodb: None,
                geodb2: None,
                geo_labels: ("GeoIP", ""),
                home: Some(LatLon {
                    lat: 48.86,
                    lon: 2.35,
                }),
                lists: &NetLists::default(),
                relay_cache: Default::default(),
            };
            update_relays(
                active,
                &mut self.peers,
                &mut self.by_endpoint,
                &mut self.traffic,
                &self.side,
                &ctx,
                &self.store,
                T,
            )
            .unwrap();
        }

        fn events(&self, kind: &str) -> Vec<String> {
            let mut q = self
                .store
                .conn_for_tests()
                .prepare("SELECT detail FROM event WHERE kind = ?1 ORDER BY rowid")
                .unwrap();
            q.query_map([kind], |r| r.get(0))
                .unwrap()
                .collect::<std::result::Result<_, _>>()
                .unwrap()
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// A host in a Valve relay site's /24 (not a real relay address).
    fn relay(port: u16) -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::new(205, 196, 6, 1), port)
    }

    #[test]
    fn e2_layout_attributes_the_wrapped_sibling_and_places_the_relay() {
        let mut r = Rig::new("e2");
        let id = SteamId(1);
        // Steam: "not relayed", remote = relay :4379 (sends + STUN replies).
        r.traffic.insert(relay(4379), tr(2, 33, true));
        // The other player's traffic, wrapped, from :4380 (not yet claimed).
        r.side.traffic.insert(relay(4380), tr(18, 2, false));
        r.step(&[(id, state(false, relay(4379)))], "F,P,A,L");

        let v = &r.peers[&id];
        assert_eq!(
            v.evidence,
            Evidence {
                flag: false,
                pattern: true,
                asn: None,
                list: true
            }
        );
        assert!(v.evidence.relayed(&Detectors::ALL));
        assert_eq!(v.relay_ip, Some(*relay(0).ip()));
        assert_eq!(v.relay_eps, vec![relay(4380)]);
        assert_eq!(r.by_endpoint.get(&relay(4380)), Some(&id));
        let g = v.relay_geo.as_ref().unwrap();
        assert_eq!(g.site.map(|p| p.code), Some("sea"));
        assert!(g.distance_km.unwrap() > 50.0); // Paris to the relay site
        assert_eq!(
            v.endpoints().collect::<Vec<_>>(),
            vec![relay(4379), relay(4380)]
        );
        assert_eq!(
            r.events("relay_attributed"),
            vec![format!("1 {}", relay(4380))]
        );
        assert_eq!(
            r.events("relay_evidence"),
            vec![format!(
                "1 F=0 P=1 A=? L=1 relayed=1 remote={}",
                relay(4379)
            )]
        );
        // A second identical poll logs nothing new.
        r.step(&[(id, state(false, relay(4379)))], "F,P,A,L");
        assert_eq!(r.events("relay_evidence").len(), 1);
        assert_eq!(r.events("relay_attributed").len(), 1);
    }

    #[test]
    fn pattern_alone_is_enough_when_it_is_the_only_detector() {
        let mut r = Rig::new("ponly");
        let id = SteamId(1);
        r.traffic.insert(relay(4379), tr(2, 33, true));
        r.side.traffic.insert(relay(4380), tr(18, 2, false));
        r.step(&[(id, state(false, relay(4379)))], "P");
        assert_eq!(r.peers[&id].relay_eps, vec![relay(4380)]);
        // With only F deciding, the same evidence isn't a relay.
        let mut r = Rig::new("fonly");
        r.traffic.insert(relay(4379), tr(2, 33, true));
        r.side.traffic.insert(relay(4380), tr(18, 2, false));
        r.step(&[(id, state(false, relay(4379)))], "F");
        assert!(r.peers[&id].relay_eps.is_empty());
        assert!(r.peers[&id].relay_ip.is_none());
    }

    /// Test 3b layout: Steam's remote on one relay host, the wrapped inbound
    /// on another host at the same site.
    #[test]
    fn e2_layout_across_two_relay_hosts() {
        let mut r = Rig::new("twohost");
        let id = SteamId(1);
        let other_host = SocketAddrV4::new(Ipv4Addr::new(205, 196, 6, 2), 4380);
        r.traffic.insert(relay(4379), tr(2, 33, true));
        r.side.traffic.insert(other_host, tr(18, 2, false));
        r.step(&[(id, state(false, relay(4379)))], "F,P,A,L");
        let v = &r.peers[&id];
        assert_eq!(v.evidence.letters(), "PL");
        assert_eq!(v.relay_eps, vec![other_host]);
        assert_eq!(v.relay_ip, Some(*relay(0).ip())); // the RTT-carrying host
        assert!(v.is_relay_endpoint(&relay(4379)) && v.is_relay_endpoint(&other_host));
        // P alone (no lists) finds it too.
        let mut r = Rig::new("twohost-p");
        r.traffic.insert(relay(4379), tr(2, 33, true));
        r.side.traffic.insert(other_host, tr(18, 2, false));
        r.step(&[(id, state(false, relay(4379)))], "P");
        assert_eq!(r.peers[&id].relay_eps, vec![other_host]);
    }

    /// A direct peer next to a relayed one: the direct peer's endpoint is
    /// never taken, and only the relayed peer gets relay endpoints.
    #[test]
    fn direct_peer_next_to_a_relayed_one() {
        let mut r = Rig::new("mixed");
        let lan = SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 15), 58864);
        r.traffic.insert(lan, tr(19, 37, true));
        r.traffic.insert(relay(4379), tr(2, 33, true));
        r.side.traffic.insert(relay(4380), tr(18, 2, false));
        r.step(
            &[
                (SteamId(1), state(false, lan)),
                (SteamId(2), state(false, relay(4379))),
            ],
            "F,P,A,L",
        );
        assert!(r.peers[&SteamId(1)].relay_eps.is_empty());
        assert_eq!(r.peers[&SteamId(2)].relay_eps, vec![relay(4380)]);
        assert_eq!(r.by_endpoint.get(&lan), Some(&SteamId(1)));
    }

    #[test]
    fn two_peers_on_one_relay_ip_share_nothing() {
        let mut r = Rig::new("two");
        r.traffic.insert(relay(4379), tr(2, 33, true));
        r.traffic.insert(relay(4381), tr(2, 33, true));
        r.side.traffic.insert(relay(4380), tr(36, 4, false));
        r.step(
            &[
                (SteamId(1), state(false, relay(4379))),
                (SteamId(2), state(false, relay(4381))),
            ],
            "F,P,A,L",
        );
        for id in [SteamId(1), SteamId(2)] {
            assert!(r.peers[&id].relay_eps.is_empty(), "{id}");
            assert!(r.peers[&id].evidence.relayed(&Detectors::ALL));
        }
        assert!(!r.by_endpoint.contains_key(&relay(4380)));
    }

    #[test]
    fn direct_lan_peer_is_not_a_relay() {
        let mut r = Rig::new("lan");
        let id = SteamId(1);
        let peer = SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 15), 58864);
        r.traffic.insert(peer, tr(19, 37, true));
        r.step(&[(id, state(false, peer))], "F,P,A,L");
        let v = &r.peers[&id];
        assert_eq!(v.evidence, Evidence::default());
        assert!(v.relay_ip.is_none() && v.relay_eps.is_empty() && v.relay_geo.is_none());
    }

    #[test]
    fn e1_layout_finds_the_relay_from_traffic() {
        let mut r = Rig::new("e1");
        let id = SteamId(1);
        // Steam: relayed, remote = a non-relay address (no packets go there).
        let public = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 20), 27015);
        r.side.traffic.insert(relay(4380), tr(23, 43, true));
        r.step(&[(id, state(true, public))], "F,P,A,L");
        let v = &r.peers[&id];
        assert_eq!(v.evidence.letters(), "F");
        assert_eq!(v.relay_ip, Some(*relay(0).ip()));
        assert_eq!(v.relay_eps, vec![relay(4380)]);
        // The relay is placed; the player's address isn't touched here.
        assert!(v.relay_geo.is_some());
        // Peer leaves: attribution removed and logged.
        r.step(&[], "F,P,A,L");
        assert!(r.peers[&id].relay_eps.is_empty());
        assert!(!r.by_endpoint.contains_key(&relay(4380)));
        assert_eq!(
            r.events("relay_unattributed"),
            vec![format!("1 {}", relay(4380))]
        );
    }

    const SEC: i128 = 1_000_000_000;

    /// A player's own stream, 25 packets/s from `from` over `[start, end)`,
    /// counted straight into its view.
    fn feed_own(v: &mut PeerView, from: SocketAddrV4, start: i128, end: i128) {
        let mut t = start;
        while t < end {
            v.wrapped_in.observe(from, 129, t);
            t += SEC / 25;
        }
    }

    /// Steam's remote for the one-sided player 1.
    fn one_sided_remote() -> SocketAddrV4 {
        pl(40, 27015)
    }

    /// A one-sided session: Steam's remote for player 1 is not a relay,
    /// ~2/s back against ~45/s out; its packets come back through
    /// `relay(4380)`, which also carries player 2's stream. Player 2's remote
    /// is `relay(4379)`.
    fn one_sided_rig(tag: &str, through_reader: bool) -> Rig {
        let mut r = Rig::new(tag);
        r.traffic.insert(one_sided_remote(), tr(2, 45, true));
        r.traffic.insert(relay(4379), tr(2, 33, true));
        r.side.traffic.insert(relay(4380), tr(50, 4, false));
        r.peers.insert(
            SteamId(1),
            PeerView::new(state(false, one_sided_remote()), 20),
        );
        if through_reader {
            let mut t = T - 9 * SEC;
            while t < T - SEC / 2 {
                let got = r.wrapped_via(relay(4380), pl(40, 50123), None, t);
                assert_eq!(got, Some(SteamId(1)));
                t += SEC / 25;
            }
        } else {
            let v = r.peers.get_mut(&SteamId(1)).unwrap();
            feed_own(v, pl(40, 50123), T - 9 * SEC, T - SEC / 2);
        }
        r
    }

    /// The `relay_evidence` lines of player `id`.
    fn evidence_lines(r: &Rig, id: u64) -> Vec<String> {
        r.events("relay_evidence")
            .into_iter()
            .filter(|l| l.starts_with(&format!("{id} ")))
            .collect()
    }

    #[test]
    fn one_sided_player_stays_relayed_while_another_comes_and_goes() {
        let mut r = one_sided_rig("onesided-flip", true);
        let (a, b) = (SteamId(1), SteamId(2));
        let alone = [(a, state(false, one_sided_remote()))];
        let both = [alone[0].clone(), (b, state(false, relay(4379)))];
        for active in [&alone[..], &both, &alone, &both, &alone] {
            if let Some(v) = r.peers.get_mut(&b) {
                v.state.active = false;
            }
            r.step(active, "F,P,A,L");
            let v = &r.peers[&a];
            assert!(v.own_remote && v.evidence.relayed(&Detectors::ALL));
            assert!(!v.remote_is_relay(&Detectors::ALL));
            // The relay host is the session's relay, never the player.
            assert_eq!(v.relay_ip, Some(*relay(0).ip()));
            if active.len() == 2 {
                // Two relayed players: the shared endpoint is nobody's.
                assert!(r.peers[&b].relay_eps.is_empty());
                assert!(r.peers[&b].evidence.relayed(&Detectors::ALL));
                assert_ne!(r.by_endpoint.get(&relay(4380)), Some(&b));
            }
        }
        assert_eq!(
            evidence_lines(&r, 1),
            vec![format!(
                "1 F=0 P=1 A=? L=0 relayed=1 remote={}",
                r.store.ep_text(one_sided_remote())
            )]
        );
        assert!(
            !r.events("relay_attributed")
                .iter()
                .any(|l| l.starts_with("2 "))
        );
    }

    #[test]
    fn a_dipping_direct_peer_gets_no_p_from_another_players_stream() {
        let d = SteamId(3);
        let pd = pl(50, 40000);
        for with_relayed in [false, true] {
            let mut r = one_sided_rig("onesided-dip", true);
            // The direct peer's inbound dipped under 5/s for a moment.
            r.traffic.insert(pd, tr(3, 30, true));
            let mut active = vec![
                (SteamId(1), state(false, one_sided_remote())),
                (d, state(false, pd)),
            ];
            if with_relayed {
                active.push((SteamId(2), state(false, relay(4379))));
            }
            r.step(&active, "F,P,A,L");
            let v = &r.peers[&d];
            assert!(!v.evidence.pattern && !v.own_remote, "{with_relayed}");
            assert!(!v.evidence.relayed(&Detectors::ALL));
            assert!(r.peers[&SteamId(1)].own_remote);
        }
    }

    #[test]
    fn an_address_two_players_claim_gives_no_exact_p() {
        let mut r = one_sided_rig("onesided-shared", false);
        let (a, c) = (SteamId(1), SteamId(3));
        // A second live player on the same address, its own stream too.
        let pc = pl(40, 27016);
        r.traffic.insert(pc, tr(2, 45, true));
        let mut vc = PeerView::new(state(false, pc), 20);
        feed_own(&mut vc, pl(40, 50125), T - 9 * SEC, T - SEC / 2);
        r.peers.insert(c, vc);
        // Packets on that address are credited to neither.
        assert_eq!(r.wrapped(pl(40, 50127), None, T - SEC), None);
        r.step(
            &[
                (a, state(false, one_sided_remote())),
                (c, state(false, pc)),
                (SteamId(2), state(false, relay(4379))),
            ],
            "F,P,A,L",
        );
        for id in [a, c] {
            let v = &r.peers[&id];
            assert!(!v.own_remote && !v.evidence.pattern, "{id}");
        }
    }

    #[test]
    fn a_stale_own_stream_gives_no_exact_p() {
        let mut r = one_sided_rig("onesided-stale", false);
        let a = SteamId(1);
        // The stream stopped 4 s ago (fresh for 3 s).
        let v = r.peers.get_mut(&a).unwrap();
        v.wrapped_in = WrappedStream::default();
        feed_own(v, pl(40, 50123), T - 12 * SEC, T - 4 * SEC);
        assert!(v.wrapped_in.reading(T).is_none());
        r.step(
            &[
                (a, state(false, one_sided_remote())),
                (SteamId(2), state(false, relay(4379))),
            ],
            "F,P,A,L",
        );
        let v = &r.peers[&a];
        assert!(!v.own_remote && !v.evidence.pattern);
    }

    /// Online: while a one-sided session ramped up, this PC's rate to
    /// Steam's remote hovered around the entry threshold (6.8, 10.2,
    /// 9.2, 7.2, 14.4/s) and P flipped six times in 16 s. Once fired, the
    /// exact case now holds: one evidence change, one attribution. A new
    /// remote releases it at once.
    #[test]
    fn a_one_sided_player_keeps_p_while_this_pcs_rate_hovers() {
        let mut r = one_sided_rig("onesided-hover", false);
        let a = SteamId(1);
        let alone = [(a, state(false, one_sided_remote()))];
        for (i, out) in [7, 11, 9, 7, 14, 7].into_iter().enumerate() {
            r.traffic.insert(one_sided_remote(), tr(2, out, true));
            r.step(&alone, "F,P,A,L");
            let v = &r.peers[&a];
            assert_eq!((v.own_remote, v.evidence.pattern), (i >= 1, i >= 1), "{i}");
            assert_eq!(v.own_latch, (i >= 1).then(one_sided_remote), "{i}");
        }
        assert_eq!(evidence_lines(&r, 1).len(), 2);
        assert_eq!(r.events("relay_attributed").len(), 1);
        assert!(r.events("relay_unattributed").is_empty());
        // Steam reports another remote port on the same host: the hold was
        // for the old remote, and the new one is below the entry rate.
        let moved = pl(40, 27016);
        r.traffic.insert(moved, tr(2, 7, true));
        r.step(&[(a, state(false, moved))], "F,P,A,L");
        let v = &r.peers[&a];
        assert!(!v.own_remote && !v.evidence.pattern && v.own_latch.is_none());
        // Back on the first remote at the same rate: not held any more.
        r.step(&alone, "F,P,A,L");
        assert!(!r.peers[&a].own_remote);
    }

    /// The hold lets go as soon as the player's packets come back on the
    /// remote itself (the session went direct), or their own stream stops.
    #[test]
    fn the_one_sided_hold_lets_go_on_a_path_change() {
        let a = SteamId(1);
        let alone = [(a, state(false, one_sided_remote()))];
        for direct in [true, false] {
            let mut r = one_sided_rig("onesided-release", false);
            r.step(&alone, "F,P,A,L");
            assert!(r.peers[&a].own_remote);
            if direct {
                r.traffic.insert(one_sided_remote(), tr(20, 7, true));
            } else {
                r.traffic.insert(one_sided_remote(), tr(2, 7, true));
                r.peers.get_mut(&a).unwrap().wrapped_in = WrappedStream::default();
            }
            r.step(&alone, "F,P,A,L");
            let v = &r.peers[&a];
            assert!(!v.own_remote && v.own_latch.is_none(), "{direct}");
        }
    }

    /// Online: two relayed players, each with its own session relay; when
    /// one left, its relay still carried its last packets in the rate
    /// window, and the player left alone was attributed it as well as its
    /// own for 6.6 s. A relay the packets tied to the departed session is
    /// now kept from the other player until the window has passed.
    #[test]
    fn a_departed_players_session_relay_goes_to_nobody_else() {
        let (a, b) = (SteamId(1), SteamId(2));
        let ra = SocketAddrV4::new(Ipv4Addr::new(205, 196, 6, 2), 4380);
        let rb = SocketAddrV4::new(Ipv4Addr::new(205, 196, 6, 3), 4380);
        for ended_ago in [SEC, ENDED_RELAYS_NS + SEC] {
            let mut r = Rig::new("departed-relay");
            r.traffic.insert(relay(4379), tr(2, 33, true));
            r.traffic.insert(relay(4381), tr(2, 33, true));
            r.side.traffic.insert(ra, tr(20, 2, false));
            r.side.traffic.insert(rb, tr(20, 2, false));
            let both = [
                (a, state(false, relay(4379))),
                (b, state(false, relay(4381))),
            ];
            r.step(&both, "F,P,A,L");
            // Two relayed players: the rate-based step attributes nothing.
            assert!(r.peers[&a].relay_eps.is_empty() && r.peers[&b].relay_eps.is_empty());
            r.peers.get_mut(&a).unwrap().session_relays = vec![ra];
            r.peers.get_mut(&b).unwrap().session_relays = vec![rb];
            // b's session ends, as the poll loop ends it.
            r.peers.get_mut(&b).unwrap().end_session(T - ended_ago);
            r.step(&both[..1], "F,P,A,L");
            let want = if ended_ago == SEC {
                vec![ra]
            } else {
                // Long gone: game-rate traffic there is nobody else's.
                vec![ra, rb]
            };
            assert_eq!(r.peers[&a].relay_eps, want, "{ended_ago}");
        }
        // A live player's session relay is never given to another either.
        let mut r = Rig::new("tied-relay");
        r.traffic.insert(relay(4379), tr(2, 33, true));
        r.side.traffic.insert(ra, tr(20, 2, false));
        r.side.traffic.insert(rb, tr(20, 2, false));
        let lan = SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 15), 58864);
        r.traffic.insert(lan, tr(19, 37, true));
        let mut vb = PeerView::new(state(false, lan), 20);
        vb.session_relays = vec![rb];
        r.peers.insert(b, vb);
        r.step(
            &[(a, state(false, relay(4379))), (b, state(false, lan))],
            "F,P,A,L",
        );
        assert_eq!(r.peers[&a].relay_eps, vec![ra]);
        // ...not even when the packets tie it to both: shared, it counts
        // for nobody (as in `own_session_relays`).
        r.peers.get_mut(&a).unwrap().session_relays = vec![rb];
        r.step(
            &[(a, state(false, relay(4379))), (b, state(false, lan))],
            "F,P,A,L",
        );
        assert_eq!(r.peers[&a].relay_eps, vec![ra]);
    }

    /// E1 mode (Steam's flag, remote not a relay): the picked relay host
    /// skips a relay endpoint tied to a departed player's session as well,
    /// and the timed rule does too.
    #[test]
    fn the_e1_pick_skips_a_departed_players_session_relay() {
        let (a, b) = (SteamId(1), SteamId(2));
        // a's remote is a non-relay address, as in E1.
        let public = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 20), 27015);
        let rb = SocketAddrV4::new(Ipv4Addr::new(205, 196, 6, 3), 4380);
        for ended_ago in [SEC, ENDED_RELAYS_NS + SEC] {
            let mut r = Rig::new("e1-departed");
            // b's relay carries the busier check traffic, a's the other.
            r.side.traffic.insert(rb, tr(30, 43, true));
            r.side.traffic.insert(relay(4380), tr(23, 43, true));
            let mut vb = PeerView::new(state(true, relay(4379)), 20);
            vb.session_relays = vec![rb];
            vb.end_session(T - ended_ago);
            r.peers.insert(b, vb);
            r.step(&[(a, state(true, public))], "F,P,A,L");
            let v = &r.peers[&a];
            let picked = if ended_ago == SEC { relay(4380) } else { rb };
            assert_eq!(v.relay_eps, vec![picked], "{ended_ago}");
            assert_eq!(v.relay_ip, Some(*picked.ip()), "{ended_ago}");
            assert_ne!(v.timed_relay, Some(rb), "{ended_ago}");
        }
    }

    #[test]
    fn wrapped_rate_from_counts_one_address_over_the_window() {
        let ip = *pl(40, 0).ip();
        let other = *pl(41, 0).ip();
        let mut w = WrappedStream::default();
        // Ports change; the address doesn't.
        for i in 0..200i128 {
            w.observe(
                pl(40, 50000 + (i % 3) as u16),
                129,
                T - 8 * SEC + i * SEC / 25,
            );
        }
        assert!(
            w.rate_from(ip, T)
                .is_some_and(|pps| pps >= relay::GAME_IN_PPS)
        );
        assert!(w.rate_from(other, T).is_none());
        // One packet from another address inside the window: neither counts.
        w.observe(pl(41, 50000), 129, T - 2 * SEC);
        assert!(w.rate_from(ip, T).is_none() && w.rate_from(other, T).is_none());
        // Back on the first address: counts once the window is past the switch.
        for i in 0..250i128 {
            w.observe(pl(40, 50000), 129, T + i * SEC / 25);
        }
        assert!(w.rate_from(ip, T + 3 * SEC).is_none());
        assert!(w.rate_from(ip, T + 9 * SEC).is_some());
        // Stale: nothing.
        assert!(w.rate_from(ip, T + 20 * SEC).is_none());
    }

    #[test]
    fn a_one_sided_relay_is_placed_from_the_session_relay_or_not_at_all() {
        let a = SteamId(1);
        let alone = [(a, state(false, one_sided_remote()))];
        // No session relay known: no relay place, never the player's.
        let mut r = one_sided_rig("onesided-noplace", false);
        r.step(&alone, "F,P,A,L");
        let v = &r.peers[&a];
        assert!(v.own_remote && v.relay_ip.is_none() && v.relay_geo.is_none());
        let relay_rows: i64 = r
            .store
            .conn_for_tests()
            .query_row(
                "SELECT COUNT(*) FROM geo WHERE subject = 'relay'",
                [],
                |x| x.get(0),
            )
            .unwrap();
        assert_eq!(relay_rows, 0);
        // A session relay on another host: that host is placed.
        let other_host = SocketAddrV4::new(Ipv4Addr::new(205, 196, 6, 2), 4380);
        r.peers.get_mut(&a).unwrap().session_relays = vec![other_host];
        r.step(&alone, "F,P,A,L");
        let v = &r.peers[&a];
        assert_eq!(v.relay_ip, Some(*other_host.ip()));
        assert_eq!(
            v.relay_geo.as_ref().unwrap().site.map(|p| p.code),
            Some("sea")
        );
        assert!(!v.is_relay_endpoint(&one_sided_remote()));
    }

    #[test]
    fn a_one_sided_players_address_logs_as_peer_and_keeps_its_link() {
        let mut r = one_sided_rig("onesided-link", true);
        let (a, b) = (SteamId(1), SteamId(2));
        let alone = [(a, state(false, one_sided_remote()))];
        let both = [alone[0].clone(), (b, state(false, relay(4379)))];
        for active in [&alone[..], &both, &alone, &both] {
            if let Some(v) = r.peers.get_mut(&b) {
                v.state.active = false;
            }
            r.step(active, "F,P,A,L");
            r.players_step(T);
            let l = r.peers[&a].player_link.unwrap();
            assert_eq!(l.source, Source::Steam);
            assert_eq!(l.ip, *one_sided_remote().ip());
        }
        assert_eq!(r.events("player_linked"), vec!["1 source=steam timing=0"]);
        let matcher = StunMatcher::new(StunConfig::default());
        log_traffic(
            &r.traffic,
            &r.side,
            &r.by_endpoint,
            &r.left,
            &r.peers,
            &matcher,
            &r.store,
            T,
        )
        .unwrap();
        let roles: Vec<String> = r
            .store
            .conn_for_tests()
            .prepare("SELECT DISTINCT role FROM traffic WHERE steam_id = 1 AND remote_port = 27015")
            .unwrap()
            .query_map([], |x| x.get(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(roles, vec!["peer"]);
    }

    /// The table's state for [`table_text_is_unchanged`]: a direct player, a
    /// relayed one, a blocked one whose path went unseen, and a connecting
    /// one; endpoints no session claims; status lines.
    fn golden_rig() -> (Rig, StunMatcher, Vec<String>) {
        golden_rig_in("golden")
    }

    /// [`golden_rig`] with a run file of its own (tests run in parallel).
    fn golden_rig_in(name: &str) -> (Rig, StunMatcher, Vec<String>) {
        let mut r = Rig::new(name);
        let direct = SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 15), 49202);
        let blocked = SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 50), 50000);
        let waiting = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 30), 27015);
        let player = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 9), 51609);
        let mut d = tr(19, 37, true);
        for i in 0..60 {
            d.jit_in.observe(
                160,
                T - 6_000_000_000 + i * 83_333_333 + (i % 2) * 4_000_000,
            );
        }
        r.traffic.insert(direct, d);
        r.traffic.insert(relay(4379), tr(2, 33, true));
        r.side.traffic.insert(relay(4380), tr(18, 2, false));
        let connecting = P2PState {
            active: false,
            connecting: true,
            ..state(false, waiting)
        };
        r.step(
            &[
                (SteamId(1), state(false, direct)),
                (SteamId(2), state(false, relay(4379))),
                (SteamId(3), state(false, blocked)),
                (SteamId(4), connecting),
            ],
            "F,P,A,L",
        );
        // Endpoints no session claims: a relay-like one and a stray one on
        // steam.exe, a matchmaking server on the game.
        let stray_relay = SocketAddrV4::new(Ipv4Addr::new(155, 133, 230, 52), 27021);
        r.side.traffic.insert(stray_relay, tr(20, 20, false));
        let mut rtt = Rolling::new(20);
        for x in [80.0, 82.0, 85.0] {
            rtt.push(x);
        }
        r.side.rtt.insert(stray_relay, rtt);
        let stray = SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 7), 40000);
        r.side.traffic.insert(stray, tr(12, 0, false));
        let mut mm = tr(1, 1, false);
        mm.max_gap_in_ns = 1_250_000_000;
        r.traffic
            .insert(SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 80), 50002), mm);

        let place = |c: &str, reg: &str, city: &str| GeoInfo {
            country: Some(c.into()),
            city: Some(city.into()),
            region: Some(reg.into()),
            country_name: None,
            region_name: None,
            location: None,
            accuracy_km: None,
        };
        let v = r.peers.get_mut(&SteamId(1)).unwrap();
        v.persona = Some("Ashen One".into());
        for x in [42.0, 45.0, 41.0, 50.0, 44.0] {
            v.rtt.push(x);
        }
        v.geo = Some(place("FR", "IDF", "Paris"));
        v.geo_alt = Some(place("DE", "BE", "Berlin"));
        v.distance_km = Some(400.0);
        v.bound_ms = Some(4.0);
        v.prior = Some(Prior {
            times_met: 3,
            last_seen_ns: T - 2 * 86_400_000_000_000,
            steam_names: vec!["Old Ashen".into(), "Ashen One".into()],
            char_names: vec!["Knight".into()],
            id_altered: None,
            note: None,
            tags: Vec::new(),
        });

        let v = r.peers.get_mut(&SteamId(2)).unwrap();
        v.persona = Some("Pilgrim".into());
        for x in [120.0, 125.0, 130.0] {
            v.rtt.push(x);
        }
        v.one_sided = Some(OneSided::TheirsDirect);
        v.player_link = Some(playerip::Link {
            ip: *player.ip(),
            source: Source::Wrapper,
        });
        // Set directly for the table (the rules would count no endpoint for
        // a timing link): the relay details show it.
        v.player_eps = vec![player];
        for i in 0..60 {
            v.wrapped_in.observe(
                player,
                161,
                T - 6_000_000_000 + i * 83_333_333 + (i % 3) * 2_000_000,
            );
        }

        let v = r.peers.get_mut(&SteamId(3)).unwrap();
        v.persona = Some("Griefer".into());
        v.blocked = true;
        v.hist_block = Some(BlockReason::Local {
            note: "invader".into(),
        });
        v.enforced = 2;
        v.unseen_since = Some(T - 10_000_000_000);
        v.net_kind = Some(NetKind::Vpn);
        v.shared_exit = Some(3);
        v.inflated = true;
        v.shared_remote = true;
        v.on_tcp = true;
        for x in [210.0, 215.0, 220.0] {
            v.rtt.push(x);
        }
        v.geo = Some(place("NL", "NH", "Amsterdam"));
        v.distance_km = Some(430.0);
        v.bound_ms = Some(4.3);
        #[cfg(feature = "game")]
        {
            v.game = GamePeer::invisible_for_tests(T - 30_000_000_000);
        }

        let v = r.peers.get_mut(&SteamId(4)).unwrap();
        v.blocked = true;
        for x in [3.0, 3.5] {
            v.rtt.push(x);
        }
        v.min_exact_ms = Some(3.0);
        v.geo = Some(place("US", "WA", "Seattle"));
        v.distance_km = Some(1000.0);
        v.bound_ms = Some(10.0);

        // Ten checks to the direct player, nine answered.
        let mut matcher = StunMatcher::new(StunConfig::default());
        for i in 0..10 {
            let t = T - 9_000_000_000 + i * 1_000_000_000;
            let d = |t_ns, dir, size| crate::stun::Datagram {
                t_ns,
                dir,
                remote: direct,
                size,
            };
            matcher.observe(&d(t, Direction::Send, 56));
            if i < 9 {
                matcher.observe(&d(t + 40_000_000, Direction::Recv, 68));
            }
        }

        let mut base: HashMap<ProbeTarget, Recent> = HashMap::new();
        for i in 0..5 {
            base.entry(ProbeTarget::Router)
                .or_default()
                .push(T - 5_000_000_000 + i * 1_000_000_000, Some(2.0 + i as f64));
        }
        let stall = Stall {
            at: T - 5_000_000_000,
            n: 2,
            verdict: Verdict::NotYou,
            active: true,
        };
        let status = status_lines(HomeSource::Config, &base, None, Some(&stall), T);
        (r, matcher, status)
    }

    /// The game reader's state for the golden table: one player in a slot
    /// with no Steam session, one whose ID doesn't read, and a blocked ID.
    #[cfg(feature = "game")]
    fn golden_game() -> GameHook {
        use crate::game::{Identity, PlayerData, SessionPlayer};
        let p = |slot, name: &str, id: Option<SteamId>, text: &str| SessionPlayer {
            slot,
            character_type: 0,
            team_type: 1,
            data: PlayerData {
                name: name.into(),
                steam_id: id,
                steam_id_text: text.into(),
                soul_level: 120,
                ..Default::default()
            },
            net_handle: None,
        };
        let mut g = crate::gameview::GameView::new();
        g.players = vec![
            p(2, "Wanderer", Some(SteamId(9)), "9"),
            p(3, "Hollow", None, "zz"),
        ];
        g.identities = vec![Identity::NoSteamSession, Identity::Unreadable];
        g.spoofed_blocked = vec![0];
        GameHook::for_tests(Some(g))
    }

    /// The live table's text, byte for byte, in each build tier.
    #[test]
    fn table_text_is_unchanged() {
        let (r, matcher, status) = golden_rig();
        let lists = NetLists::default();
        let ctx = RelayCtx {
            detectors: Detectors::ALL,
            asn: None,
            geodb: None,
            geodb2: None,
            geo_labels: ("GeoLite2", "DB-IP"),
            home: Some(LatLon {
                lat: 48.86,
                lon: 2.35,
            }),
            lists: &lists,
            relay_cache: Default::default(),
        };
        #[cfg(feature = "game")]
        let game = golden_game();
        #[cfg(not(feature = "game"))]
        let game = GameHook;
        let owners = SharedCopies::for_tests(crate::lender::Owners::new(true));
        let ids = [SteamId(1), SteamId(2), SteamId(3), SteamId(4)];
        let snap = snapshot(
            &r.peers,
            &ids,
            &r.traffic,
            &r.side,
            &r.by_endpoint,
            &LeftEndpoints::new(),
            &matcher,
            &ctx,
            true,
            None,
            "on",
            &game,
            &owners,
            status,
            T,
        );
        assert_eq!(render(&snap), format!("\x1b[2J\x1b[H{GOLDEN}"));
    }

    /// A session paired with a slot by timing shows that slot's character
    /// with the mark, and the legend gains the mark's line (only then).
    #[cfg(feature = "game")]
    #[test]
    fn a_paired_row_shows_the_character_with_the_mark() {
        let (r, matcher, status) = golden_rig_in("golden-paired");
        let lists = NetLists::default();
        let ctx = RelayCtx {
            detectors: Detectors::ALL,
            asn: None,
            geodb: None,
            geodb2: None,
            geo_labels: ("GeoLite2", "DB-IP"),
            home: None,
            lists: &lists,
            relay_cache: Default::default(),
        };
        let game = golden_game();
        let ids = [SteamId(1), SteamId(2), SteamId(3), SteamId(4)];
        let mut snap = snapshot(
            &r.peers,
            &ids,
            &r.traffic,
            &r.side,
            &r.by_endpoint,
            &LeftEndpoints::new(),
            &matcher,
            &ctx,
            true,
            None,
            "on",
            &game,
            &SharedCopies::for_tests(crate::lender::Owners::new(true)),
            status,
            T,
        );
        assert!(!render(&snap).contains(crate::gameview::PAIRED_LEGEND));
        let mut p = snap.game_rows[0].player.clone();
        p.data.name = "Modded".into();
        snap.peers[0].character = crate::view::CharState::Paired(p);
        let text = render(&snap);
        assert!(text.contains(crate::gameview::PAIRED_LEGEND));
        let row = text
            .lines()
            .find(|l| l.starts_with(&ids_text(snap.peers[0].steam_id)))
            .unwrap();
        assert!(row.contains("~Modded SL120 host "), "{row}");
        assert!(!text.contains(crate::gameview::ALTERED_LEGEND));
    }

    /// A session matched to a slot by the game's connection list while the
    /// slot reports another ID shows that slot's character with the altered
    /// mark, and the legend gains that mark's line (only then).
    #[cfg(feature = "game")]
    #[test]
    fn an_altered_row_shows_the_character_with_its_mark() {
        let (r, matcher, status) = golden_rig_in("golden-altered");
        let lists = NetLists::default();
        let ctx = RelayCtx {
            detectors: Detectors::ALL,
            asn: None,
            geodb: None,
            geodb2: None,
            geo_labels: ("GeoLite2", "DB-IP"),
            home: None,
            lists: &lists,
            relay_cache: Default::default(),
        };
        let game = golden_game();
        let ids = [SteamId(1), SteamId(2), SteamId(3), SteamId(4)];
        let mut snap = snapshot(
            &r.peers,
            &ids,
            &r.traffic,
            &r.side,
            &r.by_endpoint,
            &LeftEndpoints::new(),
            &matcher,
            &ctx,
            true,
            None,
            "on",
            &game,
            &SharedCopies::for_tests(crate::lender::Owners::new(true)),
            status,
            T,
        );
        assert!(!render(&snap).contains(crate::gameview::ALTERED_LEGEND));
        let mut p = snap.game_rows[0].player.clone();
        p.data.name = "Modded".into();
        snap.peers[0].character = crate::view::CharState::Altered(p);
        let text = render(&snap);
        assert!(text.contains(crate::gameview::ALTERED_LEGEND));
        assert!(!text.contains(crate::gameview::PAIRED_LEGEND));
        let row = text
            .lines()
            .find(|l| l.starts_with(&ids_text(snap.peers[0].steam_id)))
            .unwrap();
        assert!(row.contains("!Modded SL120 host "), "{row}");
    }

    /// A player in the game's connection list with no Steam session yet
    /// gets an `N` row: Steam ID, name (or `-`), `Connecting...`, and `-`
    /// in every other column; none while there is nothing to show.
    #[cfg(feature = "game")]
    #[test]
    fn a_connection_list_player_without_a_session_gets_an_n_row() {
        let early = |name: Option<&str>| Who {
            steam_id: SteamId(76561198000000301),
            name: name.map(str::to_string),
        };
        let mut snap = Snapshot {
            phase: Phase::Running,
            conn_rows: vec![early(Some("Arriving")), early(None)],
            ..Default::default()
        };
        let text = render(&snap);
        assert!(text.contains("st N = in the game's connection list, no Steam session yet"));
        assert!(!text.contains("(no active P2P sessions)"));
        let rows: Vec<&str> = text
            .lines()
            .filter(|l| l.starts_with("76561198000000301"))
            .collect();
        assert_eq!(rows.len(), 2);
        for (row, name) in rows.iter().zip(["Arriving", "-"]) {
            let cols: Vec<&str> = row.split_whitespace().collect();
            assert_eq!(
                cols[..4],
                ["76561198000000301", name, "Connecting...", "N"],
                "{row}"
            );
            // relay, via, then the fourteen telemetry and place columns.
            assert_eq!(cols.len(), 4 + 16, "{row}");
            assert!(cols[4..].iter().all(|c| *c == "-"), "{row}");
        }
        snap.conn_rows.clear();
        assert!(render(&snap).contains("(no active P2P sessions)"));
    }

    #[cfg(feature = "game")]
    fn ids_text(id: SteamId) -> String {
        format!("{:<17} ", id.to_string())
    }

    /// The phases a front end sees print as the command line always did.
    #[test]
    fn phases_print_the_old_messages() {
        let phase = |phase| Snapshot {
            phase,
            ..Default::default()
        };
        assert_eq!(
            render(&phase(Phase::WaitingForGame)),
            format!("waiting for {} ...\n", win::DS3_EXE)
        );
        assert_eq!(
            render(&phase(Phase::GameExited)),
            format!("{} exited; stopping.\n", win::DS3_EXE)
        );
    }

    /// Steam's block list is read every 5 s while a temporary block is
    /// tracked (a Steam block or unblock is coming), 30 s otherwise.
    #[test]
    fn steam_blocks_are_read_faster_while_a_temporary_block_is_tracked() {
        assert_eq!(blocked_refresh_every(true), Duration::from_secs(5));
        assert_eq!(blocked_refresh_every(false), Duration::from_secs(30));
    }

    /// Steam's block list is named a few accounts per table, and the shared
    /// list is made again only when something changed.
    #[test]
    fn the_steam_block_list_is_named_a_few_accounts_at_a_time() {
        let blocked: HashSet<SteamId> = (1..=20).map(SteamId).collect();
        let mut names = SteamBlockNames::default();
        let mut asked = 0;
        names.refresh(&blocked, |id| {
            asked += 1;
            Some(format!("n{}", id.0))
        });
        assert_eq!(asked, BLOCK_NAME_ASKS);
        assert_eq!(names.shown.len(), 20);
        assert!(
            names
                .shown
                .windows(2)
                .all(|w| w[0].steam_id < w[1].steam_id)
        );
        assert_eq!(names.shown.iter().filter(|w| w.name.is_some()).count(), 8);
        names.refresh(&blocked, |id| Some(format!("n{}", id.0)));
        names.refresh(&blocked, |id| Some(format!("n{}", id.0)));
        assert!(names.shown.iter().all(|w| w.name.is_some()));
        // Nothing new: the shared list is not made again.
        let before = Arc::clone(&names.shown);
        names.refresh(&blocked, |_| unreachable!("every name is known"));
        assert!(Arc::ptr_eq(&before, &names.shown));
        // An unblock on Steam leaves the list.
        let fewer: HashSet<SteamId> = (1..=19).map(SteamId).collect();
        names.refresh(&fewer, |_| None);
        assert_eq!(names.shown.len(), 19);
    }

    /// Accounts Steam never names don't take every ask: each unnamed
    /// account gets its turn, and the round starts again once all had one.
    #[test]
    fn unnamed_blocked_accounts_take_turns() {
        let blocked: HashSet<SteamId> = (1..=20).map(SteamId).collect();
        // Steam never names 1-10; it names 11-20 when asked.
        let named = |id: SteamId| (id.0 > 10).then(|| format!("n{}", id.0));
        let mut names = SteamBlockNames::default();
        let mut asked: Vec<SteamId> = Vec::new();
        for _ in 0..3 {
            names.refresh(&blocked, |id| {
                asked.push(id);
                named(id)
            });
        }
        // Three tables of 8 asks: all 20 accounts asked, none twice.
        assert_eq!(asked.len(), 20);
        let once: HashSet<SteamId> = asked.iter().copied().collect();
        assert_eq!(once, blocked);
        assert!(
            names
                .shown
                .iter()
                .all(|w| w.name.is_some() == (w.steam_id.0 > 10))
        );
        // A new round: the unnamed accounts are asked again, 8 at a time.
        asked.clear();
        names.refresh(&blocked, |id| {
            asked.push(id);
            named(id)
        });
        assert_eq!(asked.len(), BLOCK_NAME_ASKS);
        assert!(asked.iter().all(|id| id.0 <= 10));
        names.refresh(&blocked, |id| {
            asked.push(id);
            named(id)
        });
        assert_eq!(asked.len(), 10);
        let once: HashSet<SteamId> = asked.iter().copied().collect();
        assert_eq!(once.len(), 10);
    }

    /// The game's block list in a snapshot is copied again only when it
    /// changed.
    #[test]
    fn an_unchanged_set_keeps_its_shared_copy() {
        let mut shown: Option<Arc<HashSet<SteamId>>> = None;
        assert!(share_unchanged(&mut shown, None).is_none());
        let a: HashSet<SteamId> = [SteamId(1), SteamId(2)].into();
        let first = share_unchanged(&mut shown, Some(&a)).unwrap();
        let same: HashSet<SteamId> = [SteamId(2), SteamId(1)].into();
        let again = share_unchanged(&mut shown, Some(&same)).unwrap();
        assert!(Arc::ptr_eq(&first, &again));
        let b: HashSet<SteamId> = [SteamId(1)].into();
        let changed = share_unchanged(&mut shown, Some(&b)).unwrap();
        assert!(!Arc::ptr_eq(&first, &changed) && *changed == b);
        assert!(share_unchanged(&mut shown, None).is_none());
    }

    /// A player's avatar is asked for until Steam has it, kept while they
    /// are in the session, and no longer asked for after the last try.
    #[test]
    fn avatars_are_asked_for_until_steam_has_them() {
        let image = || AvatarImage {
            width: 1,
            height: 1,
            rgba: vec![0; 4],
        };
        let (a, b) = (SteamId(1), SteamId(2));
        let mut avatars = Avatars::default();
        let mut asked = Vec::new();
        // Steam has A's picture on the second ask, B's never.
        for round in 0..AVATAR_TRIES + 5 {
            avatars.refresh(&[a, b], |id| {
                asked.push(id);
                (id == a && round == 1).then(image)
            });
        }
        assert_eq!(asked.iter().filter(|id| **id == a).count(), 2);
        assert_eq!(
            asked.iter().filter(|id| **id == b).count(),
            AVATAR_TRIES as usize
        );
        assert!(avatars.got.contains_key(&a) && !avatars.got.contains_key(&b));
        // A leaves: the picture goes with them, and B may be asked afresh
        // if they come back.
        avatars.refresh(&[], |_| None);
        assert!(avatars.got.is_empty() && avatars.tries.is_empty());
    }

    /// Block-list commands without the player history are logged once each
    /// and dropped; the others are handed back to the loop, in order,
    /// unlogged (the loop logs them).
    #[test]
    fn unhandled_commands_are_logged() {
        let r = Rig::new("commands");
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(Command::Block(SteamId(7))).unwrap();
        tx.send(Command::ThoroughCheck).unwrap();
        tx.send(Command::ClearBlockedMe).unwrap();
        let rest = drain_commands(Some(&rx), None, &r.store, T).unwrap();
        assert_eq!(rest, vec![Command::ThoroughCheck, Command::ClearBlockedMe]);
        assert!(
            drain_commands(Some(&rx), None, &r.store, T)
                .unwrap()
                .is_empty()
        );
        assert!(drain_commands(None, None, &r.store, T).unwrap().is_empty());
        assert_eq!(r.events("command_unhandled"), vec!["block 7".to_string()]);
    }

    /// With the player history, `Block` and `Unblock` change ds3sm's list at
    /// once; `Leave` goes back to the loop.
    #[test]
    fn block_commands_change_the_local_list() {
        let r = Rig::new("block-commands");
        let mut h = History::open(&r.dir.join("players.sqlite")).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(Command::Block(SteamId(7))).unwrap();
        tx.send(Command::Leave).unwrap();
        let rest = drain_commands(Some(&rx), Some(&mut h), &r.store, T).unwrap();
        assert_eq!(rest, vec![Command::Leave]);
        assert!(h.block_reason(SteamId(7)).is_some());
        tx.send(Command::Unblock(SteamId(7))).unwrap();
        drain_commands(Some(&rx), Some(&mut h), &r.store, T).unwrap();
        assert!(h.block_reason(SteamId(7)).is_none());
        assert_eq!(r.events("command"), vec!["block 7", "unblock 7"]);
        assert!(r.events("command_unhandled").is_empty());
    }

    /// Game traffic counts only while the session is active and the rate
    /// stays at game level; a dip starts the wait over.
    #[test]
    fn game_traffic_needs_a_sustained_game_rate() {
        let s = 1_000_000_000;
        assert_eq!(game_traffic_step(None, true, 20.0, s), Some(s));
        assert_eq!(game_traffic_step(Some(s), true, 9.0, 2 * s), Some(s));
        assert_eq!(game_traffic_step(Some(s), true, 3.0, 2 * s), None, "a dip");
        assert_eq!(
            game_traffic_step(Some(s), false, 20.0, 2 * s),
            None,
            "not active"
        );
    }

    #[test]
    fn a_slot_seen_once_counts_for_the_session() {
        assert_eq!(merge_slot(None, None), None);
        assert_eq!(merge_slot(None, Some(false)), Some(false));
        assert_eq!(merge_slot(Some(false), Some(true)), Some(true));
        assert_eq!(merge_slot(Some(true), Some(false)), Some(true));
        assert_eq!(merge_slot(Some(true), None), Some(true));
        assert_eq!(merge_slot(Some(false), None), Some(false));
    }

    /// Block-back blocks through the normal decision, after every real
    /// reason: the alert names a real reason first; clearing the set frees
    /// the player, offline too.
    #[test]
    fn block_back_is_the_last_reason() {
        let mut r = Rig::new("block-back");
        let own = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 9), 51609);
        r.step(&[(SteamId(1), state(false, own))], "F,P,A,L");
        let lists = NetLists::default();
        let ctx = RelayCtx {
            detectors: Detectors::ALL,
            asn: None,
            geodb: None,
            geodb2: None,
            geo_labels: ("GeoIP", ""),
            home: None,
            lists: &lists,
            relay_cache: Default::default(),
        };
        let back = HashMap::from([(SteamId(1), 3u32)]);
        let step = |r: &mut Rig, live: &[SteamId], steam: bool, back: &HashMap<SteamId, u32>| {
            update_blocks(
                &live.iter().copied().collect(),
                &mut r.peers,
                |_| steam,
                None,
                None,
                back,
                &ctx,
                &r.store,
                T,
            )
            .unwrap();
        };
        #[cfg(feature = "game")]
        let game = GameHook::for_tests(None);
        #[cfg(not(feature = "game"))]
        let game = GameHook;
        let owners = SharedCopies::for_tests(crate::lender::Owners::new(true));
        let text = |r: &Rig| -> String {
            let v = &r.peers[&SteamId(1)];
            let list = alerts(&[(SteamId(1), v)], &ctx, &game, &owners, T);
            list.iter().map(alert_text).collect()
        };
        step(&mut r, &[SteamId(1)], false, &back);
        assert!(r.peers[&SteamId(1)].blocked);
        assert!(
            text(&r).contains(
                "BLOCKED ?: probably blocked you (3 short failed sessions), so blocked back for this run"
            ),
            "{}",
            text(&r)
        );
        // Steam's block wins in the alert.
        step(&mut r, &[SteamId(1)], true, &back);
        assert!(text(&r).contains("you blocked this player on Steam"));
        // Cleared while offline: unblocked.
        step(&mut r, &[], false, &HashMap::new());
        assert!(!r.peers[&SteamId(1)].blocked);
        assert_eq!(r.events("block_back"), vec!["1 1", "1 0"]);
        assert_eq!(r.events("blocked_by_me"), vec!["1 1", "1 0"]);
    }

    #[test]
    fn probably_blocked_you_is_worded_with_care() {
        let who = Who {
            steam_id: SteamId(5),
            name: Some("Hollow".into()),
        };
        let a = |blocked_back| {
            alert_text(&Alert::ProbablyBlockedYou {
                who: who.clone(),
                attempts: 2,
                blocked_back,
            })
        };
        assert_eq!(
            a(true),
            "PROBABLY BLOCKED YOU Hollow: 2 sessions in a row ended within seconds with no game data \
             (likely a block on their side, possibly a bad connection); blocked back by firewall for \
             the rest of this run (not a Steam block; the game may keep retrying until you block \
             them on Steam: `ds3sm-cli block temp <name>` opens their profile and reminds you to \
             unblock later)\n"
        );
        assert!(a(false).ends_with(
            "; the game may keep retrying until you block them on Steam: \
             `ds3sm-cli block temp <name>` opens their profile and reminds you to unblock later\n"
        ));
    }

    /// A session counts as ended from this side while the player is blocked,
    /// during a leave, and for `UNBLOCK_GRACE_NS` after an unblock.
    #[test]
    fn a_recent_unblock_still_counts_as_cut_by_us() {
        let relay = SocketAddrV4::new(Ipv4Addr::new(162, 254, 193, 102), 4379);
        let mut v = PeerView::new(state(true, relay), 20);
        assert!(!cut_by_us(&v, false, T));
        assert!(cut_by_us(&v, true, T));
        v.blocked = true;
        assert!(cut_by_us(&v, false, T));
        v.blocked = false;
        v.unblocked_ns = Some(T);
        assert!(cut_by_us(&v, false, T + UNBLOCK_GRACE_NS - 1));
        assert!(!cut_by_us(&v, false, T + UNBLOCK_GRACE_NS));
    }

    /// The check's candidates: relays on 3478 that answered, busiest first,
    /// each address once; nothing else.
    #[test]
    fn stun_relays_are_answering_valve_relays_on_3478() {
        let mut r = Rig::new("stun-relays");
        let a = SocketAddrV4::new(Ipv4Addr::new(155, 133, 230, 34), baseline::STUN_PORT);
        let b = SocketAddrV4::new(Ipv4Addr::new(205, 196, 6, 1), baseline::STUN_PORT);
        let silent = SocketAddrV4::new(Ipv4Addr::new(162, 254, 195, 1), baseline::STUN_PORT);
        let player = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 9), baseline::STUN_PORT);
        let with = |n: u64| Traffic {
            pkts_in: n,
            ..Default::default()
        };
        r.side.traffic.insert(a, with(5));
        r.traffic.insert(b, with(9));
        r.side.traffic.insert(silent, with(0));
        r.side.traffic.insert(player, with(50));
        r.side.traffic.insert(relay(4380), with(70));
        assert_eq!(stun_relays(&r.traffic, &r.side), vec![*b.ip(), *a.ip()]);
        // The baseline's relay: the busiest of the same candidates.
        assert_eq!(steam_stun_relay(&r.traffic, &r.side), Some(*b.ip()));
        r.side.traffic.insert(a, with(12));
        assert_eq!(steam_stun_relay(&r.traffic, &r.side), Some(*a.ip()));
    }

    /// A block made while the player is connected waits for the session's
    /// end: marked blocked and shown, logged once, and from the next
    /// session on a block like any other. One made before the connect, or
    /// an address blocked earlier and recognised late, never waits.
    #[test]
    fn a_block_made_during_the_session_waits_for_its_end() {
        let mut r = Rig::new("block-wait");
        let own = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 9), 51609);
        let other = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 77), 51609);
        let (a, b) = (SteamId(1), SteamId(2));
        r.step(
            &[(a, state(false, own)), (b, state(false, other))],
            "F,P,A,L",
        );
        let mut h = History::open(&r.dir.join("players.sqlite")).unwrap();
        let x = ExitIndex::open(&r.dir.join("exit_index.sqlite")).unwrap();
        // B's address was blocked before the session started.
        h.add_ip_block(&x.ip_hash(*other.ip()), "", T - SEC)
            .unwrap();
        let lists = NetLists::default();
        let ctx = RelayCtx {
            detectors: Detectors::ALL,
            asn: None,
            geodb: None,
            geodb2: None,
            geo_labels: ("GeoIP", ""),
            home: None,
            lists: &lists,
            relay_cache: Default::default(),
        };
        let step = |r: &mut Rig, h: &History, live: &[SteamId], steam: &[SteamId], t: i128| {
            for id in live {
                let v = r.peers.get_mut(id).unwrap();
                v.session_start.get_or_insert(t);
            }
            update_blocks(
                &live.iter().copied().collect(),
                &mut r.peers,
                |id| steam.contains(&id),
                Some(h),
                Some(&x),
                &HashMap::new(),
                &ctx,
                &r.store,
                t,
            )
            .unwrap();
        };
        let waits = |r: &Rig, id: SteamId| r.peers[&id].block_wait.waiting();
        // First decision of the session: nobody is on the list; B's old
        // address block applies at once.
        step(&mut r, &h, &[a, b], &[], T);
        assert!(!r.peers[&a].blocked);
        assert!(r.peers[&b].blocked && !waits(&r, b));
        // A is put on the list 5 s into the session: blocked, but waiting.
        h.add_block(a, "", T + 5 * SEC).unwrap();
        step(&mut r, &h, &[a, b], &[], T + 5 * SEC);
        assert!(r.peers[&a].blocked && waits(&r, a));
        assert!(!r.peers[&a].block_wait.holds_game_refresh());
        // A Steam block on top changes nothing, but now holds the game's
        // refresh.
        step(&mut r, &h, &[a, b], &[a], T + 6 * SEC);
        assert!(waits(&r, a) && r.peers[&a].block_wait.holds_game_refresh());
        // The alert says so, and names no rules.
        #[cfg(feature = "game")]
        let game = GameHook::for_tests(None);
        #[cfg(not(feature = "game"))]
        let game = GameHook;
        let owners = SharedCopies::for_tests(crate::lender::Owners::new(true));
        let text: String = alerts(&[(a, &r.peers[&a])], &ctx, &game, &owners, T + 6 * SEC)
            .iter()
            .map(alert_text)
            .collect();
        assert!(
            text.contains("blocked while connected, so it applies once this session"),
            "{text}"
        );
        // The session ends: nothing waits any more.
        r.peers.get_mut(&a).unwrap().end_session(T + 9 * SEC);
        step(&mut r, &h, &[b], &[a], T + 9 * SEC);
        assert!(r.peers[&a].blocked && !waits(&r, a));
        // A connects again: enforced from the first decision.
        step(&mut r, &h, &[a, b], &[a], T + 20 * SEC);
        assert!(r.peers[&a].blocked && !waits(&r, a));
        assert_eq!(r.events("block_waiting"), vec!["1 1", "1 0"]);
    }

    /// The block decision: an address block matches the player's
    /// address, never a relay's; a blocked linked account blocks the group;
    /// unblocking frees an offline player too. Each address is hashed once.
    #[test]
    fn update_blocks_by_address_and_link() {
        let mut r = Rig::new("update-blocks");
        let own = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 9), 51609);
        // Player 1: direct, on its own address. Player 2: relayed, Steam's
        // remote is a Valve relay endpoint.
        r.step(
            &[
                (SteamId(1), state(false, own)),
                (SteamId(2), state(true, relay(4379))),
            ],
            "F,P,A,L",
        );
        let mut h = History::open(&r.dir.join("players.sqlite")).unwrap();
        let x = ExitIndex::open(&r.dir.join("exit_index.sqlite")).unwrap();
        // Both addresses blocked: only the player's own can match.
        h.add_ip_block(&x.ip_hash(*own.ip()), "", T).unwrap();
        h.add_ip_block(&x.ip_hash(*relay(4379).ip()), "", T)
            .unwrap();
        let lists = NetLists::default();
        let ctx = RelayCtx {
            detectors: Detectors::ALL,
            asn: None,
            geodb: None,
            geodb2: None,
            geo_labels: ("GeoIP", ""),
            home: None,
            lists: &lists,
            relay_cache: Default::default(),
        };
        let live = [SteamId(1), SteamId(2)];
        let step = |r: &mut Rig, h: &History, live: &[SteamId]| {
            update_blocks(
                &live.iter().copied().collect(),
                &mut r.peers,
                |_| false,
                Some(h),
                Some(&x),
                &HashMap::new(),
                &ctx,
                &r.store,
                T,
            )
            .unwrap();
        };
        step(&mut r, &h, &live);
        let v1 = &r.peers[&SteamId(1)];
        assert!(v1.blocked);
        assert_eq!(v1.hist_block, Some(BlockReason::Ip));
        assert_eq!(v1.addr_hashes.len(), 1);
        let v2 = &r.peers[&SteamId(2)];
        assert!(!v2.blocked, "a relay address never matches");
        assert!(v2.addr_hashes.is_empty());
        // Hashed once: a second poll adds nothing.
        step(&mut r, &h, &live);
        assert_eq!(r.peers[&SteamId(1)].addr_hashes.len(), 1);
        // Player 2 linked to a blocked account (not live).
        h.link(SteamId(2), SteamId(3), history::LinkSource::Confirmed)
            .unwrap();
        h.add_block(SteamId(3), "", T).unwrap();
        step(&mut r, &h, &live);
        assert_eq!(
            r.peers[&SteamId(2)].hist_block,
            Some(BlockReason::Group { via: SteamId(3) })
        );
        // The address block goes; player 1 is freed even after leaving.
        h.remove_ip_block(&x.ip_hash(*own.ip())).unwrap();
        step(&mut r, &h, &[SteamId(2)]);
        assert!(!r.peers[&SteamId(1)].blocked);
        assert_eq!(
            r.events("local_block"),
            vec!["1 address", "2 group:3", "1 0"]
        );
        // The alert names the reason.
        #[cfg(feature = "game")]
        let game = GameHook::for_tests(None);
        #[cfg(not(feature = "game"))]
        let game = GameHook;
        let owners = SharedCopies::for_tests(crate::lender::Owners::new(true));
        let v2 = &r.peers[&SteamId(2)];
        let list = alerts(&[(SteamId(2), v2)], &ctx, &game, &owners, T);
        let text: String = list.iter().map(alert_text).collect();
        assert!(
            text.contains("BLOCKED ?: linked to 3 on your ds3sm block list (one person)"),
            "{text}"
        );
    }

    #[test]
    fn new_block_reasons_have_their_own_wording() {
        let who = Who {
            steam_id: SteamId(5),
            name: Some("Hollow".into()),
        };
        let text = |by| {
            alert_text(&Alert::Blocked {
                who: who.clone(),
                by,
                rules: 0,
                waiting: false,
            })
        };
        assert_eq!(
            text(BlockedBy::Linked {
                via: SteamId(6),
                lender: true
            }),
            "BLOCKED Hollow: linked through a shared lender to 6 on your ds3sm block list; no path to block yet (or enforcement off)\n"
        );
        assert_eq!(
            text(BlockedBy::Address),
            "BLOCKED Hollow: plays from an address you blocked; no path to block yet (or enforcement off)\n"
        );
        // A lent copy: the lender's name, else its ID; marked when known
        // only from an earlier run.
        for (name, remembered, by) in [
            (Some("Lender"), false, "Lender"),
            (None, false, "6"),
            (Some("Lender"), true, "Lender (remembered)"),
            (None, true, "6 (remembered)"),
        ] {
            let lender = Who {
                steam_id: SteamId(6),
                name: name.map(str::to_string),
            };
            assert_eq!(
                alert_text(&Alert::SharedCopy {
                    who: who.clone(),
                    lender,
                    remembered
                }),
                format!("Hollow: playing a copy shared by {by}\n")
            );
        }
    }

    #[cfg(feature = "game")]
    const GOLDEN: &str = concat!(
        "DS3SessionManager - passive monitor (Ctrl+C to stop); relay header reading: on\n",
        "RTT/jit/pps/nrep = measured (ETW); player/relay_loc/km/bound/infl = estimated (GeoIP); '-' = unknown\n",
        "sd/ipdv = RTT variation; jit = RFC 3550 jitter of the player's 12 Hz inbound stream (ms)\n",
        "player = the player's own rough location; relay_loc = the Valve relay in use; km/bound/infl are to the player\n",
        "char = the player's character from the game (name, soul level, team); st G = in the game with no Steam session; st L = leaving the world; st N = in the game's connection list, no Steam session yet\n",
        "\n",
        "home: from ds3sm.toml (exact)\n",
        "your connection (last 30 s): router 4 ms (lost 0/5)\n",
        "!! 2 players stalled at once (5 s ago): your router and Steam's relay answered normally: likely not your connection (a shared Steam path or the players)\n",
        "\n",
        "steam_id          name             char                     st  relay via    last    med    p95     sd   ipdv   jit nrep%  pps_in pps_out player                 relay_loc          km  bound  infl\n",
        "1                 Ashen One        -                        A   no    -      44.0   44.0   49.0    3.1    5.5   5.6    10      19      37 FR-IDF geo?            -                 400    4.0  11.0\n",
        "2                 Pilgrim          -                        A   yes*  PL    130.0  125.0  129.5    4.1    5.0   1.7     -      20      35 -                      sea Seattle         -      -     -\n",
        "3                 Griefer          -                        A!B no    -     220.0  215.0  219.5    4.1    5.0     -     -       0       0 NL-NH vpn shared infl+ -                 430    4.3     -\n",
        "4                 ?                -                        CB  no    -       3.5    3.2    3.5    0.2    0.5     -     -       0       0 US-WA                  -                1000   10.0  loc?\n",
        "9                 -                Wanderer SL120 host      G  \n",
        "?zz               -                Hollow SL120 host        G  \n",
        "G Wanderer: in the game, but Steam has no session with the ID the game holds (still connecting, or a spoofed or hidden identity)\n",
        "G Hollow: in the game, but its Steam ID in the game doesn't read as a valid ID\n",
        "BLOCKED ID IN GAME Wanderer: slot 2 carries a Steam ID you blocked, but Steam has no session with it (asked directly: a spoofed or hidden identity); alert only, no firewall rules\n",
        "A! Griefer: Steam says the session is active, but no UDP has arrived from them for 10 s. The traffic has probably moved somewhere ds3sm can't see (Steam's TCP fallback is followed unless --no-tcp is set); RTT, jit and nrep% are stale.\n",
        "tcp = Steam moved this connection to its TCP fallback (direct, not a relay): RTT is the lowest of Windows' own TCP measurements over 10 s (whole ms); jit includes TCP's resend delay; nrep% shows outbound resends (r)\n",
        "via: relay evidence (F Steam flag, P traffic pattern, A ASN, L Valve list; deciding: F,P,A,L)\n",
        "yes* = relayed, relay endpoints inferred by ds3sm; yes = Steam's flag only, relay not found\n",
        "player '-' on a relayed row: the player's location isn't known yet\n",
        "shared relay: Griefer uses the same relay endpoint as another player; their checks can't be told apart by size and timing there, so only exact (relay header reading) ping samples count, and nrep% is held back\n",
        "BLOCKED Griefer: on your ds3sm block list (invader); enforcing with 2 firewall rule(s) on every known path\n",
        "BLOCKED ?: you blocked this player on Steam; no path to block yet (or enforcement off)\n",
        "Ashen One: met before 3x, last 1970-01-10; also known as Old Ashen; characters Knight\n",
        "ONE-SIDED Pilgrim: their packets come straight to you, yours go through relay sea Seattle. Your ping (125 ms) times the relayed loop; their own ping times the direct one, which can't be timed from here. Whoever's packets take the faster path is seen sooner.\n",
        "Griefer: the address is on a listed VPN network, so the player's own location is unknown and infl is left out\n",
        "?: the address is a place the ping rules out, so the player's own location is unknown and infl is left out; from the ping, the player is within 300 km\n",
        "!! Griefer may be INVISIBLE to you: almost no game data from them for 30+ s while connected, and never loaded by your game.\n",
        "Ashen One: location uncertain, the databases disagree: GeoLite2 says FR-IDF, DB-IP says DE-BE\n",
        "Griefer: shared exit, this address has carried 3 different players (this run or earlier): likely a VPN, or a mobile carrier's or household's shared address\n",
        "Griefer: inflated ping (lowest ping 210 ms against 4.3 ms for 430 km): likely a VPN exit far from the player, or a long detour\n",
        "\n",
        "Relay for Pilgrim: 205.196.6.1 (site sea Seattle (Washington); ; 8041 km away, bound 80.5 ms); evidence F=0 P=1 A=? L=1\n",
        "  player location: known\n",
        "  endpoint              role     site  pps_in    out     KB_in    KB_out  payload_in payload_out\n",
        "  205.196.6.1:4379      stun(S)  sea        2     33       2.5       0.0           -           -\n",
        "  205.196.6.1:4380      wrapped  sea       18      2      22.7       0.0        14.9         0.0\n",
        "  (S) = Steam's reported remote; payload = KB minus relay headers (44 B in, 64 B out per packet; estimated)\n",
        "\n",
        "Unattributed relay-like endpoints (steam.exe, game-rate traffic):\n",
        "  155.133.230.52:27021  pps in   20 out   20  RTT med   82.0 p95   84.7\n",
        "  (hidden)              pps in   12 out    0  RTT med      - p95      -\n",
        "\n",
        "Other UDP endpoints of the game (unattributed):\n",
        "  (hidden)              in      10 pkts  out      10 pkts  max_gap   1250 ms\n",
    );
    #[cfg(not(feature = "game"))]
    const GOLDEN: &str = concat!(
        "DS3SessionManager - passive monitor (Ctrl+C to stop); relay header reading: on\n",
        "RTT/jit/pps/nrep = measured (ETW); player/relay_loc/km/bound/infl = estimated (GeoIP); '-' = unknown\n",
        "sd/ipdv = RTT variation; jit = RFC 3550 jitter of the player's 12 Hz inbound stream (ms)\n",
        "player = the player's own rough location; relay_loc = the Valve relay in use; km/bound/infl are to the player\n",
        "\n",
        "home: from ds3sm.toml (exact)\n",
        "your connection (last 30 s): router 4 ms (lost 0/5)\n",
        "!! 2 players stalled at once (5 s ago): your router and Steam's relay answered normally: likely not your connection (a shared Steam path or the players)\n",
        "\n",
        "steam_id          name             st  relay via    last    med    p95     sd   ipdv   jit nrep%  pps_in pps_out player                 relay_loc          km  bound  infl\n",
        "1                 Ashen One        A   no    -      44.0   44.0   49.0    3.1    5.5   5.6    10      19      37 FR-IDF geo?            -                 400    4.0  11.0\n",
        "2                 Pilgrim          A   yes*  PL    130.0  125.0  129.5    4.1    5.0   1.7     -      20      35 -                      sea Seattle         -      -     -\n",
        "3                 Griefer          A!B no    -     220.0  215.0  219.5    4.1    5.0     -     -       0       0 NL-NH vpn shared infl+ -                 430    4.3     -\n",
        "4                 ?                CB  no    -       3.5    3.2    3.5    0.2    0.5     -     -       0       0 US-WA                  -                1000   10.0  loc?\n",
        "A! Griefer: Steam says the session is active, but no UDP has arrived from them for 10 s. The traffic has probably moved somewhere ds3sm can't see (Steam's TCP fallback is followed unless --no-tcp is set); RTT, jit and nrep% are stale.\n",
        "tcp = Steam moved this connection to its TCP fallback (direct, not a relay): RTT is the lowest of Windows' own TCP measurements over 10 s (whole ms); jit includes TCP's resend delay; nrep% shows outbound resends (r)\n",
        "via: relay evidence (F Steam flag, P traffic pattern, A ASN, L Valve list; deciding: F,P,A,L)\n",
        "yes* = relayed, relay endpoints inferred by ds3sm; yes = Steam's flag only, relay not found\n",
        "player '-' on a relayed row: the player's location isn't known yet\n",
        "shared relay: Griefer uses the same relay endpoint as another player; their checks can't be told apart by size and timing there, so only exact (relay header reading) ping samples count, and nrep% is held back\n",
        "BLOCKED Griefer: on your ds3sm block list (invader); enforcing with 2 firewall rule(s) on every known path\n",
        "BLOCKED ?: you blocked this player on Steam; no path to block yet (or enforcement off)\n",
        "Ashen One: met before 3x, last 1970-01-10; also known as Old Ashen",
        "; characters Knight",
        "\n",
        "ONE-SIDED Pilgrim: their packets come straight to you, yours go through relay sea Seattle. Your ping (125 ms) times the relayed loop; their own ping times the direct one, which can't be timed from here. Whoever's packets take the faster path is seen sooner.\n",
        "Griefer: the address is on a listed VPN network, so the player's own location is unknown and infl is left out\n",
        "?: the address is a place the ping rules out, so the player's own location is unknown and infl is left out; from the ping, the player is within 300 km\n",
        "Ashen One: location uncertain, the databases disagree: GeoLite2 says FR-IDF, DB-IP says DE-BE\n",
        "Griefer: shared exit, this address has carried 3 different players (this run or earlier): likely a VPN, or a mobile carrier's or household's shared address\n",
        "Griefer: inflated ping (lowest ping 210 ms against 4.3 ms for 430 km): likely a VPN exit far from the player, or a long detour\n",
        "\n",
        "Relay for Pilgrim: 205.196.6.1 (site sea Seattle (Washington); ; 8041 km away, bound 80.5 ms); evidence F=0 P=1 A=? L=1\n",
        "  player location: known\n",
        "  endpoint              role     site  pps_in    out     KB_in    KB_out  payload_in payload_out\n",
        "  205.196.6.1:4379      stun(S)  sea        2     33       2.5       0.0           -           -\n",
        "  205.196.6.1:4380      wrapped  sea       18      2      22.7       0.0        14.9         0.0\n",
        "  (S) = Steam's reported remote; payload = KB minus relay headers (44 B in, 64 B out per packet; estimated)\n",
        "\n",
        "Unattributed relay-like endpoints (steam.exe, game-rate traffic):\n",
        "  155.133.230.52:27021  pps in   20 out   20  RTT med   82.0 p95   84.7\n",
        "  (hidden)              pps in   12 out    0  RTT med      - p95      -\n",
        "\n",
        "Other UDP endpoints of the game (unattributed):\n",
        "  (hidden)              in      10 pkts  out      10 pkts  max_gap   1250 ms\n",
    );
}

#[cfg(test)]
mod rate_tests {
    use super::*;

    /// 40 packets/s for 10 s; the window ends 1.5 s before "now".
    #[test]
    fn steady_rate_is_measured_from_kernel_timestamps() {
        let mut w = RateWindow::default();
        let start = 1_000_000_000_000i128;
        for i in 0..400 {
            w.push(start + i * 25_000_000);
        }
        let now = start + 10_000_000_000;
        let r = w.rate(now);
        assert!((r - 40.0).abs() < 0.5, "rate {r}");
    }

    /// Delivery timing doesn't matter: the same packets give the same rate
    /// whether "now" is checked right after a batch or just before the next.
    #[test]
    fn rate_ignores_batch_delivery() {
        let mut w = RateWindow::default();
        let start = 1_000_000_000_000i128;
        for i in 0..400 {
            w.push(start + i * 25_000_000);
        }
        let a = w.rate(start + 9_000_000_000);
        let b = w.rate(start + 9_500_000_000);
        assert!((a - b).abs() < 0.5, "{a} vs {b}");
    }

    #[test]
    fn rate_falls_to_zero_after_traffic_stops() {
        let mut w = RateWindow::default();
        let start = 1_000_000_000_000i128;
        for i in 0..40 {
            w.push(start + i * 25_000_000);
        }
        assert_eq!(w.rate(start + 20_000_000_000), 0.0);
    }
}
