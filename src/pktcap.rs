//! Reads connection metadata from packets with **Windows Packet Monitor**
//! (`pktmon`, built into Windows), through its ETW provider
//! `Microsoft-Windows-PktMon`. Windows only; needs administrator rights.
//!
//! Why Packet Monitor: the older NDIS capture provider
//! (`Microsoft-Windows-NDIS-PacketCapture`) delivered no packets at all on the
//! test PC, not even to Windows' own `netsh trace` or NetEventPacketCapture
//! sessions, while Packet Monitor captured every UDP packet with none lost
//! and its events reached ds3sm's own session (self-test).
//!
//! Unlike the kernel UDP events in `etw.rs`, this provider delivers packet
//! **bytes**. Only connection metadata is read from them, never game data
//! (`gturn.rs` has the formats):
//! - from a Valve relay address: the header's source attribute, and the
//!   credential in the relay's answers to this PC's connectivity checks;
//! - from any other public address: the credential in a connectivity check
//!   (a 56-byte binding request);
//! - **exact ping**: this PC's own checks (send path) and their answers,
//!   paired by the check's 16-byte transaction ID (see [`Pairer`]), on
//!   public paths and to a player on the same LAN (see [`on_frame`]).
//!
//! Every other byte, and every other packet, is dropped in the callback.
//! Nothing but [`Seen`] values (time, addresses, credentials, RTT) leaves it.
//!
//! Cost control:
//! - Packet Monitor captures UDP only, 192 bytes per packet, at the network
//!   adapters only ([`Pktmon`]); only its packet event (160) is enabled, and
//!   frames are dropped unless they carry one of the formats above;
//! - the monitor watches [`Capture::events`] and stops the capture while the
//!   PC moves more packets than [`MAX_EVENTS_PER_S`] (a download, say),
//!   then tries again later.
//!
//! Off with `monitor --no-relay-header`.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, channel};

use anyhow::{Context, Result, anyhow};
use ferrisetw::EventRecord;
use ferrisetw::parser::Parser;
use ferrisetw::provider::{EventFilter, Provider};
use ferrisetw::schema_locator::SchemaLocator;
use ferrisetw::trace::UserTrace;

use crate::{geo, gturn, valve};

/// `Microsoft-Windows-PktMon` (Windows Packet Monitor).
const PKTMON_PROVIDER: &str = "4d4f80d9-c8bd-4d73-bb5b-19c90402c5ac";
/// Packet Monitor's packet event, with the (trimmed) frame in `Payload`.
const EVENT_PACKET: u16 = 160;
/// Its keyword for packet payload events.
const KW_PAYLOAD: u64 = 0x10;
/// How long a sent check waits for its answer. Beyond the ~487 ms check
/// interval that limits size-and-timing pairing: one run had answers up to
/// 2.3 s.
const MAX_WAIT_NS: i128 = 5_000_000_000;
/// Bound on checks waiting for an answer (old ones are dropped first).
const MAX_PENDING: usize = 4096;
/// UDP packet events per second above which the capture is paused. One run
/// averaged ~830/s with brief bursts to 9,000–15,000/s from
/// other programs' UDP (Steam's own peaked under 100/s), which a 5,000 limit
/// paused for minutes at a time. The callback's per-packet work is small; the
/// limit only stops runaway cost (a large UDP download, say).
pub const MAX_EVENTS_PER_S: u64 = 30_000;
/// FILETIME of the Unix epoch, in 100 ns units (as in `etw.rs`).
const FILETIME_UNIX_EPOCH: i64 = 116_444_736_000_000_000;

/// What one received packet tells about a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seen {
    /// A relay's data indication and its source attribute. `relay` is the
    /// relay endpoint that forwarded it: the endpoint carrying that player's
    /// session.
    ///
    /// `size` is the wrapped packet's wire length (for the player's stream
    /// rate and jitter on a relay endpoint shared by several players); `cred`
    /// is this PC's credential when the wrapped packet is a connectivity
    /// check (exact attribution of that session's checks).
    Wrapped {
        t_ns: i128,
        relay: SocketAddrV4,
        source: SocketAddrV4,
        size: u32,
        cred: Option<gturn::Cred>,
    },
    /// A relay's answer to this PC's check: `cred` is this PC's credential
    /// for the session carried on `relay`.
    RelayCred {
        t_ns: i128,
        relay: SocketAddrV4,
        cred: gturn::Cred,
    },
    /// A check from `player` naming this PC's credential.
    PlayerCred {
        t_ns: i128,
        player: SocketAddrV4,
        cred: gturn::Cred,
    },
    /// An exact round trip: this PC's check to `remote` (in the session using
    /// this PC's credential `cred`) and its answer, matched by transaction ID.
    Rtt {
        t_ns: i128,
        remote: SocketAddrV4,
        cred: gturn::Cred,
        rtt_ns: i128,
    },
}

/// Pairs this PC's checks with their answers by transaction ID.
///
/// Size-and-timing pairing (`stun.rs`) can't tell which request an answer
/// belongs to, so a round trip longer than Steam's ~487 ms check interval
/// reads as a short one (in one run, a VPN player at 506–511 ms read as a
/// 28 ms median), and two sessions on one relay endpoint get mixed. The ID makes
/// the pairing exact; the request's USERNAME names the session.
#[derive(Default)]
pub struct Pairer {
    pending: HashMap<[u8; 16], (i128, SocketAddrV4, gturn::Cred)>,
}

impl Pairer {
    /// A datagram on the send path (already found in its frame, so the
    /// frame is parsed once): remember this PC's checks.
    pub fn sent(&mut self, u: &gturn::Udp<'_>, t_ns: i128) {
        // A request names the receiver's credential, then this PC's.
        let Some((gturn::BINDING_REQUEST, _, mine)) = gturn::check_username(u.payload) else {
            return;
        };
        if self.pending.len() >= MAX_PENDING {
            self.pending.retain(|_, (t, _, _)| t_ns - *t <= MAX_WAIT_NS);
            if self.pending.len() >= MAX_PENDING {
                self.pending.clear();
            }
        }
        // The first sighting wins (a frame can be captured at two layers).
        self.pending
            .entry(txid(u.payload))
            .or_insert((t_ns, u.dst, mine));
    }

    /// A received datagram: an exact RTT if it answers a remembered check
    /// from the same endpoint in time. An answer from another endpoint
    /// leaves the check pending, so it can't use up the true answer.
    pub fn answered(&mut self, u: &gturn::Udp<'_>, t_ns: i128) -> Option<Seen> {
        let (gturn::BINDING_SUCCESS, _, _) = gturn::check_username(u.payload)? else {
            return None;
        };
        let id = txid(u.payload);
        if self.pending.get(&id)?.1 != u.src {
            return None;
        }
        let (t0, _, cred) = self.pending.remove(&id)?;
        let rtt_ns = t_ns - t0;
        (0..=MAX_WAIT_NS).contains(&rtt_ns).then_some(Seen::Rtt {
            t_ns,
            remote: u.src,
            cred,
            rtt_ns,
        })
    }
}

/// The 16 bytes after the type and length: the classic STUN transaction ID
/// (which also covers an RFC 5389 cookie and 96-bit ID).
fn txid(p: &[u8]) -> [u8; 16] {
    let mut id = [0u8; 16];
    if let Some(b) = p.get(4..20) {
        id.copy_from_slice(b);
    }
    id
}

/// A running capture session. Stops when dropped.
pub struct Capture {
    _trace: UserTrace,
    /// Packet Monitor, if ds3sm started it; stopped after the trace.
    pktmon: Option<Pktmon>,
    pub rx: Receiver<Seen>,
    /// Packet events seen (all packets, before any filtering).
    pub events: Arc<AtomicU64>,
    /// Packets that produced a [`Seen`].
    pub wrapped: Arc<AtomicU64>,
}

fn is_public_remote(ip: std::net::Ipv4Addr) -> bool {
    !geo::is_non_public(ip.into()) && !valve::is_relay_address(ip)
}

/// What one captured frame tells, if anything. Pure, so the rule is easy to
/// follow and test.
#[cfg(test)]
fn classify(frame: &[u8], t_ns: i128) -> Option<Seen> {
    classify_udp(&gturn::frame_udp(frame)?, t_ns)
}

/// [`classify`] for a datagram already found in its frame (the callback
/// parses each frame once).
fn classify_udp(u: &gturn::Udp<'_>, t_ns: i128) -> Option<Seen> {
    if valve::is_relay_address(*u.src.ip()) {
        if let Some(ind) = gturn::indication(u.payload, u.wire_len) {
            return is_public_remote(*ind.source.ip()).then_some(Seen::Wrapped {
                t_ns,
                relay: u.src,
                source: ind.source,
                size: u.wire_len as u32,
                cred: ind.cred,
            });
        }
        // The answer echoes the check's USERNAME: relay's credential, then this PC's.
        let (t, _, mine) = gturn::check_username(u.payload)?;
        return (t == gturn::BINDING_SUCCESS).then_some(Seen::RelayCred {
            t_ns,
            relay: u.src,
            cred: mine,
        });
    }
    if !is_public_remote(*u.src.ip()) {
        return None;
    }
    // A check naming this PC's credential first.
    let (t, mine, _) = gturn::check_username(u.payload)?;
    (t == gturn::BINDING_REQUEST).then_some(Seen::PlayerCred {
        t_ns,
        player: u.src,
        cred: mine,
    })
}

/// One captured frame, either way: this PC's checks go to `pairer`; a
/// received frame yields what [`classify`] reads and any exact RTT.
///
/// Direction from the addresses: this PC sits behind a home router, so a
/// private source with a public destination is this PC sending, and a
/// public source is a packet received. (A PC with a public address of its
/// own isn't supported by the exact features yet.) When both ends are
/// non-public (a player on the same LAN or a virtual LAN), the routing
/// table decides: `source_toward(ip)` is the address this PC sends from to
/// reach `ip`, so only an end that is this PC's own address counts as this
/// PC. A check between two other hosts, or one the table can't place, is
/// dropped. [`classify`] still ignores LAN senders: LAN senders give RTT
/// only.
fn on_frame(
    frame: &[u8],
    t_ns: i128,
    pairer: &mut Pairer,
    source_toward: &mut impl FnMut(Ipv4Addr) -> Option<Ipv4Addr>,
) -> [Option<Seen>; 2] {
    let Some(u) = gturn::frame_udp(frame) else {
        return [None, None];
    };
    let (src, dst) = (*u.src.ip(), *u.dst.ip());
    let private = |ip: Ipv4Addr| geo::is_non_public(ip.into());
    if private(src) {
        if !private(dst) {
            pairer.sent(&u, t_ns);
            return [None, None];
        }
        // Only checks are worth a routing lookup; other LAN traffic is common.
        if src == dst || gturn::check_username(u.payload).is_none() {
            return [None, None];
        }
        if source_toward(dst) == Some(src) {
            pairer.sent(&u, t_ns);
            return [None, None];
        }
        if source_toward(src) != Some(dst) {
            return [None, None];
        }
    }
    [classify_udp(&u, t_ns), pairer.answered(&u, t_ns)]
}

/// How long a routing answer is reused.
const ROUTE_TTL: std::time::Duration = std::time::Duration::from_secs(30);
/// Bound on remembered routing answers.
const MAX_ROUTES: usize = 256;
/// Fresh routing lookups allowed per second. Each one opens a socket inside
/// the capture callback, so a LAN host spraying check-shaped packets from
/// many (spoofed) private addresses can't make every packet cost one.
const ROUTE_LOOKUPS_PER_S: u32 = 20;

/// This PC's source address toward a LAN address, from the routing table,
/// remembered for [`ROUTE_TTL`] (checks arrive a few times a second).
#[derive(Default)]
struct Routes {
    cache: HashMap<Ipv4Addr, (Option<Ipv4Addr>, std::time::Instant)>,
    /// Start of the current one-second lookup budget, and lookups used in it.
    budget: Option<(std::time::Instant, u32)>,
}

impl Routes {
    fn source_toward(&mut self, ip: Ipv4Addr) -> Option<Ipv4Addr> {
        self.source_toward_at(ip, std::time::Instant::now(), route_source)
    }

    /// [`Routes::source_toward`] with the clock and the lookup given. A
    /// miss that can't be looked up (cache full of live answers, or this
    /// second's budget spent) gives `None` and isn't remembered, so the
    /// address is looked up once there is room again.
    fn source_toward_at(
        &mut self,
        ip: Ipv4Addr,
        now: std::time::Instant,
        lookup: impl FnOnce(Ipv4Addr) -> Option<Ipv4Addr>,
    ) -> Option<Ipv4Addr> {
        if let Some(&(src, at)) = self.cache.get(&ip)
            && now.duration_since(at) < ROUTE_TTL
        {
            return src;
        }
        if self.cache.len() >= MAX_ROUTES {
            self.cache
                .retain(|_, &mut (_, at)| now.duration_since(at) < ROUTE_TTL);
            if self.cache.len() >= MAX_ROUTES {
                return None;
            }
        }
        let used = match self.budget {
            Some((start, n)) if now.duration_since(start) < std::time::Duration::from_secs(1) => n,
            _ => {
                self.budget = Some((now, 0));
                0
            }
        };
        if used >= ROUTE_LOOKUPS_PER_S {
            return None;
        }
        if let Some((_, n)) = self.budget.as_mut() {
            *n = used + 1;
        }
        let src = lookup(ip);
        self.cache.insert(ip, (src, now));
        src
    }
}

/// Ask the routing table which local address reaches `ip`: connecting a UDP
/// socket picks the route and source address but sends nothing.
fn route_source(ip: Ipv4Addr) -> Option<Ipv4Addr> {
    let s = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    s.connect((ip, 9)).ok()?;
    match s.local_addr().ok()? {
        std::net::SocketAddr::V4(a) if !a.ip().is_unspecified() => Some(*a.ip()),
        _ => None,
    }
}

/// Windows Packet Monitor, started and stopped by ds3sm when it isn't
/// already running (`pktmon.exe`, built into Windows 10 2004 and later).
///
/// Started with a UDP-only filter, packets trimmed to [`PKT_SIZE`] bytes, at
/// the network adapters only (one copy per packet instead of one per stack
/// layer), and an in-memory log, so it writes nothing while running. If
/// Packet Monitor was already running (someone else's capture), ds3sm only
/// listens and leaves it alone; one left by a ds3sm that was stopped hard
/// is stopped and replaced ([`take_over`]). Stopped when this value is
/// dropped.
pub struct Pktmon {
    /// Whether ds3sm started it (and so must stop it).
    owned: bool,
    /// Whether ds3sm added the UDP filter (and so must remove filters).
    filtered: bool,
    log: std::path::PathBuf,
}

/// Bytes kept per packet: enough for the link header, IP and UDP headers,
/// the relay header (44) and a wrapped 68-byte check answer, so wrapped
/// checks arrive whole; the game's own data beyond that is trimmed and never
/// read. The longest link header [`gturn::frame_udp`] accepts is Wi-Fi: an
/// 802.11 MAC header of up to 34 bytes plus 8 of LLC/SNAP, so 42 + 28 + 44 +
/// 68 = 182 bytes (Ethernet needs 14 + 28 + 44 + 68 = 154). 160 cut wrapped
/// checks short on Wi-Fi, losing their credential.
const PKT_SIZE: u32 = 192;

fn pktmon(args: &[&str]) -> Result<String> {
    let out = crate::paths::system_command("pktmon.exe")
        .args(args)
        .output()
        .context("running pktmon (Windows Packet Monitor)")?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let why = [err.as_ref(), text.as_str()]
            .iter()
            .flat_map(|t| t.lines())
            .rfind(|l| !l.trim().is_empty())
            .unwrap_or("failed")
            .trim()
            .to_owned();
        // Only the command words (`start`, `filter add`), never an
        // option's value: the start names the capture log by its full
        // path, and this text is kept in run files.
        let words: Vec<&str> = args
            .iter()
            .copied()
            .take_while(|a| !a.starts_with('-'))
            .collect();
        return Err(anyhow!("pktmon {}: {why}", words.join(" ")));
    }
    Ok(text)
}

impl Pktmon {
    pub fn start() -> Result<Self> {
        // Fails without administrator rights ("Access is denied"). A "not
        // running" answer may come with a failure code; that's no error.
        let status = match pktmon(&["status"]) {
            Err(e) if e.to_string().contains("not running") => String::new(),
            r => r?,
        };
        let log = std::env::temp_dir().join(log_name(std::process::id()));
        remove_old_logs(&std::env::temp_dir(), &log);
        // A capture left by a ds3sm that was stopped hard is stopped and a
        // fresh one started; anyone else's is left alone.
        if running(&status) && !take_over(&status) {
            return Ok(Self {
                owned: false,
                filtered: false,
                log,
            });
        }
        let filters = match pktmon(&["filter", "list"]) {
            Err(e) if e.to_string().contains("No filters") => String::new(),
            r => r?,
        };
        let filtered = filters.contains("No filters") || filters.trim().is_empty();
        if filtered {
            pktmon(&["filter", "add", "ds3sm", "-t", "UDP"])?;
        }
        let size = PKT_SIZE.to_string();
        let file = log.to_string_lossy().into_owned();
        let started = pktmon(&[
            "start",
            "--capture",
            "--comp",
            "nics",
            "--pkt-size",
            &size,
            "--log-mode",
            "memory",
            "--file-size",
            "16",
            "--file-name",
            &file,
        ]);
        if let Err(e) = started {
            if filtered {
                let _ = pktmon(&["filter", "remove"]);
            }
            return Err(e);
        }
        Ok(Self {
            owned: true,
            filtered,
            log,
        })
    }

    /// Whether ds3sm started Packet Monitor itself.
    pub fn owned(&self) -> bool {
        self.owned
    }
}

/// The capture log of the ds3sm process `pid`, in the temporary folder. Its
/// name also marks a running capture as ds3sm's ([`log_pid`]).
fn log_name(pid: u32) -> String {
    format!("ds3sm-pktmon-{pid}.etl")
}

/// Whether `pktmon status` says a capture is running.
fn running(status: &str) -> bool {
    status.contains("is running") || status.contains("Logger name")
}

/// The process ID in a ds3sm capture log's name ([`log_name`]) named by
/// `pktmon status`: the ds3sm that started the running capture. `None` for
/// anyone else's capture.
fn log_pid(status: &str) -> Option<u32> {
    const MARK: &str = "ds3sm-pktmon-";
    let lower = status.to_ascii_lowercase();
    let rest = &lower[lower.find(MARK)? + MARK.len()..];
    let end = rest.find(|c: char| !c.is_ascii_digit())?;
    rest[end..]
        .starts_with(".etl")
        .then(|| rest[..end].parse().ok())?
}

/// Whether every filter `pktmon filter list` shows is ds3sm's own (named
/// `ds3sm`), so that removing all filters, the only way `pktmon` offers,
/// removes nothing of anyone else's. A row is `<number> <name> …`.
fn only_our_filter(list: &str) -> bool {
    let names: Vec<&str> = list
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            words.next()?.parse::<u32>().ok()?;
            Some(words.next().unwrap_or(""))
        })
        .collect();
    !names.is_empty() && names.iter().all(|n| *n == "ds3sm")
}

/// Stop a running capture (its `pktmon status` text in `status`) that a
/// ds3sm started and left behind: one stopped hard (ended from Task
/// Manager, a crash) never ran its `Drop`, and the capture runs on, for
/// the whole PC, until stopped. Ours when the status names a ds3sm capture
/// log whose process has ended (a running ds3sm's own capture, a command-
/// line monitor's say, is left alone, as is anyone else's). The log the
/// stop writes is deleted, and the UDP filter when it is the only one.
/// True when it was stopped.
fn take_over(status: &str) -> bool {
    let Some(pid) = log_pid(status) else {
        return false;
    };
    if pid == std::process::id() || crate::win::process_running(pid) {
        return false;
    }
    if pktmon(&["stop"]).is_err() {
        return false;
    }
    let _ = std::fs::remove_file(std::env::temp_dir().join(log_name(pid)));
    if pktmon(&["filter", "list"]).is_ok_and(|list| only_our_filter(&list)) {
        let _ = pktmon(&["filter", "remove"]);
    }
    true
}

/// Stop a capture left running by a ds3sm that was stopped hard, if there
/// is one ([`take_over`]). For the window's keeper, after a window ended
/// that way, so the capture does not run on until the next monitor starts
/// its own. Silent; needs administrator rights (without, `pktmon` refuses
/// and nothing happens).
#[cfg(feature = "gui")]
pub fn stop_leftover() -> bool {
    pktmon(&["status"]).is_ok_and(|status| running(&status) && take_over(&status))
}

/// Delete capture logs left in `dir` by earlier runs (`ds3sm-pktmon-<pid>.etl`
/// other than `keep`, this run's own). A run that ended without stopping its
/// capture leaves it running; stopping it later (see [`restart`]) writes
/// that run's log, packet headers and addresses included, and nothing else
/// would delete it. Best effort and silent: a file still in use by a live
/// capture can't be deleted and is left alone.
fn remove_old_logs(dir: &std::path::Path, keep: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let is_ours = name
            .strip_prefix("ds3sm-pktmon-")
            .and_then(|r| r.strip_suffix(".etl"))
            .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()));
        if is_ours && e.path() != keep {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

impl Drop for Pktmon {
    fn drop(&mut self) {
        if self.owned {
            let _ = pktmon(&["stop"]);
            let _ = std::fs::remove_file(&self.log);
        }
        if self.filtered {
            let _ = pktmon(&["filter", "remove"]);
        }
    }
}

/// Start Packet Monitor (unless it is running already) and read its packets.
pub fn start() -> Result<Capture> {
    let pm = Pktmon::start()?;
    let mut c = listen()?;
    c.pktmon = Some(pm);
    Ok(c)
}

/// Stop whatever Packet Monitor capture is running and start a fresh one of
/// ds3sm's own. For a capture that delivers nothing: one left running by an
/// earlier run that ended without stopping it (seen in two runs: 0
/// packet events in both, and `relay-header-test` reported 0 for the
/// running capture until `pktmon stop`). Drop the old [`Capture`] first.
/// Stopping an earlier run's capture writes its log; [`Pktmon::start`]
/// deletes it.
pub fn restart() -> Result<Capture> {
    let _ = pktmon(&["stop"]);
    start()
}

impl Capture {
    /// Whether ds3sm started the Packet Monitor capture this reads.
    pub fn owns_pktmon(&self) -> bool {
        self.pktmon.as_ref().is_some_and(Pktmon::owned)
    }
}

/// Read Packet Monitor's packet events in this program's own ETW session.
/// Packet Monitor must be capturing (see [`Pktmon`]); its provider writes
/// each captured packet to every session that enables it.
pub fn listen() -> Result<Capture> {
    let (tx, rx) = channel();
    let events = Arc::new(AtomicU64::new(0));
    let found = Arc::new(AtomicU64::new(0));
    let (ev, fd) = (Arc::clone(&events), Arc::clone(&found));
    let mut pairer = Pairer::default();
    let mut routes = Routes::default();
    let callback = move |record: &EventRecord, locator: &SchemaLocator| {
        if record.event_id() != EVENT_PACKET {
            return;
        }
        ev.fetch_add(1, Ordering::Relaxed);
        let Ok(schema) = locator.event_schema(record) else {
            return;
        };
        let p = Parser::create(record, &schema);
        let Ok(frame) = p.try_parse::<Vec<u8>>("Payload") else {
            return;
        };
        let t_ns = (record.raw_timestamp() - FILETIME_UNIX_EPOCH) as i128 * 100;
        let seen = on_frame(&frame, t_ns, &mut pairer, &mut |ip| {
            routes.source_toward(ip)
        });
        for seen in seen.into_iter().flatten() {
            fd.fetch_add(1, Ordering::Relaxed);
            let _ = tx.send(seen);
        }
    };
    let provider = Provider::by_guid(PKTMON_PROVIDER)
        .any(KW_PAYLOAD)
        .level(4)
        .add_filter(EventFilter::ByEventIds(vec![EVENT_PACKET]))
        .add_callback(callback)
        .build();
    // As `etw.rs` does: a session of this name can only be one an earlier
    // ds3sm with the same process number left running; starting would fail
    // on the name.
    let name = format!("ds3sm-pktmon-{}", std::process::id());
    let _ = ferrisetw::trace::stop_trace_by_name(&name);
    let trace = UserTrace::new()
        .named(name)
        .enable(provider)
        .start_and_process()
        .map_err(|e| anyhow!("{e:?}"))
        .context("reading Packet Monitor's events (run as administrator)")?;
    Ok(Capture {
        _trace: trace,
        pktmon: None,
        rx,
        events,
        wrapped: found,
    })
}

/// `ds3sm relay-header-test`: start the capture as the monitor does for a
/// few seconds while sending small UDP packets to a TEST-NET address
/// (RFC 5737, routed nowhere), and report what arrived. A control provider
/// shows whether this program's event session works at all.
/// Hidden command.
pub fn self_test() -> Result<()> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0")?;
    let target = SocketAddrV4::new(std::net::Ipv4Addr::new(192, 0, 2, 1), 50002);
    let pump = |secs: u64| {
        let end = std::time::Instant::now() + std::time::Duration::from_secs(secs);
        while std::time::Instant::now() < end {
            let _ = sock.send_to(&[0u8; 37], target);
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    };
    println!("relay header self-test: {TEST_SECS} s each");
    println!("{:<44} {:>14} {:>10}", "source", "packet events", "useful");
    match start() {
        Ok(c) => {
            let owned = c.owns_pktmon();
            pump(TEST_SECS);
            let mut useful = 0;
            while c.rx.try_recv().is_ok() {
                useful += 1;
            }
            println!(
                "{:<44} {:>14} {:>10}",
                if owned {
                    "Packet Monitor (started by ds3sm)"
                } else {
                    "Packet Monitor (already running)"
                },
                c.events.load(Ordering::Relaxed),
                useful
            );
        }
        Err(e) => println!("{:<44} failed: {e:#}", "Packet Monitor"),
    }
    // Control: a built-in provider that always logs network events.
    let control = (|| -> Result<u64> {
        let n = Arc::new(AtomicU64::new(0));
        let n2 = Arc::clone(&n);
        let provider = Provider::by_guid(TCPIP_PROVIDER)
            .any(u64::MAX)
            .level(5)
            .add_callback(move |_: &EventRecord, _: &SchemaLocator| {
                n2.fetch_add(1, Ordering::Relaxed);
            })
            .build();
        let name = format!("ds3sm-control-{}", std::process::id());
        let _ = ferrisetw::trace::stop_trace_by_name(&name);
        let _trace = UserTrace::new()
            .named(name)
            .enable(provider)
            .start_and_process()
            .map_err(|e| anyhow!("{e:?}"))?;
        pump(TEST_SECS);
        Ok(n.load(Ordering::Relaxed))
    })();
    match control {
        Ok(n) => println!("{:<44} {:>14}", "control: Microsoft-Windows-TCPIP", n),
        Err(e) => println!("{:<44} failed: {e:#}", "control: Microsoft-Windows-TCPIP"),
    }
    println!(
        "\n'packet events' should be well above 0 (this test alone sends {} UDP packets).",
        TEST_SECS * 10
    );
    println!("'useful' counts Steam checks and relay headers, so it is 0 unless Steam is talking.");
    Ok(())
}

const TEST_SECS: u64 = 6;
/// `Microsoft-Windows-TCPIP`, the self-test's control provider.
const TCPIP_PROVIDER: &str = "2f07e2ee-15db-40f1-90ef-9d7ba282188a";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gturn::tests::{check, ether, indication};
    use crate::gturn::{BINDING_REQUEST, BINDING_SUCCESS};
    use std::net::Ipv4Addr;

    fn relay() -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::new(205, 196, 6, 1), 4380)
    }
    fn me() -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 10), 27036)
    }
    fn player() -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 20), 39246)
    }
    fn src_ep() -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 20), 39246)
    }

    #[test]
    fn relay_indications_with_a_public_source_pass() {
        let ok = ether(relay(), me(), &indication(src_ep(), &[0u8; 85]));
        assert_eq!(
            classify(&ok, 5),
            Some(Seen::Wrapped {
                t_ns: 5,
                relay: relay(),
                source: src_ep(),
                size: 129,
                cred: None,
            })
        );
        // The same bytes from a non-Valve sender are not an indication.
        let other = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 99), 4380);
        assert_eq!(
            classify(&ether(other, me(), &indication(src_ep(), &[0u8; 85])), 5),
            None
        );
        // A LAN or relay address in the source attribute: dropped.
        for bad in [
            Ipv4Addr::new(192, 168, 1, 15),
            Ipv4Addr::new(205, 196, 6, 9),
        ] {
            let f = ether(
                relay(),
                me(),
                &indication(SocketAddrV4::new(bad, 1), &[0u8; 8]),
            );
            assert_eq!(classify(&f, 5), None);
        }
    }

    /// A wrapped check answer behind the longest Wi-Fi header still fits the
    /// capture size whole, so its credential is read.
    #[test]
    fn a_wrapped_check_on_wifi_fits_the_capture_size() {
        let mine = *b"testcredMINE0001";
        let ans = check(BINDING_SUCCESS, b"testcredTHEIRS01", &mine, true);
        assert_eq!(ans.len(), 68);
        let ip = ether(relay(), me(), &indication(src_ep(), &ans))[14..].to_vec();
        // A 34-byte 802.11 MAC header, then LLC/SNAP for IPv4.
        let mut wifi = vec![0x08u8; 34];
        wifi.extend_from_slice(&[0xAA, 0xAA, 0x03, 0, 0, 0, 0x08, 0x00]);
        wifi.extend_from_slice(&ip);
        assert_eq!(wifi.len(), 182);
        let cut = &wifi[..wifi.len().min(PKT_SIZE as usize)];
        match classify(cut, 1) {
            Some(Seen::Wrapped { cred, .. }) => assert_eq!(cred, Some(mine)),
            other => panic!("{other:?}"),
        }
        // At the old 160 bytes the credential was lost.
        match classify(&wifi[..160], 1) {
            Some(Seen::Wrapped { cred, .. }) => assert_eq!(cred, None),
            other => panic!("{other:?}"),
        }
    }

    /// A running capture is ds3sm's only when its log has ds3sm's name, and
    /// the name says which process started it.
    #[test]
    fn a_capture_is_known_as_ds3sms_by_its_log_name() {
        let status = format!(
            "Logger Parameters:\n    Logger name:        PktMon\n    Log file:           C:\\Temp\\{}\n",
            log_name(4242)
        );
        assert!(running(&status));
        assert_eq!(log_pid(&status), Some(4242));
        assert_eq!(log_pid(&status.to_uppercase()), Some(4242));
        for other in [
            "Logger name: PktMon\n    Log file: C:\\Windows\\system32\\PktMon.etl",
            "Log file: C:\\Temp\\ds3sm-pktmon-.etl",
            "Log file: C:\\Temp\\ds3sm-pktmon-12x.etl",
            "Log file: C:\\Temp\\ds3sm-pktmon-99",
        ] {
            assert_eq!(log_pid(other), None, "{other}");
        }
        assert!(!running("Packet Monitor is not running."));
    }

    /// All filters are removed only when every one is ds3sm's own.
    #[test]
    fn only_our_own_filter_is_ever_removed() {
        let ours =
            "Packet Filters:\n     # Name   Protocol\n     - ----   --------\n     1 ds3sm  UDP\n";
        assert!(only_our_filter(ours));
        let theirs = format!("{ours}     2 mine   TCP\n");
        assert!(!only_our_filter(&theirs));
        assert!(!only_our_filter("     1 other  UDP\n"));
        assert!(!only_our_filter("No filters."));
        assert!(!only_our_filter(""));
    }

    /// Logs of earlier runs are deleted; this run's own and other files stay.
    #[test]
    fn old_capture_logs_are_removed() {
        let dir = std::env::temp_dir().join(format!("ds3sm-test-logs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let names = [
            "ds3sm-pktmon-1234.etl",
            "ds3sm-pktmon-99.etl",
            "ds3sm-pktmon-.etl",
            "ds3sm-pktmon-12x.etl",
            "other.etl",
        ];
        for n in names {
            std::fs::write(dir.join(n), b"x").unwrap();
        }
        let keep = dir.join("ds3sm-pktmon-99.etl");
        remove_old_logs(&dir, &keep);
        let left: Vec<bool> = names.iter().map(|n| dir.join(n).exists()).collect();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(left, [false, true, true, true, true]);
    }

    /// A VPN player seen in a run: answers came 506–511 ms after each check,
    /// longer than the 487 ms check interval. Pairing by ID gets them right.
    #[test]
    fn checks_pair_with_answers_by_transaction_id_even_past_the_interval() {
        let (mine, relays) = (*b"testcredMINE0001", *b"testcredRELAY001");
        let far = SocketAddrV4::new(Ipv4Addr::new(45, 121, 184, 21), 4379);
        let ms = 1_000_000i128;
        let mut p = Pairer::default();
        // Two checks 487 ms apart, each with its own ID.
        let req = |id: u8, t: i128, p: &mut Pairer| {
            let mut c = check(BINDING_REQUEST, &relays, &mine, false);
            c[4..20].copy_from_slice(&[id; 16]);
            p.sent(&gturn::frame_udp(&ether(me(), far, &c)).unwrap(), t);
        };
        req(1, 0, &mut p);
        req(2, 487 * ms, &mut p);
        req(2, 487 * ms + 50, &mut p); // the same frame again, another layer
        let mut ans = check(BINDING_SUCCESS, &relays, &mine, true);
        ans[4..20].copy_from_slice(&[1; 16]);
        let f = ether(far, me(), &ans);
        let u = gturn::frame_udp(&f).unwrap();
        // Arrives after the second check was sent, yet pairs with the first.
        assert_eq!(
            p.answered(&u, 510 * ms),
            Some(Seen::Rtt {
                t_ns: 510 * ms,
                remote: far,
                cred: mine,
                rtt_ns: 510 * ms
            })
        );
        // Answered once only; an unknown ID or a different sender pairs nothing.
        assert_eq!(p.answered(&u, 520 * ms), None);
        ans[4..20].copy_from_slice(&[2; 16]);
        let other = SocketAddrV4::new(Ipv4Addr::new(45, 121, 184, 22), 4379);
        let f2 = ether(other, me(), &ans);
        assert_eq!(p.answered(&gturn::frame_udp(&f2).unwrap(), 600 * ms), None);
        // That wrong-sender answer left the check pending: the true one
        // still pairs.
        let f3 = ether(far, me(), &ans);
        assert_eq!(
            p.answered(&gturn::frame_udp(&f3).unwrap(), 610 * ms),
            Some(Seen::Rtt {
                t_ns: 610 * ms,
                remote: far,
                cred: mine,
                rtt_ns: 123 * ms
            })
        );
    }

    #[test]
    fn credentials_come_from_relay_answers_and_player_checks_only() {
        let (mine, theirs, relays) = (
            *b"testcredMINE0001",
            *b"testcredTHEIRS01",
            *b"testcredRELAY001",
        );
        let far = SocketAddrV4::new(Ipv4Addr::new(155, 133, 249, 180), 4379);
        // Relay answer: relay's credential, then this PC's.
        let ans = ether(far, me(), &check(BINDING_SUCCESS, &relays, &mine, true));
        assert_eq!(
            classify(&ans, 1),
            Some(Seen::RelayCred {
                t_ns: 1,
                relay: far,
                cred: mine
            })
        );
        // A check naming this PC's credential first.
        let req = ether(
            player(),
            me(),
            &check(BINDING_REQUEST, &mine, &theirs, false),
        );
        assert_eq!(
            classify(&req, 2),
            Some(Seen::PlayerCred {
                t_ns: 2,
                player: player(),
                cred: mine
            })
        );
        // A relay's request, a player's answer, or a LAN check (LAN senders
        // give RTT only): nothing.
        let r = ether(far, me(), &check(BINDING_REQUEST, &mine, &relays, false));
        assert_eq!(classify(&r, 3), None);
        let a = ether(
            player(),
            me(),
            &check(BINDING_SUCCESS, &theirs, &mine, true),
        );
        assert_eq!(classify(&a, 3), None);
        let lan = SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 15), 50000);
        let l = ether(lan, me(), &check(BINDING_REQUEST, &mine, &theirs, false));
        assert_eq!(classify(&l, 3), None);
    }

    const MS: i128 = 1_000_000;
    const MINE: [u8; 16] = *b"Lq3vR8nWx2YbKd7T";
    const THEIRS: [u8; 16] = *b"Hs9eM4pZc6UfJa1N";

    fn lan_peer() -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 15), 50000)
    }

    /// The routing table of a PC at `me()` on 192.168.1.0/24: every address
    /// there, its own included, is reached from `me()`.
    fn lan_routes(ip: Ipv4Addr) -> Option<Ipv4Addr> {
        (ip.octets()[..3] == [192, 168, 1]).then_some(*me().ip())
    }

    /// A check of type `t` with transaction ID `[id; 16]`.
    fn check_id(t: u16, receiver: &[u8; 16], sender: &[u8; 16], id: u8) -> Vec<u8> {
        let mut c = check(t, receiver, sender, t == BINDING_SUCCESS);
        c[4..20].copy_from_slice(&[id; 16]);
        c
    }

    fn feed(p: &mut Pairer, src: SocketAddrV4, dst: SocketAddrV4, c: &[u8], t: i128) -> Vec<Seen> {
        on_frame(&ether(src, dst, c), t, p, &mut lan_routes)
            .into_iter()
            .flatten()
            .collect()
    }

    #[test]
    fn lan_checks_pair_by_transaction_id() {
        let mut p = Pairer::default();
        let req = check_id(BINDING_REQUEST, &THEIRS, &MINE, 7);
        assert!(feed(&mut p, me(), lan_peer(), &req, 0).is_empty());
        let ans = check_id(BINDING_SUCCESS, &THEIRS, &MINE, 7);
        assert_eq!(
            feed(&mut p, lan_peer(), me(), &ans, 3 * MS),
            vec![Seen::Rtt {
                t_ns: 3 * MS,
                remote: lan_peer(),
                cred: MINE,
                rtt_ns: 3 * MS
            }]
        );
    }

    /// 250 ms of added lag each way on a LAN: answers come ~522 ms after each
    /// check, past the next check. Pairing by ID still gets them right.
    #[test]
    fn lan_checks_past_the_interval_are_not_aliased() {
        let mut p = Pairer::default();
        let req = |id| check_id(BINDING_REQUEST, &THEIRS, &MINE, id);
        let ans = |id| check_id(BINDING_SUCCESS, &THEIRS, &MINE, id);
        feed(&mut p, me(), lan_peer(), &req(1), 0);
        feed(&mut p, me(), lan_peer(), &req(2), 487 * MS);
        let rtt = |s: Vec<Seen>| match s[..] {
            [Seen::Rtt { rtt_ns, .. }] => rtt_ns,
            _ => panic!("no RTT: {s:?}"),
        };
        assert_eq!(
            rtt(feed(&mut p, lan_peer(), me(), &ans(1), 522 * MS)),
            522 * MS
        );
        assert_eq!(
            rtt(feed(&mut p, lan_peer(), me(), &ans(2), 1009 * MS)),
            522 * MS
        );
    }

    /// Checks between two other LAN hosts: neither end is this PC.
    #[test]
    fn lan_checks_between_other_hosts_give_nothing() {
        let mut p = Pairer::default();
        let a = SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 20), 50001);
        let b = SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 21), 50002);
        let req = check_id(BINDING_REQUEST, &THEIRS, &MINE, 3);
        let ans = check_id(BINDING_SUCCESS, &THEIRS, &MINE, 3);
        assert!(feed(&mut p, a, b, &req, 0).is_empty());
        assert!(feed(&mut p, b, a, &ans, 2 * MS).is_empty());
        assert!(p.pending.is_empty());
        // Nor when the routing table can't place either end.
        let mut none = |_: Ipv4Addr| None;
        let f = ether(me(), lan_peer(), &req);
        assert_eq!(on_frame(&f, 0, &mut p, &mut none), [None, None]);
        assert!(p.pending.is_empty());
    }

    /// The peer's check and this PC's answer give no RTT (it would be this
    /// PC's own answer time); this PC's own checks still do.
    #[test]
    fn lan_peer_checks_answered_by_this_pc_give_no_rtt() {
        let mut p = Pairer::default();
        let theirs = check_id(BINDING_REQUEST, &MINE, &THEIRS, 9);
        let reply = check_id(BINDING_SUCCESS, &MINE, &THEIRS, 9);
        assert!(feed(&mut p, lan_peer(), me(), &theirs, 0).is_empty());
        assert!(feed(&mut p, me(), lan_peer(), &reply, MS).is_empty());
        assert!(p.pending.is_empty());
        let own = check_id(BINDING_REQUEST, &THEIRS, &MINE, 10);
        let back = check_id(BINDING_SUCCESS, &THEIRS, &MINE, 10);
        feed(&mut p, me(), lan_peer(), &own, 10 * MS);
        assert_eq!(
            feed(&mut p, lan_peer(), me(), &back, 14 * MS),
            vec![Seen::Rtt {
                t_ns: 14 * MS,
                remote: lan_peer(),
                cred: MINE,
                rtt_ns: 4 * MS
            }]
        );
    }

    fn lan(i: u32) -> Ipv4Addr {
        Ipv4Addr::from(u32::from(Ipv4Addr::new(10, 0, 0, 0)) + i)
    }

    /// Answers are reused within the TTL and looked up again after it.
    #[test]
    fn routes_are_cached_until_they_expire() {
        let (mut r, t0) = (Routes::default(), std::time::Instant::now());
        let calls = std::cell::Cell::new(0);
        let look = |_: Ipv4Addr| {
            calls.set(calls.get() + 1);
            Some(*me().ip())
        };
        assert_eq!(r.source_toward_at(lan(1), t0, look), Some(*me().ip()));
        assert_eq!(
            r.source_toward_at(lan(1), t0 + ROUTE_TTL / 2, look),
            Some(*me().ip())
        );
        assert_eq!(calls.get(), 1);
        r.source_toward_at(lan(1), t0 + ROUTE_TTL + ROUTE_TTL / 2, look);
        assert_eq!(calls.get(), 2);
    }

    /// A full cache drops expired answers first; while every answer is
    /// still live, a new address isn't looked up (nor remembered as `None`).
    #[test]
    fn a_full_route_cache_evicts_expired_entries_else_looks_up_nothing() {
        let (mut r, t0) = (Routes::default(), std::time::Instant::now());
        let found = |_: Ipv4Addr| Some(*me().ip());
        let sec = std::time::Duration::from_secs(1);
        // Fill the cache within the lookup budget: 20 a second.
        for i in 0..MAX_ROUTES as u32 {
            let t = t0 + sec * (i / ROUTE_LOOKUPS_PER_S);
            assert!(r.source_toward_at(lan(i), t, found).is_some());
        }
        assert_eq!(r.cache.len(), MAX_ROUTES);
        let full_at = t0 + sec * 13;
        let never = |_: Ipv4Addr| -> Option<Ipv4Addr> { panic!("looked up with a full cache") };
        assert_eq!(r.source_toward_at(lan(9999), full_at, never), None);
        assert!(!r.cache.contains_key(&lan(9999)));
        // Cached addresses still answer.
        assert!(r.source_toward_at(lan(0), full_at, never).is_some());
        // Once the first second's 20 entries expire, there is room again.
        let later = t0 + ROUTE_TTL + sec / 2;
        assert!(r.source_toward_at(lan(9999), later, found).is_some());
        assert_eq!(r.cache.len(), MAX_ROUTES - ROUTE_LOOKUPS_PER_S as usize + 1);
    }

    /// At most `ROUTE_LOOKUPS_PER_S` fresh lookups a second; a miss over the
    /// budget is `None`, not remembered, and looked up in the next second.
    #[test]
    fn route_lookups_are_budgeted_per_second() {
        let (mut r, t0) = (Routes::default(), std::time::Instant::now());
        let calls = std::cell::Cell::new(0);
        let look = |_: Ipv4Addr| {
            calls.set(calls.get() + 1);
            Some(*me().ip())
        };
        for i in 0..ROUTE_LOOKUPS_PER_S {
            assert!(r.source_toward_at(lan(i), t0, look).is_some());
        }
        let over = lan(ROUTE_LOOKUPS_PER_S);
        assert_eq!(r.source_toward_at(over, t0, look), None);
        assert_eq!(calls.get(), ROUTE_LOOKUPS_PER_S);
        assert!(!r.cache.contains_key(&over));
        let next = t0 + std::time::Duration::from_secs(1);
        assert!(r.source_toward_at(over, next, look).is_some());
        assert_eq!(calls.get(), ROUTE_LOOKUPS_PER_S + 1);
    }

    /// The public cases don't consult the routing table.
    #[test]
    fn public_paths_need_no_routing_lookup() {
        let mut p = Pairer::default();
        let mut never = |_: Ipv4Addr| -> Option<Ipv4Addr> { panic!("routing lookup") };
        let req = check_id(BINDING_REQUEST, &THEIRS, &MINE, 4);
        let ans = check_id(BINDING_SUCCESS, &THEIRS, &MINE, 4);
        on_frame(&ether(me(), player(), &req), 0, &mut p, &mut never);
        let got = on_frame(&ether(player(), me(), &ans), 40 * MS, &mut p, &mut never);
        assert_eq!(
            got[1],
            Some(Seen::Rtt {
                t_ns: 40 * MS,
                remote: player(),
                cred: MINE,
                rtt_ns: 40 * MS
            })
        );
    }
}
