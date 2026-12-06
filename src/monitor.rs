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

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddrV4};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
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
use crate::history::{self, History, Prior};
use crate::jitter::StreamJitter;
use crate::model::{P2PState, Provenance, RttSample, RttSource, SteamId};
use crate::netclass::{self, ExitIndex, NetLists, Ranges};
use crate::pktcap;
use crate::playerip::{self, Sighting, Source};
use crate::relay::{self, Detectors, Evidence, Role};
use crate::stats::Rolling;
use crate::steam::Steam;
use crate::store::{GeoRow, GeoSubject, Store, StreamStats, TrafficRow};
use crate::stun::{Direction, StunConfig, StunMatcher};
use crate::tcp::TcpPaths;
use crate::valve::{self, VALVE_ASN};
use crate::valve_data::Pop;
use crate::win;

// Optional parts of the main loop (`monitor/hooks.rs`).
mod hooks;
use hooks::{GameHook, GamePeer};

/// Current wall-clock time in Unix nanoseconds. If the clock is somehow
/// before 1970, `duration_since` fails and the function falls back to 0 rather than
/// crashing.
fn now_ns() -> i128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0)
}

/// When the City database in use isn't GeoLite2 and GeoLite2 isn't there,
/// say where a more accurate one comes from (GeoLite2 needs the user's own
/// free MaxMind account).
fn geolite_hint(used: &Path) {
    if used != Path::new(geo::GEOLITE_CITY) && !Path::new(geo::GEOLITE_CITY).exists() {
        println!(
            "note: using {}. For more accurate locations, download MaxMind's free GeoLite2 City (maxmind.com, free account) and save it as {}",
            used.display(),
            geo::GEOLITE_CITY
        );
    }
}

/// `ds3sm probe`: check each prerequisite in turn and print what was found.
/// Every check reports its own failure instead of stopping the whole command,
/// so one run shows everything that needs fixing.
pub fn probe(geo_path: &Path, asn_path: &Path) -> Result<()> {
    println!("ds3sm probe");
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
    /// after being idle for `IDLE_NS` (relay endpoints are reused: G3's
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
/// relay (it reports a non-relay address; G3: 347 checks at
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
/// gives no jitter (G2: 321 ms on a player whose game data never arrived).
fn peer_jitter(
    eps: &[SocketAddrV4],
    traffic: &HashMap<SocketAddrV4, Traffic>,
    side: &SteamSide,
    t_now: i128,
    reply_size: u32,
) -> Option<f64> {
    eps.iter()
        .filter_map(|e| {
            ep_jitter(e, traffic, side)
                .filter(|j| j.size() != Some(reply_size))
                .map(|j| (ep_rates(e, traffic, side, t_now).0, j))
        })
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .and_then(|(_, j)| j.jitter_ms())
}

/// One player's packets as relays forwarded them (see
/// `PeerView::wrapped_in`), keyed by the address the relay header names.
#[derive(Default)]
struct WrappedStream {
    rate: RateWindow,
    jit: StreamJitter,
    last_ns: i128,
    /// The source address from the relay header (the newest one).
    from: Option<SocketAddrV4>,
    /// Running totals and the largest gap between packets, for the log.
    pkts: u64,
    bytes: u64,
    max_gap_ns: i128,
}

/// How recent the wrapped stream must be to stand for the player's rate and
/// jitter (the capture delivers within ~1 s).
const WRAPPED_FRESH_NS: i128 = 3_000_000_000;
/// How long a wrapped stream nobody claims yet is kept. Every wrapped-only
/// player in G1 and G2 was linked 19.5–23.5 s after the session went active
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
        self.rate.push(t_ns);
        self.jit.observe(size, t_ns);
        self.last_ns = self.last_ns.max(t_ns);
        self.from = Some(from);
        self.pkts += 1;
        self.bytes += u64::from(size);
    }

    fn fresh(&self, t_now: i128) -> bool {
        self.pkts > 0 && t_now - self.last_ns <= WRAPPED_FRESH_NS
    }

    /// (packets/s in, jitter) while the stream is fresh.
    fn reading(&self, t_now: i128) -> Option<(f64, Option<f64>)> {
        self.fresh(t_now)
            .then(|| (self.rate.rate(t_now), self.jit.jitter_ms()))
    }

    /// The log row for this stream (`player_wrapped`; `owner` None while no
    /// player claims the address, so a stream that never gets matched still
    /// shows up in the run file).
    fn row(&self, owner: Option<SteamId>, t: i128) -> Option<TrafficRow> {
        Some(TrafficRow {
            t_ns: t,
            steam_id: owner,
            remote: self.from?,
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

/// Credit one wrapped packet: to the player whose address it is, else to a
/// stream waiting for that address to be linked. When the player is known,
/// a waiting stream for the address is handed over (unless the player's own
/// stream is already running), so the packets from before the link count.
fn credit_wrapped(
    peers: &mut HashMap<SteamId, PeerView>,
    unowned: &mut HashMap<SocketAddrV4, WrappedStream>,
    player: SocketAddrV4,
    size: u32,
    t_ns: i128,
) -> Option<SteamId> {
    let owner = peer_with_ip(peers, *player.ip());
    match owner.and_then(|id| peers.get_mut(&id)) {
        Some(v) => {
            // Every waiting stream from the address goes (a player can move
            // to another port before the link, G3); the newest is kept.
            let ports: Vec<SocketAddrV4> = unowned
                .keys()
                .filter(|e| e.ip() == player.ip())
                .copied()
                .collect();
            let newest = ports
                .into_iter()
                .filter_map(|e| unowned.remove(&e))
                .max_by_key(|w| w.last_ns);
            if let Some(waiting) = newest
                && !v.wrapped_in.fresh(t_ns)
            {
                v.wrapped_in = waiting;
            }
            v.wrapped_in.observe(player, size, t_ns);
        }
        None => unowned
            .entry(player)
            .or_default()
            .observe(player, size, t_ns),
    }
    owner
}

/// Log every fresh wrapped stream: each player's, then the unclaimed ones.
fn log_wrapped(
    peers: &HashMap<SteamId, PeerView>,
    unowned: &mut HashMap<SocketAddrV4, WrappedStream>,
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
    unowned.retain(|_, w| t - w.last_ns <= WRAPPED_UNOWNED_KEEP_NS);
    for w in unowned.values().filter(|w| w.fresh(t)) {
        if let Some(r) = w.row(None, t) {
            store.insert_traffic(&r)?;
        }
    }
    Ok(())
}

/// A player's packets/second in and out over all their endpoints, with the
/// per-player wrapped stream standing in when it is larger (a shared relay
/// endpoint). `None` when no endpoint is known yet.
fn peer_pps(
    v: &PeerView,
    traffic: &HashMap<SocketAddrV4, Traffic>,
    side: &SteamSide,
    t_now: i128,
) -> (Option<f64>, Option<f64>) {
    let eps = v.endpoints();
    let (mut pin, pout) = if eps.is_empty() {
        (None, None)
    } else {
        let (i, o) = eps.iter().fold((0.0, 0.0), |(i, o), e| {
            let (a, b) = ep_rates(e, traffic, side, t_now);
            (i + a, o + b)
        });
        (Some(i), Some(o))
    };
    if let Some((rate, _)) = v.wrapped_in.reading(t_now) {
        pin = Some(pin.unwrap_or(0.0).max(rate));
    }
    (pin, pout)
}

/// An endpoint for display: relay addresses are Valve's and always shown;
/// anything else may be a player's address and is hidden.
fn show_ep(ep: SocketAddrV4, is_relay: bool) -> String {
    let shown = is_relay;
    if shown {
        ep.to_string()
    } else {
        "(hidden)".into()
    }
}

/// Everything the monitor remembers about one peer between polls.
struct PeerView {
    persona: Option<String>,
    /// This account has blocked the player on Steam (`Steam::i_blocked`).
    /// Shown as `B` in the status column and logged as a `blocked_by_me`
    /// event whenever it changes.
    blocked: bool,
    /// The player is on ds3sm's local block list (`history.rs`), with the
    /// note given; enforced like a Steam block.
    local_block: Option<String>,
    /// Player history from earlier sessions (None for a first meeting),
    /// fetched when the current session started.
    prior: Option<Prior>,
    /// Values already written to the history this session (kind, value),
    /// so each is written once.
    hist_noted: HashSet<(&'static str, String)>,
    /// Firewall rules in force against this player (`enforce.rs`).
    enforced: usize,
    /// When the current session started (first connecting or active poll).
    session_start: Option<i128>,
    /// The newest session start, kept after the session ends (for
    /// `timed_relay`'s "no other session started then").
    last_session_start: Option<i128>,
    /// This session's relay endpoint found by `timed_relay`.
    timed_relay: Option<SocketAddrV4>,
    /// Relay endpoints tied to this player's current session by the packets
    /// themselves (`pktcap.rs`): a relay that forwards packets wrapped with
    /// the linked source address, or answers with this session's credential.
    /// Exact even with several relayed players, and available ~2 s into a
    /// session (T5/T6), long before the relay step's rate-based
    /// attribution. Cleared when the session ends.
    session_relays: Vec<SocketAddrV4>,
    /// The player's packets as relays forwarded them (`pktcap::Seen::
    /// Wrapped`), counted per player even when one relay endpoint carries
    /// several players (G1: one port carried 7). Gives the row's rate and
    /// jitter when the relay endpoint can't be attributed to one player.
    wrapped_in: WrappedStream,
    state: P2PState,
    rtt: Rolling,
    /// The **player's** estimated location (never a relay's; see `relay_geo`).
    geo: Option<GeoInfo>,
    /// The second database's answer, kept only when it disagrees
    /// (`geo::disagree`): the place is uncertain.
    geo_alt: Option<GeoInfo>,
    /// The optional hook's state for this player (`hooks::GamePeer`), reset
    /// when the session ends.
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
    /// Steam's remote when the current relay episode started (a change
    /// starts a new episode for `playerip`).
    relay_remote: Option<SocketAddrV4>,
    /// The player's linked address (`playerip.rs`), used for the location
    /// lookup, and the endpoint counted for its rates and jitter.
    player_link: Option<playerip::Link>,
    player_ep: Option<SocketAddrV4>,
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
}

/// A session whose two directions take different paths (Russia R0,
/// 2026-11-29; Brazil session 1): one side's packets go straight to the
/// other, the other side's go through a relay, because one network drops
/// packets it didn't ask for. Each player's own ping then times a different
/// loop (R0: 242 ms direct at the other player's end, 272 ms relayed here), and
/// the side on the faster path is seen sooner by the other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OneSided {
    /// Their packets arrive straight from their address; this PC's go
    /// through a relay.
    TheirsDirect,
    /// This PC's packets go straight to them; theirs arrive through a relay.
    YoursDirect,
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
/// connecting), yet no UDP arrives from the player. E3 C2 showed Steam can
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
}

/// Where the home location came from (for the table and the run's meta).
#[derive(Clone, Copy, Debug, PartialEq)]
enum HomeSource {
    Flags,
    Config,
    /// From this PC's public address in GeoIP, with the database's radius.
    Estimate(Option<u16>),
    /// This PC's public address is on a listed VPN, datacenter or satellite
    /// network, so GeoIP would place the exit, not the PC (Middle East
    /// session: a Surfshark exit gave false `infl+` warnings). No estimate.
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
    traffic
        .iter()
        .chain(side.traffic.iter())
        .filter(|(ep, tr)| {
            ep.port() == baseline::STUN_PORT && valve::is_relay_address(*ep.ip()) && tr.pkts_in > 0
        })
        .max_by_key(|(_, tr)| tr.pkts_in)
        .map(|(ep, _)| *ep.ip())
}

impl RelayCtx<'_> {
    /// A relay address: Valve's built-in list, or the ASN database says Valve.
    fn is_relay_ip(&self, ip: Ipv4Addr) -> bool {
        valve::is_relay_address(ip)
            || self.asn.is_some_and(|db| {
                db.lookup(IpAddr::V4(ip))
                    .is_some_and(|(n, _)| n == VALVE_ASN)
            })
    }
}

impl PeerView {
    fn new(state: P2PState, window: usize) -> Self {
        Self {
            persona: None,
            blocked: false,
            local_block: None,
            prior: None,
            hist_noted: HashSet::new(),
            enforced: 0,
            session_start: None,
            last_session_start: None,
            timed_relay: None,
            session_relays: Vec::new(),
            wrapped_in: WrappedStream::default(),
            state,
            rtt: Rolling::new(window),
            geo: None,
            geo_alt: None,
            game: GamePeer::default(),
            last_rtt_ns: 0,
            min_exact_ms: None,
            geo_ip: None,
            distance_km: None,
            bound_ms: None,
            last_logged_state: None,
            evidence: Evidence::default(),
            logged_evidence: None,
            relay_ip: None,
            relay_eps: Vec::new(),
            relay_geo: None,
            unseen_since: None,
            unseen_logged: false,
            on_tcp: false,
            tcp_rtt: Rolling::new(window),
            tcp_conn: None,
            relay_remote: None,
            player_link: None,
            player_ep: None,
            shared_remote: false,
            exact_rtt_ns: 0,
            net_kind: None,
            shared_exit: None,
            inflated: false,
            one_sided: None,
            one_sided_seen: None,
        }
    }

    /// Every endpoint whose traffic counts for this peer: Steam's reported
    /// remote, the attributed relay endpoints, and the player's direct
    /// inbound stream on a relayed session (`playerip.rs`).
    fn endpoints(&self) -> Vec<SocketAddrV4> {
        let mut v: Vec<SocketAddrV4> = self.state.remote.into_iter().collect();
        for e in self.relay_eps.iter().chain(&self.player_ep) {
            if !v.contains(e) {
                v.push(*e);
            }
        }
        v
    }

    /// Whether `ep` is one of this peer's relay endpoints: an attributed one,
    /// or Steam's reported remote when that is itself the relay (E2 mode).
    fn is_relay_endpoint(&self, ep: &SocketAddrV4) -> bool {
        self.relay_eps.contains(ep)
            || (self.state.remote == Some(*ep) && self.relay_ip == Some(*ep.ip()))
    }

    /// The endpoint carrying the 56/68-byte checks (most requests seen),
    /// i.e. the one the RTT samples come from.
    fn stun_endpoint(&self, matcher: &StunMatcher) -> Option<SocketAddrV4> {
        let eps = self.endpoints();
        eps.iter()
            .copied()
            .max_by_key(|e| matcher.counters(e).requests)
            .filter(|e| matcher.counters(e).requests > 0)
            .or_else(|| self.relay_eps.first().copied())
            .or(self.state.remote)
    }
}

// ===========================================================================
// `ds3sm monitor`
// ===========================================================================
// Startup steps:
//   1. Ctrl+C handler: set a shared flag instead of killing the process, so
//      the loop can finish cleanly and record a final "stop" event.
//   2. Open the run database and record metadata (version, label, settings).
//   3. Open the GeoIP database (optional: warn and carry on without it).
//   4. Wait for the game to start (nothing touches the game).
//   5. Connect to Steam.
//   6. Start ETW, calibrate the byte order, tell the trace which PID to watch.
//   7. Loop until Ctrl+C (see the numbered steps inside the loop).
pub fn run(args: MonitorArgs) -> Result<()> {
    // Declared first, so it is dropped last: after the firewall rules and the
    // run file are cleaned up, on every exit path, a console close may end
    // the process (`win::stop_on_console_close`).
    let _cleanup = win::CleanupGuard;
    // Step 1. The inner `{ }` block allows shadowing `stop` with a clone that
    // moves into the handler closure, while the outer `stop` stays usable here.
    // Make cmd.exe understand the table's clear-screen codes (see win.rs).
    win::enable_ansi();
    // Ctrl+C twice within 3 s stops: a single stray press (copying text in
    // the console, say) doesn't end a long run. The first press is shown
    // above the table. Closing the console window (or logoff, shutdown)
    // stops at once instead: Windows allows only a few seconds.
    let stop = Arc::new(AtomicBool::new(false));
    let armed_ms = Arc::new(std::sync::atomic::AtomicU64::new(0));
    {
        let (stop, armed) = (Arc::clone(&stop), Arc::clone(&armed_ms));
        ctrlc::set_handler(move || {
            let now = (now_ns() / 1_000_000) as u64;
            let prev = armed.swap(now, Ordering::SeqCst);
            if ctrlc_confirms(prev, now) {
                stop.store(true, Ordering::SeqCst);
            }
        })
        .context("installing Ctrl+C handler")?;
    }
    win::stop_on_console_close(Arc::clone(&stop))
        .context("installing the console close handler")?;

    // Step 2. `unwrap_or_else` only builds the default path when `--db` wasn't
    // given. `env!("CARGO_PKG_VERSION")` is filled in at compile time from
    // Cargo.toml.
    let db_path = args
        .db
        .clone()
        .unwrap_or_else(|| format!("runs/{}.sqlite", now_ns() / 1_000_000_000).into());
    let store = Store::open(&db_path)?;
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
    // on each player's place (G1: the databases put one player in different
    // countries).
    let geodb2 = geo_used
        .as_deref()
        .and_then(geo::second_city)
        .and_then(|p| GeoDb::open(p).ok().map(|g| (g, geo::db_label(p))));
    let geo_labels = (
        geo_used.as_deref().map_or("GeoIP", geo::db_label),
        geodb2.as_ref().map_or("", |g| g.1),
    );
    store.set_meta("geo_db2", geo_labels.1)?;
    // Home: the flags, else ds3sm.toml, else estimated from this PC's public
    // address once the first STUN answer arrives (`baseline.rs`).
    let mut home_src = HomeSource::Unknown;
    let home = match (args.home_lat, args.home_lon) {
        (Some(lat), Some(lon)) => {
            home_src = HomeSource::Flags;
            Some(LatLon { lat, lon })
        }
        _ => config::load()
            .home
            .inspect(|_| home_src = HomeSource::Config),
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
    // Player history and the local block list (`history.rs`).
    let mut hist = if args.no_history {
        None
    } else {
        match History::open(&args.players_db) {
            Ok(h) => Some(h),
            Err(e) => {
                eprintln!("note: player history off: {e:#}");
                None
            }
        }
    };
    store.set_meta("history", if hist.is_some() { "on" } else { "off" })?;
    let mut last_block_reload = Instant::now();
    let mut ctx = RelayCtx {
        detectors: args.relay_detect,
        asn: asndb.as_ref(),
        geodb: geodb.as_ref(),
        geodb2: geodb2.as_ref().map(|g| &g.0),
        geo_labels,
        home,
        lists: &lists,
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
    println!("waiting for {} ...", win::DS3_EXE);
    let mut game_pid = loop {
        if stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        if let Some(pid) = win::find_process(win::DS3_EXE) {
            break pid;
        }
        std::thread::sleep(Duration::from_secs(1));
    };
    store.event(now_ns(), "game_pid", &game_pid.to_string())?;

    // Step 5. The Steam client carries the game's P2P packets, so its PID is
    // needed as well. `u32::MAX` means "not found" and matches no packet.
    let mut steam = Steam::init()?;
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
        let t = etw::start_with(!args.no_tcp)?;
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
    let mut traffic: HashMap<SocketAddrV4, Traffic> = HashMap::new();
    let mut side = SteamSide {
        traffic: HashMap::new(),
        rtt: HashMap::new(),
        window: args.window,
    };
    let interval = Duration::from_millis(args.interval_ms);
    let mut next_poll = Instant::now();
    let mut last_pid_check = Instant::now();
    let mut last_traffic_log = Instant::now();
    let mut last_overhead_log: Option<Instant> = None;
    // TCP fallback state, on by default (off with `--no-tcp`), ETW needed. Separate from every
    // UDP structure above (`tcp.rs`).
    let mut tcp_paths =
        (!args.no_tcp && trace.is_some()).then(|| TcpPaths::new(args.req_size, args.reply_size));
    if tcp_paths.is_some() {
        store.set_meta("tcp_fallback", "on")?;
    }
    // Location links for relayed players (`playerip.rs`): ETW timing, plus
    // relay wrapper headers (`pktcap.rs`, on unless `--no-relay-header`).
    let mut players = playerip::Matcher::default();
    let mut hdr = RelayHeader::new(!args.no_relay_header && trace.is_some(), &store)?;
    // Steam-block enforcement (`enforce.rs`), on unless `--no-enforce`;
    // firewall rules need an elevated terminal. Rules an earlier run left
    // behind are removed whenever the terminal is elevated.
    let mut enforcer = match enforce::start_mode(args.no_enforce, win::is_admin()) {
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
            if !args.no_enforce {
                println!(
                    "note: not elevated, so blocked players can't be enforced (firewall rules need admin)"
                );
            }
            println!("{}", enforce::leftover_hint());
            None
        }
    };

    // Borderless window (`borderless.rs`), with `--borderless`.
    let mut keeper = args.borderless.then(crate::borderless::Keeper::new);
    store.set_meta("borderless", if keeper.is_some() { "on" } else { "off" })?;

    let mut gview = GameHook::start(&args, &store)?;
    // Accounts to ask Steam about beyond the coplay list (see
    // `Steam::active_peers_with`): every blocked account (Steam's list and
    // ds3sm's own), re-read every `BLOCKED_REFRESH`.
    let mut watch: Vec<SteamId> = Vec::new();
    let mut watch_at: Option<Instant> = None;
    let mut offlist_logged: HashSet<SteamId> = HashSet::new();

    // Main loop. ETW events are drained every ~10 ms, but Steam is polled and
    // the table redrawn only every `interval` (default 500 ms). Packet
    // timestamps are taken by the kernel, so draining late never distorts
    // RTT. Steam state changes slowly, so polling it often would be wasted
    // work.
    while !stop.load(Ordering::SeqCst) {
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
        hdr.drain(&mut players, &mut peers, &by_endpoint, &store)?;
        // 1b. Drain TCP fallback events (on unless `--no-tcp`).
        if let (Some(t), Some(bo), Some(tp)) = (&trace, byte_order, tcp_paths.as_mut()) {
            drain_tcp(t, bo, steam_pid, tp, &by_endpoint, &store)?;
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

        if Instant::now() < next_poll {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        next_poll += interval;
        if Instant::now() > next_poll {
            next_poll = Instant::now() + interval;
        }

        // 2. Follow game restarts.
        if last_pid_check.elapsed() > Duration::from_secs(5) {
            last_pid_check = Instant::now();
            match win::find_process(win::DS3_EXE) {
                Some(pid) if pid != game_pid => {
                    game_pid = pid;
                    store.event(now_ns(), "game_pid", &pid.to_string())?;
                    if let Some(t) = &trace {
                        t.game_pid.store(pid, Ordering::Relaxed);
                    }
                }
                None => {
                    store.event(now_ns(), "game_exit", "")?;
                    println!("{} exited; stopping.", win::DS3_EXE);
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

        // 3. Poll Steam.
        steam.run_callbacks();
        let t = now_ns();
        // For each live peer: fetch the name, record that they were seen, update
        // the in-memory view, log the state only if it changed, and remember
        // which endpoint belongs to them. (Geolocation waits until the relay
        // step has decided whether that endpoint is the player or a relay.)
        // `or_insert_with(|| ...)` only builds the default `PeerView` when
        // the peer is new.
        if watch_at.is_none_or(|w| w.elapsed() >= BLOCKED_REFRESH) {
            watch_at = Some(Instant::now());
            watch = steam.blocked_list();
            if let Some(h) = hist.as_ref() {
                watch.extend(h.block_list()?.into_iter().map(|b| b.steam_id));
            }
        }
        let mut extra = watch.clone();
        gview.extend_watch(&mut extra);
        let (active, offlist) = steam.active_peers_with(&extra);
        for id in &offlist {
            if offlist_logged.insert(*id) {
                store.event(t, "session_offlist", &id.to_string())?;
            }
        }
        for (id, st) in &active {
            let persona = steam.persona(*id);
            store.upsert_peer(*id, persona.as_deref(), t)?;
            let view = peers
                .entry(*id)
                .or_insert_with(|| PeerView::new(st.clone(), args.window));
            if persona.is_some() {
                view.persona = persona;
            }
            let local = hist
                .as_ref()
                .and_then(|h| h.blocked(*id))
                .map(|b| b.note.clone());
            if local != view.local_block {
                store.event(t, "local_block", &format!("{id} {}", local.is_some() as u8))?;
                view.local_block = local;
            }
            let blocked = steam.i_blocked(*id) || view.local_block.is_some();
            if blocked != view.blocked {
                view.blocked = blocked;
                store.event(t, "blocked_by_me", &format!("{id} {}", blocked as u8))?;
            }
            if view.session_start.is_none() {
                view.session_start = Some(t);
                view.last_session_start = Some(t);
                view.hist_noted.clear();
                if let Some(h) = &hist {
                    view.prior = h.begin_session(*id, t)?;
                    if let Some(p) = &view.prior {
                        store.event(t, "player_met_before", &format!("{id} {}", p.times_met))?;
                    }
                }
            }
            if let (Some(h), Some(p)) = (&hist, &view.persona)
                && view.hist_noted.insert((history::STEAM_NAME, p.clone()))
            {
                h.note(*id, history::STEAM_NAME, p, t)?;
            }
            view.state = st.clone();
            if view.last_logged_state.as_ref() != Some(st) {
                store.insert_state(t, *id, st)?;
                view.last_logged_state = Some(st.clone());
            }
            if let Some(remote) = st.remote {
                by_endpoint.insert(remote, *id);
            }
        }
        // `current` = the Steam IDs that are live right now.
        // Peers that left: log a final inactive state once.
        let current: Vec<SteamId> = active.iter().map(|(id, _)| *id).collect();
        for (id, view) in peers.iter_mut() {
            if !current.contains(id) && (view.state.active || view.state.connecting) {
                view.state.active = false;
                view.state.connecting = false;
                store.insert_state(t, *id, &view.state)?;
                view.last_logged_state = Some(view.state.clone());
                store.event(t, "peer_left", &id.to_string())?;
                // The session's own direct stream ends with it.
                players.session_ended(*id, t);
                if let Some(e) = view.player_ep.take()
                    && by_endpoint.get(&e) == Some(id)
                    && !view.relay_eps.contains(&e)
                {
                    by_endpoint.remove(&e);
                    traffic.remove(&e);
                    store.event(t, "player_stream_unattributed", &format!("{id} {e}"))?;
                }
            }
            if !current.contains(id) {
                view.session_start = None;
                view.timed_relay = None;
                view.session_relays.clear();
                view.wrapped_in = WrappedStream::default();
                view.game = GamePeer::default();
                view.unseen_since = None;
                view.unseen_logged = false;
                view.on_tcp = false;
                view.tcp_conn = None;
            }
        }

        // 3b. Two live players on one relay endpoint (see `shared_remote`).
        for (id, st) in &active {
            let sharers = st.remote.map(|r| reporters(&peers, r)).unwrap_or_default();
            let shared = sharers.len() > 1;
            if let Some(v) = peers.get_mut(id)
                && v.shared_remote != shared
            {
                if shared {
                    players.endpoint_shared(&sharers, t);
                }
                v.shared_remote = shared;
                let kind = if shared {
                    "remote_shared"
                } else {
                    "remote_shared_end"
                };
                let remote = st.remote.map_or("-".into(), |r| r.to_string());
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
            &mut traffic,
            &mut players,
            &side,
            &ctx,
            exits.as_ref(),
            &store,
            t,
        )?;

        // 4b'. Sessions whose two directions take different paths.
        update_one_sided(&mut peers, &traffic, &side, &store, t)?;

        // 4c. Enforce Steam blocks: every path to a blocked player, at once.
        if let Some(enf) = enforcer.as_mut() {
            // Relay data-port endpoints and their newest receive, for the
            // fallback when the packets don't name the relay (`enforce.rs`).
            let relay_rx: Vec<(SocketAddrV4, i128)> = traffic
                .iter()
                .chain(side.traffic.iter())
                .filter(|(ep, _)| enforce::RELAY_DATA_PORTS.contains(&ep.port()))
                .map(|(ep, tr)| (*ep, tr.last_in_ns))
                .collect();
            enforce_blocks(
                enf,
                &active,
                &current,
                &mut peers,
                |id| steam.i_blocked(id) || hist.as_ref().is_some_and(|h| h.blocked(id).is_some()),
                &relay_rx,
                &ctx,
                &store,
                t,
            )?;
        }

        // 4d. The optional hook's poll.
        gview.poll(
            &current,
            |id| steam.i_blocked(id) || hist.as_ref().is_some_and(|h| h.blocked(id).is_some()),
            &store,
            t,
        )?;

        // 4e. Your own connection, and the home estimate (`baseline.rs`).
        if let Some(pr) = prober.as_mut() {
            if pr.relay().is_none()
                && let Some(ip) = steam_stun_relay(&traffic, &side)
            {
                pr.set_relay(ip);
                store.event(t, "baseline_relay", &ip.to_string())?;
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
                            // Locate everyone again with the home known.
                            for v in peers.values_mut() {
                                v.geo_ip = None;
                                v.relay_ip = None;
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
            if view.evidence.remote_is_relay(&ctx.detectors) {
                if let Some(l) = view.player_link {
                    if view.geo_ip != Some(l.ip) {
                        locate(view, *id, SocketAddrV4::new(l.ip, 0), &ctx, &store)?;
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
                    store.event(t, "geo_reclassified", &format!("{id} {remote} relay"))?;
                }
            } else if view.geo_ip != Some(*remote.ip()) {
                locate(view, *id, remote, &ctx, &store)?;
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
            if let (Some(s), Some(b)) = (v.rtt.summary(), v.bound_ms)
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
                .iter()
                .map(|e| ep_rates(e, &traffic, &side, t).0)
                .sum();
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
                let remote = st.remote.map_or("-".into(), |r| r.to_string());
                let kind = if on_tcp {
                    "tcp_fallback"
                } else {
                    "tcp_fallback_end"
                };
                store.event(t, kind, &format!("{id} {remote}"))?;
                view.on_tcp = on_tcp;
            }
            if let (Some(tp), Some(r)) = (&tcp_paths, st.remote)
                && tp.path(&r).is_some()
            {
                tcp_rtt_step(view, *id, r, steam_pid, &store, t)?;
            }
            view.unseen_since = unseen_step(
                view.unseen_since,
                st.active && !st.connecting && !relay_unfound && !on_tcp,
                pps_in,
                t,
            );
            let unseen = path_unseen(view.unseen_since, t);
            if unseen != view.unseen_logged {
                let remote = st.remote.map_or("-".into(), |r| r.to_string());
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

        // 5b2. Player history: places, each written once per session; the
        //      local block list re-read every 2 s so `ds3sm block` takes effect.
        if let Some(h) = hist.as_mut() {
            note_history(h, &current, &mut peers, t)?;
            if last_block_reload.elapsed() >= Duration::from_secs(2) {
                last_block_reload = Instant::now();
                h.reload_blocks()?;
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
            log_traffic(&traffic, &side, &by_endpoint, &peers, &matcher, &store, t)?;
            log_wrapped(&peers, &mut hdr.unowned, &store, t)?;
            if let Some(tp) = &tcp_paths {
                log_tcp_traffic(tp, &by_endpoint, &store, t)?;
            }
        }

        if !args.quiet {
            draw(
                &peers,
                &current,
                &traffic,
                &side,
                &by_endpoint,
                &matcher,
                &ctx,
                trace.is_some(),
                tcp_paths.as_ref(),
                hdr.status(),
                &gview,
                &{
                    let mut s = status_lines(home_src, &base, prober.as_ref(), stall.as_ref(), t);
                    let armed = armed_ms.load(Ordering::SeqCst);
                    if armed > 0 && (t / 1_000_000) as u64 - armed < CTRLC_WINDOW_MS {
                        s.insert(
                            0,
                            "Ctrl+C pressed: press it again within 3 s to stop the run".into(),
                        );
                    }
                    s
                },
            );
        }
    }
    // Firewall rules first: after a console close, Windows ends the process
    // within a few seconds.
    if let Some(enf) = enforcer.as_mut() {
        enf.finish();
    }
    gview.finish(&store, now_ns())?;
    if let Some(d) = trace.as_ref().and_then(|t| t.tcp_diag.as_ref()) {
        store.event(now_ns(), "etw_tcp_diag", &d.summary())?;
    }
    hdr.finish(&store)?;
    store.event(now_ns(), "stop", "")?;
    drop(store);
    // Rules removed and the run file closed: a console close may end the
    // process now (the summary below is only a printout).
    win::cleanup_done();
    println!("run saved to {}", db_path.display());
    if let Err(e) = crate::summary::print(&db_path) {
        eprintln!("note: summary unavailable: {e:#}");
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
    /// Wrapped streams whose address no live player claims yet, by address
    /// (see [`credit_wrapped`]).
    unowned: HashMap<SocketAddrV4, WrappedStream>,
}

const HDR_RETRY: Duration = Duration::from_secs(30);
/// A capture ds3sm didn't start that delivers no packet at all for this
/// long is a stuck one (T5/T6) and is restarted, once. Steam alone sends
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
            unowned: HashMap::new(),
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
        store: &Store,
    ) -> Result<()> {
        let Some(c) = &self.cap else { return Ok(()) };
        while let Ok(seen) = c.rx.try_recv() {
            match seen {
                pktcap::Seen::Wrapped {
                    t_ns,
                    relay,
                    player,
                    size,
                    cred,
                } => {
                    let owner = credit_wrapped(peers, &mut self.unowned, player, size, t_ns);
                    // A wrapped check: the credential is that session's (exact).
                    if let Some(cred) = cred {
                        if players.player_credential(player, cred, t_ns) {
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
                    // The relay forwarding a known player's packets carries
                    // that player's session.
                    if let Some(id) = peer_with_ip(peers, *player.ip()) {
                        add_session_relay(peers, id, relay, "wrapper", store)?;
                    }
                }
                pktcap::Seen::RelayCred { t_ns, relay, cred } => {
                    players.cred_heard(cred, t_ns);
                    if let [id] = reporters(peers, relay)[..] {
                        players.endpoint_credential(id, cred, t_ns);
                    } else if let Some(id) = players.owner_of(&cred) {
                        // Another endpoint answering with a session's
                        // credential (T6: the relay's second port) is part
                        // of the same session.
                        add_session_relay(peers, id, relay, "credential", store)?;
                    }
                }
                pktcap::Seen::PlayerCred { t_ns, player, cred } => {
                    if players.player_credential(player, cred, t_ns) {
                        store.insert_player_seen(t_ns, player, Source::Credential.as_str())?;
                    }
                    // A check from a linked address names that player's session
                    // credential (a shared relay endpoint included).
                    if let Some(id) = peer_with_ip(peers, *player.ip()) {
                        players.relay_credential(id, cred);
                    }
                }
                pktcap::Seen::Rtt {
                    t_ns,
                    remote,
                    cred,
                    rtt_ns,
                } => {
                    players.cred_heard(cred, t_ns);
                    // The session's player: by credential (exact, even on a
                    // shared relay endpoint), else by Steam's endpoint: only
                    // for a live player alone on it whose own (other)
                    // credential isn't still answering there, which would make
                    // this a second session on the endpoint (G3).
                    let id = players.owner_of(&cred).or_else(|| {
                        by_endpoint.get(&remote).copied().filter(|id| {
                            peers.get(id).is_some_and(|v| live(v) && !v.shared_remote)
                                && !players.has_other_live_cred(*id, &cred, t_ns)
                        })
                    });
                    if let Some(o) = players.owner_of(&cred)
                        && valve::is_relay_address(*remote.ip())
                    {
                        add_session_relay(peers, o, remote, "credential", store)?;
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
                        v.rtt.push(rtt_ms);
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
/// the linked address, and the endpoint counted for its rates.
fn own_ips(v: &PeerView) -> impl Iterator<Item = Ipv4Addr> + '_ {
    v.state
        .remote
        .map(|r| *r.ip())
        .filter(|ip| !valve::is_relay_address(*ip))
        .into_iter()
        .chain(v.player_link.map(|l| l.ip))
        .chain(v.player_ep.map(|e| *e.ip()))
}

/// The one live player `ip` belongs to, if exactly one claims it (two
/// players behind one address can't be told apart this way).
fn peer_with_ip(peers: &HashMap<SteamId, PeerView>, ip: Ipv4Addr) -> Option<SteamId> {
    let mut it = peers
        .iter()
        .filter(|(_, v)| live(v) && own_ips(v).any(|o| o == ip))
        .map(|(id, _)| *id);
    let id = it.next()?;
    it.next().is_none().then_some(id)
}

/// Tie a relay endpoint to a live player's current session (see
/// `PeerView::session_relays`); logged once per endpoint and session.
fn add_session_relay(
    peers: &mut HashMap<SteamId, PeerView>,
    id: SteamId,
    relay: SocketAddrV4,
    why: &str,
    store: &Store,
) -> Result<()> {
    if let Some(v) = peers.get_mut(&id)
        && live(v)
        && v.state.remote != Some(relay)
        && !v.session_relays.contains(&relay)
    {
        v.session_relays.push(relay);
        store.event(now_ns(), "session_relay", &format!("{id} {relay} {why}"))?;
    }
    Ok(())
}

/// The live players Steam currently reports `ep` for. Usually one; two when
/// both are relayed through the same relay endpoint.
fn reporters(peers: &HashMap<SteamId, PeerView>, ep: SocketAddrV4) -> Vec<SteamId> {
    peers
        .iter()
        .filter(|(_, v)| (v.state.active || v.state.connecting) && v.state.remote == Some(ep))
        .map(|(id, _)| *id)
        .collect()
}

#[allow(clippy::too_many_arguments)]
/// The enforcement step (`enforce.rs`): for each live peer this account has
/// blocked, add a firewall rule for every path not yet blocked; drop the
/// relay-endpoint rules of players whose session ended, and all rules of
/// players no longer blocked (also when they are offline: their host rules
/// would otherwise keep an unblocked friend out for the rest of the run).
/// Each rule is logged (`enforce_block`, `enforce_release`).
fn enforce_blocks(
    enf: &mut Enforcer,
    active: &[(SteamId, P2PState)],
    current: &[SteamId],
    peers: &mut HashMap<SteamId, PeerView>,
    is_blocked: impl Fn(SteamId) -> bool,
    relay_rx: &[(SocketAddrV4, i128)],
    ctx: &RelayCtx<'_>,
    store: &Store,
    t: i128,
) -> Result<()> {
    let det = ctx.detectors;
    let now = Instant::now();
    let only_peer = active.len() == 1;
    for (id, st) in active {
        let Some(v) = peers.get(id) else { continue };
        if !v.blocked {
            for tg in enf.release(*id, true) {
                store.event(t, "enforce_release", &format!("{id} {tg} unblocked"))?;
            }
            continue;
        }
        let mut relay_eps = v.relay_eps.clone();
        relay_eps.extend(&v.session_relays);
        if only_peer && let Some(since) = v.session_start {
            relay_eps.extend(enforce::active_relay_eps(relay_rx, since, |ip| {
                ctx.is_relay_ip(ip)
            }));
        }
        let paths = enforce::Paths {
            remote: st.remote,
            remote_is_relay: v.evidence.remote_is_relay(&det),
            relay_eps,
            player_ip: v.player_link.map(|l| l.ip),
            player_ep: v.player_ep,
        };
        let taken = |tg: Target| target_in_use(peers, *id, tg);
        let wanted = enforce::targets(&paths, |ip| ctx.is_relay_ip(ip), taken);
        for a in enf.apply(*id, &wanted, now) {
            let outcome = a
                .error
                .map_or_else(|| "ok".to_string(), |e| format!("failed: {e}"));
            store.event(t, "enforce_block", &format!("{id} {} {outcome}", a.target))?;
        }
    }
    // Players with rules but no session: relay-endpoint rules go; all rules
    // go if they were unblocked meanwhile (`blocked` is otherwise only
    // refreshed for live peers).
    for id in enf.players() {
        if current.contains(&id) {
            continue;
        }
        let unblocked = !is_blocked(id);
        if unblocked && let Some(v) = peers.get_mut(&id) {
            v.blocked = false;
            store.event(t, "blocked_by_me", &format!("{id} 0"))?;
        }
        let why = if unblocked {
            "unblocked"
        } else {
            "session_ended"
        };
        for tg in enf.release(id, unblocked) {
            store.event(t, "enforce_release", &format!("{id} {tg} {why}"))?;
        }
    }
    for (id, v) in peers.iter_mut() {
        v.enforced = enf.count(*id);
    }
    Ok(())
}

/// How often the blocked accounts are re-read (a block added mid-run is
/// picked up within this long; `i_blocked` is checked every poll anyway).
const BLOCKED_REFRESH: Duration = Duration::from_secs(30);

/// Which direction of each live session goes direct and which through a
/// relay (`OneSided`), from the rates on the player's own endpoint and on
/// the session's relay endpoints; logged on change (`one_sided`).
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
            let relay_eps: HashSet<SocketAddrV4> = v
                .relay_eps
                .iter()
                .chain(&v.session_relays)
                .copied()
                .chain(v.state.remote.filter(|r| valve::is_relay_address(*r.ip())))
                .collect();
            let relay_out: f64 = relay_eps
                .iter()
                .map(|e| ep_rates(e, traffic, side, t).1)
                .sum();
            let relay_in: f64 = relay_eps
                .iter()
                .map(|e| ep_rates(e, traffic, side, t).0)
                .sum::<f64>()
                + v.wrapped_in.reading(t).map_or(0.0, |(pps, _)| pps);
            // The player's own endpoint: the direct stream, or Steam's remote
            // when it is the player's address.
            let own = v
                .player_ep
                .or(v.state.remote.filter(|r| !valve::is_relay_address(*r.ip())));
            let (own_in, own_out) = own.map_or((0.0, 0.0), |e| ep_rates(&e, traffic, side, t));
            if own_in >= relay::GAME_IN_PPS
                && own_out < OWN_GAME_PPS
                && relay_out >= relay::GAME_IN_PPS
            {
                Some(OneSided::TheirsDirect)
            } else if own_out >= relay::GAME_IN_PPS
                && own_in < OWN_GAME_PPS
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

/// How long the rates must show a one-sided path before it counts (G4,
/// 2026-12-02): while Steam switches paths, the old and new paths overlap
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
/// is relayed through or streams from, or (for a host rule) any of its own
/// addresses. Only live peers count; `by_endpoint` keeps departed peers'
/// relay endpoints, and relay ports (4379/4380) are reused by everyone.
fn target_in_use(peers: &HashMap<SteamId, PeerView>, id: SteamId, tg: Target) -> bool {
    peers
        .iter()
        .filter(|(o, pv)| **o != id && (pv.state.active || pv.state.connecting))
        .any(|(_, pv)| {
            let eps = pv
                .state
                .remote
                .iter()
                .chain(&pv.relay_eps)
                .chain(&pv.session_relays)
                .chain(&pv.player_ep);
            match tg {
                Target::Endpoint(ep) => eps.into_iter().any(|e| *e == ep),
                Target::Host(ip) => {
                    eps.into_iter().any(|e| *e.ip() == ip)
                        || pv.player_link.is_some_and(|l| l.ip == ip)
                }
            }
        })
}

/// Inbound stream rate above which a mostly-inbound, non-Valve steam.exe
/// endpoint counts as a direct sighting (DS3 sends ~12–30 a second).
const DIRECT_MIN_PPS: f64 = relay::GAME_IN_PPS;
/// Outbound rate below which the stream counts as one-way: about 2
/// connectivity checks a second (Run 1b capture: 1.9–2.1 pps, never answered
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

#[allow(clippy::too_many_arguments)]
/// The player-address step, after the relay step (rules in `playerip.rs`):
/// note relay episode starts and Steam-reported player addresses, collect
/// direct streams from steam.exe's unclaimed endpoints, link, and log each
/// new sighting (`player_seen`) and link (`player_link`, event
/// `player_linked`).
fn update_players(
    active: &[(SteamId, P2PState)],
    peers: &mut HashMap<SteamId, PeerView>,
    by_endpoint: &mut HashMap<SocketAddrV4, SteamId>,
    traffic: &mut HashMap<SocketAddrV4, Traffic>,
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
        if v.evidence.relayed(&det) {
            if v.relay_remote != st.remote {
                players.relay_start(*id, t);
                v.relay_remote = st.remote;
            }
        } else {
            v.relay_remote = None;
        }
        if let Some(r) = st.remote
            && !v.evidence.remote_is_relay(&det)
            && !relay_ip(*r.ip())
            && !geo::is_non_public(IpAddr::V4(*r.ip()))
        {
            players.steam_reported(*id, *r.ip(), t);
        }
    }
    for (ep, tr) in &side.traffic {
        if tr.first_in_ns == 0 || t - tr.first_in_ns > DIRECT_FRESH_NS {
            continue;
        }
        let (pin, pout) = (tr.rate_in.rate(t), tr.rate_out.rate(t));
        if !direct_stream(ep, pin, pout, relay_ip(*ep.ip())) {
            continue;
        }
        let s = Sighting {
            ep: *ep,
            t_ns: tr.first_in_ns,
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
        // Of the endpoints carrying its credential (a player can check from
        // two addresses, G3), the busiest; else its direct sighting.
        let relayed = v.evidence.remote_is_relay(&det);
        let mine = if relayed {
            players.cred_endpoints(*id)
        } else {
            Vec::new()
        };
        let by_cred = mine
            .into_iter()
            .map(|e| (e, ep_rates(&e, traffic, side, t).0))
            .filter(|(_, pps)| *pps >= OWN_GAME_PPS)
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(e, _)| e);
        let new_ep = if relayed {
            by_cred.or_else(|| players.direct_endpoint(*id))
        } else {
            None
        };
        // Count the direct endpoint for the player (so its packets, rates
        // and jitter are logged under its Steam ID), on an exact link only
        // (E6).
        let old = v
            .player_ep
            .filter(|e| by_endpoint.get(e) == Some(id) && !v.relay_eps.contains(e))
            .filter(|e| v.state.remote != Some(*e));
        let owner = new_ep.and_then(|e| by_endpoint.get(&e).copied());
        let want = counted_player_ep(new_ep, by_cred.is_some(), v.player_link, owner, *id);
        if old != want {
            if let Some(o) = old {
                by_endpoint.remove(&o);
                traffic.remove(&o);
                store.event(t, "player_stream_unattributed", &format!("{id} {o}"))?;
            }
            if let Some(n) = newly_counted(want, owner, *id) {
                by_endpoint.insert(n, *id);
                store.event(t, "player_stream_attributed", &format!("{id} {n}"))?;
            }
        }
        v.player_ep = new_ep;
    }
    Ok(())
}

/// Which direct endpoint to count for a relayed player: only on an exact
/// link (Steam's report or a session credential; a timing guess could belong
/// to another player, the Run 1 attribution bug) and when no other peer
/// already owns the endpoint.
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

/// The endpoint to start counting for a player: `want`, unless it already
/// counts for that player another way (Steam's remote, a relay endpoint).
/// `old` leaves those out, so without this check the same endpoint was
/// attributed and logged again on every poll (G4).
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

#[allow(clippy::too_many_arguments)]
/// The relay step, after each Steam poll (rules in `relay.rs`):
/// 1. run the four detectors for every live peer and log changes
///    (`relay_evidence`);
/// 2. decide each relayed peer's relay host, the one carrying the RTT
///    (Steam's remote in E2 mode, the `pick` rule in E1 mode);
/// 3. if exactly one peer is relayed, attribute to it every endpoint
///    `relay::relay_set` accepts, on any relay host or site. Added endpoints
///    go into `by_endpoint`, so from then on their packets count for the
///    peer (pps, bytes, STUN RTT) exactly like a direct peer's. Each change
///    is logged as `relay_attributed` / `relay_unattributed` (detail:
///    `<id> <ip:port>`);
/// 4. place the relay host (site and GeoIP) when it changes.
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
    // either map, so rates sum both).
    let mut keys: HashSet<SocketAddrV4> = side.traffic.keys().copied().collect();
    for v in peers.values() {
        keys.extend(v.relay_eps.iter().copied());
    }
    keys.extend(all_reported.iter().copied());
    let relay_addr = |ip: Ipv4Addr| ctx.is_relay_ip(ip);
    let candidates: Vec<relay::Candidate> = keys
        .iter()
        .map(|&ep| {
            let (pin, pout) = ep_rates(&ep, traffic, side, t);
            relay::Candidate::new(
                ep,
                pin,
                pout,
                stun_like(&ep, traffic, side),
                relay_addr(*ep.ip()),
            )
        })
        .collect();

    // 1. Evidence. Detector P also excludes endpoints already attributed to
    // other peers, and stays silent while another live peer is relayed by
    // Steam's flag or a relay-address remote (see `relay::pattern`).
    let attributed: Vec<(SteamId, Vec<SocketAddrV4>)> = peers
        .iter()
        .map(|(o, v)| (*o, v.relay_eps.clone()))
        .collect();
    let relayed_by_other_signals: HashSet<SteamId> = active
        .iter()
        .filter(|(_, st)| st.using_relay || st.remote.is_some_and(|r| relay_addr(*r.ip())))
        .map(|(id, _)| *id)
        .collect();
    for (id, st) in active {
        let mut p_claimed = others(id);
        for (o, eps) in &attributed {
            if o != id {
                p_claimed.extend(eps.iter().copied());
            }
        }
        let others_relayed = relayed_by_other_signals.iter().any(|o| o != id);
        let Some(view) = peers.get_mut(id) else {
            continue;
        };
        let ip = st.remote.map(|r| *r.ip());
        let ev = Evidence {
            flag: st.using_relay,
            pattern: st
                .remote
                .is_some_and(|r| relay::pattern(r, &candidates, &p_claimed, others_relayed)),
            asn: ctx.asn.map(|db| {
                ip.and_then(|ip| db.lookup(IpAddr::V4(ip)))
                    .is_some_and(|(n, _)| n == VALVE_ASN)
            }),
            list: ip.is_some_and(valve::is_relay_address),
        };
        view.evidence = ev;
        if view.logged_evidence != Some(ev) {
            let remote = st
                .remote
                .map(|r| r.to_string())
                .unwrap_or_else(|| "-".into());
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
    let e1_ep = relay::pick(flag_only.len(), &candidates, &all_reported);
    // The one unnamed-relay session, if its relay endpoint can be timed.
    let timed: Option<(SteamId, SocketAddrV4)> = match flag_only[..] {
        [id] => {
            let mut claimed = all_reported.clone();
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
        store.event(t, "relay_timed", &format!("{id} {ep}"))?;
    }
    let mut want_ip: HashMap<SteamId, Ipv4Addr> = HashMap::new();
    for (id, st) in active {
        let Some(v) = peers.get(id) else { continue };
        if v.evidence.remote_is_relay(&det) {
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
    // one, or the unnamed-relay session's timed endpoint), and place the relay. Peers that left get nothing.
    // Still connected with an address: a session winding down reports no
    // address while "connecting", which withdraws the evidence but says
    // nothing against the relay (G3: four relayed players read `direct`).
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
            relay::relay_set(
                &candidates,
                reported.get(id).copied(),
                &others(id),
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
                by_endpoint.remove(old);
                // Its counters were steam.exe's, not the game's: drop them so
                // the relay never shows up in the game's "unattributed" list.
                traffic.remove(old);
                store.event(t, "relay_unattributed", &format!("{id} {old}"))?;
            }
            for new in want.iter().filter(|e| !view.relay_eps.contains(e)) {
                by_endpoint.insert(*new, *id);
                store.event(t, "relay_attributed", &format!("{id} {new}"))?;
            }
            view.relay_eps = want;
        }
        if view.relay_ip != ip {
            // The relay evidence was withdrawn while the session goes on (G2:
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
    let loc = site
        .map(|p| LatLon {
            lat: p.lat,
            lon: p.lon,
        })
        .or(g.as_ref().and_then(|g| g.location));
    let (distance_km, bound_ms) = match (ctx.home, loc) {
        (Some(h), Some(l)) => {
            let d = geo::great_circle_km(h, l);
            (Some(d), Some(geo::fiber_rtt_lower_bound_ms(d)))
        }
        _ => (None, None),
    };
    store.upsert_geo(
        id,
        GeoSubject::Relay,
        &GeoRow {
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
            distance_km,
            fiber_bound_ms: bound_ms,
            site: site.map(|p| p.code),
        },
    )?;
    view.relay_geo = Some(RelayGeo {
        site,
        geo: g,
        distance_km,
        bound_ms,
    });
    Ok(())
}

/// Write one `traffic` row per counted endpoint (peers, relays, the game's
/// other contacts): rates, running totals, the largest inbound gap, and for
/// wrapped relay endpoints the payload estimate. The STUN counters (running
/// totals) let `nrep%` be recomputed over any interval afterwards.
fn log_traffic(
    traffic: &HashMap<SocketAddrV4, Traffic>,
    side: &SteamSide,
    by_endpoint: &HashMap<SocketAddrV4, SteamId>,
    peers: &HashMap<SteamId, PeerView>,
    matcher: &StunMatcher,
    store: &Store,
    t: i128,
) -> Result<()> {
    for (ep, tr) in traffic {
        let owner = by_endpoint.get(ep).copied();
        let role = match owner.and_then(|id| peers.get(&id)) {
            Some(v) if v.is_relay_endpoint(ep) => Some(Role::of(stun_like(ep, traffic, side))),
            _ => None,
        };
        let direct = owner
            .and_then(|id| peers.get(&id))
            .is_some_and(|v| v.player_ep == Some(*ep) && v.state.remote != Some(*ep));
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
                // Not a shared relay remote, and not the player's own direct
                // stream: checks there test another path than the one in use.
                // Only a live player (an endpoint can outlast its session).
                by_endpoint.get(&m.remote).copied().filter(|id| {
                    peers.get(id).is_some_and(|v| {
                        live(v)
                            && !(v.shared_remote && v.state.remote == Some(m.remote))
                            && !(v.player_ep == Some(m.remote) && !v.is_relay_endpoint(&m.remote))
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
                        view.rtt.push(m.rtt_ms);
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
    by_endpoint: &HashMap<SocketAddrV4, SteamId>,
    store: &Store,
) -> Result<()> {
    let Some(rx) = &t.tcp_rx else {
        return Ok(());
    };
    while let Ok(raw) = rx.try_recv() {
        let s = bo.decode_tcp(&raw);
        // Outbound events must be steam.exe's; inbound ones were already
        // matched to steam.exe's connection by local port in `etw.rs` (the
        // kernel doesn't log steam.exe's PID on them).
        let outbound = matches!(s.kind, etw::TcpKind::Send | etw::TcpKind::Retransmit);
        if outbound && s.pid != steam_pid {
            continue;
        }
        if !by_endpoint.contains_key(&s.remote) {
            continue;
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
    if view.tcp_conn.as_ref().is_none_or(|c| c.remote != remote) {
        view.tcp_conn = None;
        let Some(row) = estats::find_connection(remote, steam_pid) else {
            return Ok(());
        };
        match estats::enable(&row) {
            Ok(()) => store.event(t, "tcp_estats_on", &format!("{id} {remote}"))?,
            Err(e) => {
                store.event(t, "tcp_estats_err", &format!("{id} {remote} enable {e}"))?;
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
            }
        }
        Err(e) => {
            // The connection closed or changed: look it up again next poll.
            store.event(t, "tcp_estats_err", &format!("{id} {remote} read {e}"))?;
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
/// value if present, otherwise leave the function early.
fn locate(
    view: &mut PeerView,
    id: SteamId,
    remote: SocketAddrV4,
    ctx: &RelayCtx<'_>,
    store: &Store,
) -> Result<()> {
    let (geodb, home) = (ctx.geodb, ctx.home);
    let ip = IpAddr::V4(*remote.ip());
    // Remember the address even if the lookup finds nothing, so it isn't
    // retried on every poll; a new address triggers a new lookup.
    view.geo_ip = Some(*remote.ip());
    view.min_exact_ms = None;
    view.geo = None;
    view.geo_alt = None;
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
        store.event(
            now_ns(),
            "player_network",
            &format!("{id} {}", k.log_name()),
        )?;
    }
    let Some(db) = geodb else { return Ok(()) };
    if let Some(g) = db.lookup(ip) {
        if let Some(g2) = ctx.geodb2.and_then(|d| d.lookup(ip))
            && geo::disagree(&g, &g2)
        {
            let c = |g: &GeoInfo| g.country.clone().unwrap_or_else(|| "?".into());
            store.event(
                now_ns(),
                "geo_disagree",
                &format!(
                    "{id} {}={} {}={}",
                    ctx.geo_labels.0,
                    c(&g),
                    ctx.geo_labels.1,
                    c(&g2)
                ),
            )?;
            view.geo_alt = Some(g2);
        }
        if let (Some(h), Some(loc)) = (home, g.location) {
            let d = geo::great_circle_km(h, loc);
            view.distance_km = Some(d);
            view.bound_ms = Some(geo::fiber_rtt_lower_bound_ms(d));
        }
        store.upsert_geo(
            id,
            GeoSubject::Peer,
            &GeoRow {
                country: g.country.as_deref(),
                // A player's city is not stored; the database's coordinates
                // are, for the distance and bound columns.
                city: None,
                lat: g.location.map(|l| l.lat),
                lon: g.location.map(|l| l.lon),
                accuracy_km: g.accuracy_km,
                distance_km: view.distance_km,
                fiber_bound_ms: view.bound_ms,
                site: None,
            },
        )?;
        view.geo = Some(g);
    }
    Ok(())
}

/// Format an optional number with `prec` decimals, or "-" when unknown.
/// `{x:.prec$}` takes the precision from the variable `prec`.
fn opt(v: Option<f64>, prec: usize) -> String {
    v.map(|x| format!("{x:.prec$}"))
        .unwrap_or_else(|| "-".into())
}

/// The relay's place: Valve's site code and city (e.g. `sea Seattle`), else
/// the GeoIP country and city. A relay is Valve's server, so its city is
/// always shown.
fn relay_label(r: &RelayGeo) -> String {
    match (r.site, &r.geo) {
        (Some(p), _) => format!("{} {}", p.code, p.desc.split(" (").next().unwrap_or(p.desc)),
        (None, Some(g)) => format!("? {}", geo::place_label(g, true)),
        (None, None) => "?".into(),
    }
}

/// How the player was linked, for the relay details.
fn player_line(v: &PeerView) -> String {
    let Some(l) = v.player_link else {
        return "not linked yet".into();
    };
    let how = match l.source {
        Source::Steam => "reported by Steam",
        Source::Credential => "by session ID (exact)",
        Source::Direct => "by stream timing",
        Source::Wrapper => "from the relay header (timing)",
    };
    format!("linked, {how}")
}

/// Write to the player history what this session newly shows about each
/// live player: their place (country and region, labelled when it is a VPN,
/// datacenter or satellite network's). Each value once per session
/// (`PeerView::hist_noted`).
fn note_history(
    h: &History,
    current: &[SteamId],
    peers: &mut HashMap<SteamId, PeerView>,
    t: i128,
) -> Result<()> {
    for id in current {
        let Some(v) = peers.get_mut(id) else { continue };
        let mut new: Vec<(&'static str, String)> = Vec::new();
        if let Some(g) = &v.geo {
            let mut place = geo::place_label(g, false);
            if let Some(k) = v.net_kind {
                place = format!("{place} {}", k.label());
            }
            new.push((history::PLACE, place));
        }
        for (kind, value) in new {
            if v.hist_noted.insert((kind, value.clone())) {
                h.note(*id, kind, &value, t)?;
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

/// Cut a label to `w` characters for a fixed-width column.
fn trunc(s: &str, w: usize) -> String {
    s.chars().take(w).collect()
}

#[allow(clippy::too_many_arguments)]
/// Redraw the live table.
///
/// The whole screen is built into one `String` and printed at once, which
/// avoids flicker. `\x1b[2J\x1b[H` is the ANSI escape sequence for "clear
/// screen, move cursor to top-left".
///
/// Below the peer table it lists, for relayed peers, the relay server and
/// each relay endpoint; then "unattributed" endpoints: addresses the game
/// exchanges packets with that no Steam session claims (matchmaking servers,
/// or peers missing from the coplay list). Players' addresses are hidden.
fn draw(
    peers: &HashMap<SteamId, PeerView>,
    current: &[SteamId],
    traffic: &HashMap<SocketAddrV4, Traffic>,
    side: &SteamSide,
    by_endpoint: &HashMap<SocketAddrV4, SteamId>,
    matcher: &StunMatcher,
    ctx: &RelayCtx<'_>,
    etw_on: bool,
    tcp: Option<&TcpPaths>,
    relay_header: &str,
    game: &GameHook,
    status: &[String],
) {
    let det = &ctx.detectors;
    let t_now = now_ns();
    let mut out = String::new();
    out.push_str("\x1b[2J\x1b[H");
    out.push_str(&format!(
        "DS3SessionManager - passive monitor (Ctrl+C to stop); relay header reading: {relay_header}\n"
    ));
    out.push_str(&format!(
        "RTT/jit/pps/nrep = {} (ETW); player/relay_loc/km/bound/infl = {} (GeoIP); '-' = {}\n\
         sd/ipdv = RTT variation; jit = RFC 3550 jitter of the player's 12 Hz inbound stream (ms)\n\
         player = the player's own rough location; relay_loc = the Valve relay in use; km/bound/infl are to the player\n\
         {}\n",
        Provenance::Measured.as_str(),
        Provenance::Estimated.as_str(),
        Provenance::Unknown.as_str(),
        game.legend()
    ));
    for line in status {
        out.push_str(line);
        out.push('\n');
    }
    if !status.is_empty() {
        out.push('\n');
    }
    // No address column; the player column fits country and province/state.
    let (remote_head, loc_w) = ("", 22);
    // The optional hook's column (empty here), with its separator.
    let char_head = game.char_head();
    out.push_str(&format!(
        "{:<17} {:<16} {char_head}{:<3} {:<5} {:<4} {remote_head}{:>6} {:>6} {:>6} {:>6} {:>6} {:>5} {:>5} {:>7} {:>7} {:<loc_w$} {:<14} {:>6} {:>6} {:>5}\n",
        "steam_id", "name", "st", "relay", "via", "last", "med", "p95", "sd", "ipdv",
        "jit", "nrep%", "pps_in", "pps_out", "player", "relay_loc", "km", "bound", "infl"
    ));
    for id in current {
        let Some(v) = peers.get(id) else { continue };
        // On Steam's TCP fallback (on unless `--no-tcp`), the row is measured from TCP:
        // jitter from the framed stream, the loss column shows outbound
        // resends, and RTT comes from Windows' TCP statistics (whole ms).
        // Otherwise UDP, as always.
        let tcp_path = if v.on_tcp {
            tcp.zip(v.state.remote).and_then(|(tp, r)| tp.path(&r))
        } else {
            None
        };
        let s = if tcp_path.is_some() {
            v.tcp_rtt.summary()
        } else {
            v.rtt.summary()
        };
        let st = if v.state.active && path_unseen(v.unseen_since, t_now) {
            "A!"
        } else if v.state.active {
            "A"
        } else if v.state.connecting {
            "C"
        } else {
            "-"
        };
        // `B`: this account has blocked the player on Steam.
        let st = format!("{st}{}", if v.blocked { "B" } else { "" });
        let stun_ep = v.stun_endpoint(matcher);
        let remote = "";
        let relayed = v.evidence.relayed(det);
        let inferred = !v.relay_eps.is_empty()
            || !v.session_relays.is_empty()
            || v.evidence.remote_is_relay(det);
        let relay_col = match (relayed, inferred) {
            (true, true) => "yes*",
            (true, false) => "yes",
            _ => "no",
        };
        let noreply = stun_ep.filter(|_| !v.shared_remote).and_then(|r| {
            let c = matcher.counters(&r);
            (c.requests > 0)
                .then(|| 100.0 * (c.requests.saturating_sub(c.matched)) as f64 / c.requests as f64)
        });
        let eps = v.endpoints();
        let (pin, pout) = peer_pps(v, traffic, side, t_now);
        let mut jit = peer_jitter(&eps, traffic, side, t_now, matcher.reply_size());
        // The player's own forwarded packets, counted per player: exact even
        // when their relay endpoint carries other players too.
        if let Some((_, wj)) = v.wrapped_in.reading(t_now)
            && (v.relay_eps.is_empty() || v.shared_remote || jit.is_none())
        {
            jit = wj.or(jit);
        }
        let (relay_col, loss_col, pin, pout, jit) = match tcp_path {
            Some(p) => (
                "tcp",
                p.retransmit_share(t_now)
                    .map_or("-".into(), |x| format!("{:.0}r", 100.0 * x)),
                Some(p.rate_in.rate(t_now)),
                Some(p.rate_out.rate(t_now)),
                stream_stats(&p.jit_in, t_now).map(|j| j.jitter_ms),
            ),
            None => (relay_col, opt(noreply, 0), pin, pout, jit),
        };
        // Two separate places: the player's (country and province/state)
        // and the Valve relay in use, if any.
        let mut player = v
            .geo
            .as_ref()
            .map_or_else(|| "-".into(), |g| geo::place_label(g, false));
        if let Some(k) = v.net_kind {
            player = format!("{player} {}", k.label());
        }
        if v.shared_exit.is_some() {
            player.push_str(" shared");
        }
        if v.inflated {
            player.push_str(" infl+");
        }
        if v.geo_alt.is_some() {
            player.push_str(" geo?");
        }
        let relay_loc = v.relay_geo.as_ref().map_or_else(|| "-".into(), relay_label);
        let (km, bound) = (v.distance_km, v.bound_ms);
        // A typical ping below the fiber bound means GeoIP's place can't be
        // the player's (`geo::max_distance_km`).
        let loc_bad = matches!((s, v.bound_ms), (Some(s), Some(b)) if s.median < b);
        let infl = match (s, v.bound_ms, &v.geo) {
            (Some(s), Some(b), Some(_)) if b > 0.5 && v.net_kind.is_none() && !loc_bad => {
                Some(s.median / b)
            }
            _ => None,
        };
        let infl_col = if loc_bad { "loc?".into() } else { opt(infl, 1) };
        let name: String = v
            .persona
            .clone()
            .unwrap_or_else(|| "?".into())
            .chars()
            .take(16)
            .collect();
        // The optional hook's column (empty here).
        let char_col = game.char_cell(*id);
        out.push_str(&format!(
            "{:<17} {:<16} {char_col}{:<3} {:<5} {:<4} {remote}{:>6} {:>6} {:>6} {:>6} {:>6} {:>5} {:>5} {:>7} {:>7} {:<loc_w$} {:<14} {:>6} {:>6} {:>5}\n",
            id.to_string(),
            name,
            st,
            relay_col,
            v.evidence.letters(),
            opt(s.map(|s| s.last), 1),
            opt(s.map(|s| s.median), 1),
            opt(s.map(|s| s.p95), 1),
            opt(s.map(|s| s.stddev), 1),
            opt(s.map(|s| s.ipdv), 1),
            opt(jit, 1),
            loss_col,
            opt(pin, 0),
            opt(pout, 0),
            trunc(&player, loc_w),
            trunc(&relay_loc, 14),
            opt(km, 0),
            opt(bound, 1),
            infl_col,
        ));
    }
    // The optional hook's extra rows (none here).
    let game_rows = game.extra_rows(&mut out);
    if current.is_empty() && !game_rows {
        out.push_str("(no active P2P sessions)\n");
    }
    // The optional hook's alerts (none here).
    game.alerts(&mut out);
    let shown: Vec<(SteamId, &PeerView)> = current
        .iter()
        .filter_map(|id| peers.get(id).map(|v| (*id, v)))
        .collect();
    for (_, v) in shown
        .iter()
        .filter(|(_, v)| v.state.active && path_unseen(v.unseen_since, t_now))
    {
        let name = v.persona.clone().unwrap_or_else(|| "?".into());
        let secs = v.unseen_since.map_or(0, |s| (t_now - s) / 1_000_000_000);
        out.push_str(&format!(
            "A! {name}: Steam says the session is active, but no UDP has arrived from them for {secs} s. \
             The traffic has probably moved somewhere ds3sm can't see (Steam's TCP fallback is followed \
             unless --no-tcp is set); RTT, jit and nrep% are stale.\n"
        ));
    }
    if shown.iter().any(|(_, v)| v.on_tcp) {
        out.push_str(
            "tcp = Steam moved this connection to its TCP fallback (direct, not a relay): RTT is the lowest of \
             Windows' own TCP measurements over 10 s (whole ms); jit includes TCP's resend delay; nrep% shows outbound resends (r)\n",
        );
    }
    let any_relayed = shown.iter().any(|(_, v)| v.evidence.relayed(det));
    if any_relayed {
        out.push_str(&format!(
            "via: relay evidence (F Steam flag, P traffic pattern, A ASN, L Valve list; deciding: {det})\n\
             yes* = relayed, relay endpoints inferred by ds3sm; yes = Steam's flag only, relay not found\n"
        ));
    }
    if shown
        .iter()
        .any(|(_, v)| v.geo.is_none() && v.relay_geo.is_some())
    {
        out.push_str("player '-' on a relayed row: the player's location isn't known yet\n");
    }
    for (_, v) in shown.iter().filter(|(_, v)| v.shared_remote) {
        let name = v.persona.clone().unwrap_or_else(|| "?".into());
        out.push_str(&format!(
            "shared relay: {name} uses the same relay endpoint as another player; their checks can't be told apart by \
             size and timing there, so only exact (relay header reading) ping samples count, and nrep% is held back\n"
        ));
    }
    // Blocked players: whether the block is being enforced (`enforce.rs`).
    for (_, v) in shown.iter().filter(|(_, v)| v.blocked) {
        let name = v.persona.clone().unwrap_or_else(|| "?".into());
        let why = match &v.local_block {
            Some(n) if n.is_empty() => "on your ds3sm block list".to_string(),
            Some(n) => format!("on your ds3sm block list ({n})"),
            None => "you blocked this player on Steam".to_string(),
        };
        out.push_str(&if v.enforced > 0 {
            format!(
                "BLOCKED {name}: {why}; enforcing with {} firewall rule(s) on every known path\n",
                v.enforced
            )
        } else {
            format!("BLOCKED {name}: {why}; no path to block yet (or enforcement off)\n")
        });
    }
    // Returning players (`history.rs`).
    for (_, v) in shown.iter() {
        if let Some(p) = &v.prior {
            let name = v.persona.clone().unwrap_or_else(|| "?".into());
            out.push_str(&history::prior_line(&name, p, v.persona.as_deref()));
            out.push('\n');
        }
    }
    // Sessions whose two directions take different paths.
    for (_, v) in shown.iter() {
        let Some(dir) = v.one_sided else { continue };
        let name = v.persona.clone().unwrap_or_else(|| "?".into());
        let relay = v
            .relay_geo
            .as_ref()
            .map_or_else(|| "a relay".into(), |r| format!("relay {}", relay_label(r)));
        let ping = v
            .rtt
            .summary()
            .map_or_else(|| "?".into(), |s| format!("{:.0} ms", s.median));
        let text = match dir {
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
        out.push_str(&format!(
            "ONE-SIDED {name}: {text}. Whoever's packets take the faster path is seen sooner.\n"
        ));
    }
    // Where GeoIP can't be trusted, the ping still caps the distance.
    for (_, v) in shown.iter() {
        let s = v.rtt.summary();
        let loc_bad = matches!((s, v.bound_ms), (Some(s), Some(b)) if s.median < b);
        if v.net_kind.is_none() && !loc_bad {
            continue;
        }
        let name = v.persona.clone().unwrap_or_else(|| "?".into());
        let what = match v.net_kind {
            Some(NetKind::Vpn) => "on a listed VPN network",
            Some(NetKind::Datacenter) => {
                "in a datacenter (a VPN, cloud server or gaming accelerator)"
            }
            Some(NetKind::Satellite) => "a satellite ISP's (located at its ground station)",
            None => "a place the ping rules out",
        };
        // Above half the Earth's circumference the cap rules nothing out.
        // The lowest exact ping for this address, so the cap doesn't drift
        // with the sliding window (paired-by-size samples can alias low, so
        // they only stand in until exact ones arrive).
        let cap = v
            .min_exact_ms
            .or(s.map(|s| s.min))
            .and_then(geo::useful_distance_cap_km)
            .map_or_else(String::new, |km| {
                format!("; from the ping, the player is within {km:.0} km")
            });
        out.push_str(&format!(
            "{name}: the address is {what}, so the player's own location is unknown and infl is left out{cap}\n"
        ));
    }
    // The optional hook's per-player alerts (none here).
    game.peer_alerts(&shown, &mut out, t_now);
    // Places the two GeoIP databases disagree on.
    let precise = false; // country and province/state only
    for (_, v) in shown.iter() {
        if let (Some(a), Some(b)) = (&v.geo, &v.geo_alt) {
            let name = v.persona.clone().unwrap_or_else(|| "?".into());
            out.push_str(&format!(
                "{name}: location uncertain, the databases disagree: {} says {}, {} says {}\n",
                ctx.geo_labels.0,
                geo::place_label(a, precise),
                ctx.geo_labels.1,
                geo::place_label(b, precise)
            ));
        }
    }
    // The two signals from ds3sm's own data (labelled, never called certain).
    for (_, v) in shown.iter() {
        let name = v.persona.clone().unwrap_or_else(|| "?".into());
        if let Some(n) = v.shared_exit {
            out.push_str(&format!(
                "{name}: shared exit, this address has carried {n} different players (this run or earlier): \
                 likely a VPN, or a mobile carrier's or household's shared address\n"
            ));
        }
        if v.inflated {
            let s = v.rtt.summary();
            let detail = match (s, v.bound_ms, v.distance_km) {
                (Some(s), Some(b), Some(km)) => format!(
                    " (lowest ping {:.0} ms against {:.1} ms for {km:.0} km)",
                    s.min, b
                ),
                _ => String::new(),
            };
            out.push_str(&format!(
                "{name}: inflated ping{detail}: likely a VPN exit far from the player, or a long detour\n"
            ));
        }
    }

    // Relay details: the relay server and every endpoint counted for the peer.
    for (_, v) in shown.iter().filter(|(_, v)| v.relay_ip.is_some()) {
        let Some(rip) = v.relay_ip else { continue };
        let name = v.persona.clone().unwrap_or_else(|| "?".into());
        let place = match &v.relay_geo {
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
                    .geo
                    .as_ref()
                    .map(|g| {
                        format!(
                            "GeoIP {} {}",
                            g.country.as_deref().unwrap_or("?"),
                            g.city.as_deref().unwrap_or("")
                        )
                    })
                    .unwrap_or_default();
                let km = match (r.distance_km, r.bound_ms) {
                    (Some(d), Some(b)) => format!("; {d:.0} km away, bound {b:.1} ms"),
                    _ => String::new(),
                };
                format!("{site}; {g}{km}")
            }
            None => "location unknown".into(),
        };
        out.push_str(&format!(
            "\nRelay for {name}: {rip} ({place}); evidence {}\n",
            v.evidence.log_detail()
        ));
        out.push_str(&format!("  player location: {}\n", player_line(v)));
        out.push_str(&format!(
            "  {:<21} {:<8} {:<5} {:>6} {:>6} {:>9} {:>9} {:>11} {:>11}\n",
            "endpoint",
            "role",
            "site",
            "pps_in",
            "out",
            "KB_in",
            "KB_out",
            "payload_in",
            "payload_out"
        ));
        // Every relay endpoint, on any host or site (the two allocations
        // of a relayed session can sit on different relay hosts).
        let mut eps: Vec<SocketAddrV4> = v
            .endpoints()
            .into_iter()
            .filter(|e| v.is_relay_endpoint(e))
            .collect();
        eps.sort();
        for e in eps {
            let (pin, pout) = ep_rates(&e, traffic, side, t_now);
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
            let pay = relay::payload_estimate(role, bi, ni, bo, no);
            let kb = |b: u64| format!("{:.1}", b as f64 / 1024.0);
            let tag = if Some(e) == v.state.remote {
                format!("{}(S)", if role == Role::Stun { "stun" } else { "wrap" })
            } else if role == Role::Stun {
                "stun".into()
            } else {
                "wrapped".into()
            };
            let site = valve::site(*e.ip()).map(|p| p.code).unwrap_or("-");
            out.push_str(&format!(
                "  {:<21} {:<8} {:<5} {:>6.0} {:>6.0} {:>9} {:>9} {:>11} {:>11}\n",
                e.to_string(),
                tag,
                site,
                pin,
                pout,
                kb(bi),
                kb(bo),
                pay.map(|p| kb(p.0)).unwrap_or_else(|| "-".into()),
                pay.map(|p| kb(p.1)).unwrap_or_else(|| "-".into()),
            ));
        }
        out.push_str(
            "  (S) = Steam's reported remote; payload = KB minus relay headers (44 B in, 64 B out per packet; estimated)\n",
        );
    }

    if etw_on && any_relayed {
        // Game-rate steam.exe endpoints that no peer claims (e.g. with
        // several relayed peers, whose relay traffic can't be split).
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
        if !rows.is_empty() {
            out.push_str("\nUnattributed relay-like endpoints (steam.exe, game-rate traffic):\n");
        }
        for (ep, pin, pout) in rows.into_iter().take(5) {
            let s = side.rtt.get(&ep).and_then(|r| r.summary());
            out.push_str(&format!(
                "  {:<21} pps in {:>4.0} out {:>4.0}  RTT med {:>6} p95 {:>6}\n",
                show_ep(ep, valve::is_relay_address(*ep.ip())),
                pin,
                pout,
                opt(s.map(|s| s.median), 1),
                opt(s.map(|s| s.p95), 1),
            ));
        }
    }
    if etw_on {
        // Endpoints the game talks to that no Steam session claims
        // (matchmaking servers, peers missing from the coplay list), with
        // the network that owns each address when the ASN database is loaded.
        let mut other: Vec<(&SocketAddrV4, &Traffic)> = traffic
            .iter()
            .filter(|(ep, _)| !by_endpoint.contains_key(ep))
            .collect();
        other.sort_by_key(|(_, t)| std::cmp::Reverse(t.pkts_in + t.pkts_out));
        if !other.is_empty() {
            out.push_str("\nOther UDP endpoints of the game (unattributed):\n");
            for (ep, t) in other.into_iter().take(6) {
                let owner = ctx
                    .asn
                    .and_then(|db| db.lookup(IpAddr::V4(*ep.ip())))
                    .map(|(n, org)| format!("  AS{n} {}", org.unwrap_or_default()))
                    .unwrap_or_default();
                out.push_str(&format!(
                    "  {:<21} in {:>7} pkts  out {:>7} pkts  max_gap {:>6.0} ms{owner}\n",
                    show_ep(*ep, valve::is_relay_address(*ep.ip())),
                    t.pkts_in,
                    t.pkts_out,
                    t.max_gap_in_ns as f64 / 1e6
                ));
            }
        }
    }
    print!("{out}");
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    /// Run 1b: a direct sighting is ~30 pps inbound while this PC sends only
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
        // A timing guess could be another player's stream (Run 1 bug).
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
        // G4: the stream was Steam's remote, already counted for the player,
        // and was logged as attributed on every poll.
        assert_eq!(newly_counted(Some(ep), Some(me), me), None);
        assert_eq!(newly_counted(Some(ep), None, me), Some(ep));
        assert_eq!(newly_counted(None, None, me), None);
    }

    #[test]
    fn one_sided_counts_only_after_the_hold() {
        use OneSided::{TheirsDirect as Theirs, YoursDirect as Yours};
        let s = 1_000_000_000i128;
        let mut seen = None;
        // G4: a 10 s overlap while Steam switches paths never counts.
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

    /// E3 C2: Steam said "active" while the traffic had left UDP. The path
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

    /// G3: Steam named no relay; one relay endpoint became active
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

    /// G3: a player moved to the next port before the link; the stream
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
        let mut unowned = HashMap::new();
        let mut t = 0;
        while t < 10_000 * MS {
            credit_wrapped(&mut peers, &mut unowned, old, 161, t);
            t += 40 * MS;
        }
        peers.get_mut(&id).unwrap().player_link = Some(playerip::Link {
            ip: *old.ip(),
            source: playerip::Source::Wrapper,
        });
        assert_eq!(
            credit_wrapped(&mut peers, &mut unowned, new, 161, t),
            Some(id)
        );
        assert!(unowned.is_empty());
        assert_eq!(peers[&id].wrapped_in.pkts, 251);
    }

    /// G1/G2: a wrapped-only player's address is linked ~21 s into the
    /// session. The packets before that wait under the address and are
    /// handed to the player at the link, and an address nobody claims is
    /// still logged (without a player) so missed streams show up.
    #[test]
    fn wrapped_packets_before_the_link_are_handed_over() {
        const MS: i128 = 1_000_000;
        let relay: SocketAddrV4 = "155.133.230.36:4379".parse().unwrap();
        let addr: SocketAddrV4 = "198.51.100.9:51609".parse().unwrap();
        let stray: SocketAddrV4 = "203.0.113.7:40000".parse().unwrap();
        let id = SteamId(1);
        let mut peers: HashMap<SteamId, PeerView> = HashMap::new();
        peers.insert(id, PeerView::new(state(true, relay), 20));
        let mut unowned = HashMap::new();
        // 20 s of a 12 Hz stream before the link: nobody owns it.
        let mut t = 0;
        while t < 20_000 * MS {
            assert_eq!(credit_wrapped(&mut peers, &mut unowned, addr, 161, t), None);
            credit_wrapped(&mut peers, &mut unowned, stray, 161, t);
            t += 83 * MS;
        }
        assert!(peers[&id].wrapped_in.reading(t).is_none());
        assert_eq!(unowned[&addr].pkts, 241);
        // The link arrives; the next packet takes the waiting stream along.
        peers.get_mut(&id).unwrap().player_link = Some(playerip::Link {
            ip: *addr.ip(),
            source: playerip::Source::Wrapper,
        });
        assert_eq!(
            credit_wrapped(&mut peers, &mut unowned, addr, 161, t),
            Some(id)
        );
        let w = &peers[&id].wrapped_in;
        assert_eq!(w.pkts, 242);
        assert!(w.reading(t).is_some_and(|(_, j)| j.is_some()));
        assert!(!unowned.contains_key(&addr));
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

    /// T5/T6, relay mode B: the relay forwarding packets wrapped with a live
    /// player's address belongs to that player's session, with any number
    /// of other relayed players; never for a departed player or an address
    /// two players share.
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
        add_session_relay(&mut r.peers, a, relay, "wrapper", &r.store).unwrap();
        add_session_relay(&mut r.peers, a, relay, "wrapper", &r.store).unwrap();
        // Steam's own remote is never listed again.
        add_session_relay(&mut r.peers, a, g2, "wrapper", &r.store).unwrap();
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
        add_session_relay(&mut r.peers, a, late, "wrapper", &r.store).unwrap();
        assert_eq!(r.peers[&a].session_relays, vec![relay]);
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
            }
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

    /// A host in the Seattle relay site's /24 (not a real relay address).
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
        assert!(g.distance_km.unwrap() > 50.0); // Paris to Seattle site
        assert_eq!(v.endpoints(), vec![relay(4379), relay(4380)]);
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
