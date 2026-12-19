//! Kernel packet timing with ETW (Event Tracing for Windows). Windows only;
//! needs administrator rights.
//!
//! # What ETW is
//!
//! ETW is Windows' built-in, high-speed logging system. *Providers* emit
//! events, *sessions* collect them, and *consumers* read them. The kernel's
//! TCP/IP provider (`EVENT_TRACE_FLAG_NETWORK_TCPIP`) emits a `UdpIp` event for
//! **every UDP packet** the PC sends or receives. Each event carries the
//! process ID, payload size, both IP addresses and ports, and a precise
//! timestamp, but **not** the packet contents. That's exactly what's needed
//! to time Steam's connectivity checks (see `stun.rs`).
//!
//! On Windows 8 and later, the `ferrisetw` crate starts the session in "system
//! logger" mode with its own name, so it doesn't take over Windows' single
//! classic "NT Kernel Logger" session that other tools may be using.
//!
//! # Timestamps
//!
//! ferrisetw sets the session clock to the high-resolution QPC timer, and ETW
//! delivers FILETIME values (100-ns ticks since 1601-01-01), which are converted
//! to Unix nanoseconds.
//!
//! # Byte-order self-calibration
//!
//! Network protocols store numbers big-endian, while x86 CPUs are
//! little-endian. Rather than *assume* how ETW reports addresses and ports,
//! [`calibrate`] sends one packet with known values to a TEST-NET address
//! (RFC 5737, guaranteed to go nowhere) and checks how ETW reports it.
//!
//! # Rust concepts: threads, closures, channels, atomics
//!
//! ferrisetw calls the program's closure **on its own background thread**, once per
//! event. Events travel to the main thread through a *channel* (a thread-safe
//! queue). The game's PID travels the other way through an *atomic* integer
//! shared with `Arc`. See `start()` for the details.

use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use ferrisetw::parser::Parser;
use ferrisetw::provider::Provider;
use ferrisetw::provider::kernel_providers::KernelProvider;
use ferrisetw::schema_locator::SchemaLocator;
use ferrisetw::trace::KernelTrace;
use ferrisetw::{EventRecord, GUID};

use crate::stun::{Datagram, Direction};

/// `UdpIp` opcodes for IPv4 (kernel MOF class `UdpIp_TypeGroup1`).
// Opcode numbers identify the event type within the provider. These come from
// the kernel's published event schema (MOF class `UdpIp_TypeGroup1`).
const OP_SEND_V4: u8 = 10;
const OP_RECV_V4: u8 = 11;

/// Special `game_pid` value: forward UDP events from **every** process.
/// Used only by `probe`'s short per-process breakdown, to find out which
/// process actually carries a peer's traffic.
pub const ALL_PIDS: u32 = u32::MAX - 1;

/// The kernel's UDP event class (`UdpIp`), enabled by the TCP/IP flag.
///
/// One kernel flag (`EVENT_TRACE_FLAG_NETWORK_TCPIP`, 0x10000) turns on two
/// event classes with *different* provider GUIDs: `TcpIp` (9a280ac0-…) and
/// `UdpIp` (bf3a50c5-…). Both use opcodes 10/11 for send/receive, with the
/// same field names. ferrisetw only hands an event to a callback whose
/// provider GUID matches the event's, so the callback must be registered
/// under the **UdpIp** GUID. Registering it under ferrisetw's ready-made
/// `TCP_IP_PROVIDER` instead delivers TCP packets only, and no UDP at all.
static UDP_IP_PROVIDER: KernelProvider = KernelProvider::new(
    GUID::from_values(
        0xbf3a50c5,
        0xa9c9,
        0x4988,
        [0xa0, 0x05, 0x2d, 0xf0, 0xb7, 0xc8, 0x0f, 0x80],
    ),
    0x0001_0000, // EVENT_TRACE_FLAG_NETWORK_TCPIP
);

/// The kernel's TCP event class (`TcpIp`), enabled by the **same** flag as
/// `UdpIp`, so the kernel already produces these events for the UDP trace;
/// they are only *read* when a callback is registered under this GUID, which
/// [`start_with`] does unless `monitor --no-tcp` is given. Used to follow
/// Steam's TCP fallback (E3): with every UDP path impaired, Steam carries
/// the same P2P datagrams over a direct TCP connection to the peer, each with
/// a 2-byte length prefix (see `tcp.rs`).
static TCP_IP_PROVIDER: KernelProvider = KernelProvider::new(
    GUID::from_values(
        0x9a280ac0,
        0xc8e0,
        0x11d1,
        [0x84, 0xe2, 0x00, 0xc0, 0x4f, 0xb9, 0x98, 0xa2],
    ),
    0x0001_0000, // EVENT_TRACE_FLAG_NETWORK_TCPIP
);

/// `TcpIp` opcodes for IPv4: send (`TcpIp_SendIPV4`), receive,
/// retransmit and copy-to-application (`TcpIp_TypeGroup1`). All carry PID,
/// size, daddr, saddr, dport and sport, like the UDP events.
///
/// E3 showed two things about Steam's fallback connection:
/// send events come **one per message** (sizes 58/70/87/99, same total
/// bytes as the capture, even when TCP packed several messages into one
/// segment); and **no receive event carried steam.exe's PID**. Receives
/// are therefore matched by connection instead: their local port must be
/// one steam.exe has sent from.
const OP_TCP_SEND_V4: u8 = 10;
const OP_TCP_RECV_V4: u8 = 11;
const OP_TCP_RETRANSMIT_V4: u8 = 14;
const OP_TCP_COPY_V4: u8 = 18;
/// Local ports remembered from steam.exe's TCP sends; past this many, the
/// least recently used port is forgotten (an old connection), so a live
/// connection's port is never dropped for a burst of new ones.
const MAX_STEAM_TCP_PORTS: usize = 64;
/// Dropped inbound events whose raw fields are kept in [`Diag`].
const MAX_DROPPED_SAMPLES: u32 = 10;

/// steam.exe's known local TCP ports (raw, undecoded values), each with the
/// tick it was last used at, for least-recently-used eviction.
#[derive(Default)]
struct SteamPorts {
    last_used: HashMap<u16, u64>,
    tick: u64,
}

impl SteamPorts {
    /// Note a port of steam.exe's: insert it, evicting the least recently
    /// used one when full (a linear scan, only on that rare insert).
    fn learn(&mut self, port: u16) {
        self.tick += 1;
        if self.last_used.len() >= MAX_STEAM_TCP_PORTS
            && !self.last_used.contains_key(&port)
            && let Some(old) = self
                .last_used
                .iter()
                .min_by_key(|(_, t)| **t)
                .map(|(p, _)| *p)
        {
            self.last_used.remove(&old);
        }
        self.last_used.insert(port, self.tick);
    }

    /// Whether `port` is known; a hit counts as a use.
    fn hit(&mut self, port: u16) -> bool {
        match self.last_used.get_mut(&port) {
            Some(t) => {
                self.tick += 1;
                *t = self.tick;
                true
            }
            None => false,
        }
    }

    fn is_empty(&self) -> bool {
        self.last_used.is_empty()
    }

    fn iter(&self) -> impl Iterator<Item = u16> + '_ {
        self.last_used.keys().copied()
    }
}

/// What a TCP event reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TcpKind {
    Send,
    Recv,
    /// A segment this PC sent again (a loss signal, outbound only).
    Retransmit,
    /// Received data copied to the application (`TCPCopy`). Recorded so a
    /// run can show whether it or `Recv` gives per-message timing; used as
    /// a receive only when a connection has no `Recv` events.
    Copy,
}

/// One raw TCP event, before byte-order decoding. Same fields as [`RawUdp`].
#[derive(Clone, Copy, Debug)]
pub struct RawTcp {
    pub t_ns: i128,
    pub pid: u32,
    pub kind: TcpKind,
    pub daddr: u32,
    pub saddr: u32,
    pub dport: u16,
    pub sport: u16,
    pub size: u32,
    /// Whether `daddr:dport` is the remote side (else `saddr:sport`),
    /// decided in the callback from steam.exe's known local ports.
    pub remote_is_d: bool,
    /// Send events only: the event's own `startime` / `endtime` fields.
    /// Send events are stamped at acknowledgement (E3); these were checked
    /// for the send start, but they count 10 ms ticks, too coarse for timing
    /// (see `estats.rs`). Still logged in `tcp_seg`.
    pub send_times: Option<(u32, u32)>,
}

impl RawTcp {
    /// The remote side's raw (undecoded) address and port.
    pub fn remote_raw(&self) -> (u32, u16) {
        if self.remote_is_d {
            (self.daddr, self.dport)
        } else {
            (self.saddr, self.sport)
        }
    }
}

/// Raw remote sides (as [`RawTcp::remote_raw`]) of steam.exe TCP connections
/// settled as nobody's peer: the callback drops their events before the
/// channel. Filled on the main thread by [`TcpSkip`].
pub type SkipSet = Arc<Mutex<HashSet<(u32, u16)>>>;

/// How long a remote must carry steam.exe TCP traffic without being a peer's
/// endpoint before its events are dropped in the callback. A fallback
/// connection is reported by Steam within a poll or two of its first segment,
/// so a remote still unknown after this is Steam's own server connection or
/// a download, never a session that is just starting.
const SKIP_SETTLE_NS: i128 = 30_000_000_000;
/// Most remotes skipped, and most followed while settling (a few servers
/// and download hosts at a time; the caps only bound a pathological case).
const MAX_SKIPPED: usize = 256;
const MAX_SETTLING: usize = 1024;

/// Main-thread side of [`SkipSet`]: steam.exe TCP events whose remote is not
/// a peer's still reach the main loop, where they are dropped; once a remote
/// has done so for [`SKIP_SETTLE_NS`], the callback drops it instead (Steam
/// downloads would otherwise send every segment through the channel). A
/// remote that becomes a peer's endpoint is let through again.
pub struct TcpSkip {
    shared: SkipSet,
    /// Skipped remotes and their decoded endpoints.
    skipped: HashMap<(u32, u16), SocketAddrV4>,
    /// Remotes not yet settled: first and last event times.
    settling: HashMap<(u32, u16), (i128, i128)>,
}

impl TcpSkip {
    pub fn new(shared: SkipSet) -> Self {
        Self {
            shared,
            skipped: HashMap::new(),
            settling: HashMap::new(),
        }
    }

    /// Note one event whose decoded remote `ep` is no peer's endpoint.
    pub fn not_peer(&mut self, raw: &RawTcp, ep: SocketAddrV4) {
        let key = raw.remote_raw();
        if self.skipped.contains_key(&key) {
            return;
        }
        if self.settling.len() >= MAX_SETTLING && !self.settling.contains_key(&key) {
            // Forget remotes quiet for a settling time; still full: wait.
            let t = raw.t_ns;
            self.settling
                .retain(|_, (_, last)| t - *last <= SKIP_SETTLE_NS);
            if self.settling.len() >= MAX_SETTLING {
                return;
            }
        }
        let (first, last) = self.settling.entry(key).or_insert((raw.t_ns, raw.t_ns));
        *last = (*last).max(raw.t_ns);
        if *last - *first >= SKIP_SETTLE_NS && self.skipped.len() < MAX_SKIPPED {
            self.settling.remove(&key);
            self.skipped.insert(key, ep);
            if let Ok(mut set) = self.shared.lock() {
                set.insert(key);
            }
        }
    }

    /// Note one event whose remote is a peer's endpoint: it starts settling
    /// afresh if it is ever no peer's again.
    pub fn peer(&mut self, raw: &RawTcp) {
        if !self.settling.is_empty() {
            self.settling.remove(&raw.remote_raw());
        }
    }

    /// Let through again every skipped remote that is now a peer's endpoint.
    pub fn readmit(&mut self, is_peer: impl Fn(&SocketAddrV4) -> bool) {
        let back: Vec<(u32, u16)> = self
            .skipped
            .iter()
            .filter(|(_, ep)| is_peer(ep))
            .map(|(k, _)| *k)
            .collect();
        if back.is_empty() {
            return;
        }
        if let Ok(mut set) = self.shared.lock() {
            for k in &back {
                set.remove(k);
            }
        }
        for k in back {
            self.skipped.remove(&k);
        }
    }
}

/// A decoded TCP event: the remote side, as for UDP.
#[derive(Clone, Copy, Debug)]
pub struct TcpSegment {
    pub t_ns: i128,
    pub pid: u32,
    pub kind: TcpKind,
    pub remote: SocketAddrV4,
    pub size: u32,
    pub send_times: Option<(u32, u32)>,
}

/// FILETIME of the Unix epoch, in 100 ns units.
// FILETIME counts 100-ns ticks from 1601-01-01. This constant is how many
// ticks separate 1601-01-01 from 1970-01-01 (the Unix epoch), so
// (filetime - FILETIME_UNIX_EPOCH) * 100 = Unix nanoseconds.
const FILETIME_UNIX_EPOCH: i64 = 116_444_736_000_000_000;

/// One raw UDP event, before byte-order decoding.
#[derive(Clone, Copy, Debug)]
// Kept "raw" (undecoded) so the background thread does as little work as
// possible. Decoding happens on the main thread once the byte order is known.
pub struct RawUdp {
    pub t_ns: i128,
    pub pid: u32,
    pub dir: Direction,
    pub daddr: u32,
    pub saddr: u32,
    pub dport: u16,
    pub sport: u16,
    pub size: u32,
}

/// How to turn raw fields into addresses, decided by [`calibrate`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
// Decided once by `calibrate()`, then used to decode every event.
pub struct ByteOrder {
    pub swap_addr: bool,
    pub swap_port: bool,
}

impl ByteOrder {
    // `swap_bytes()` reverses the byte order of an integer (0x11223344 becomes
    // 0x44332211). `Ipv4Addr::from(u32)` reads the integer big-endian
    // (0xC0000201 → 192.0.2.1).
    fn addr(self, raw: u32) -> Ipv4Addr {
        Ipv4Addr::from(if self.swap_addr {
            raw.swap_bytes()
        } else {
            raw
        })
    }
    fn port(self, raw: u16) -> u16 {
        if self.swap_port {
            raw.swap_bytes()
        } else {
            raw
        }
    }

    /// Decode into a [`Datagram`] keyed by the remote endpoint.
    // For packets *sent*, the remote end is the destination; for packets
    // *receive*, it's the source. Keying by the remote end puts both directions
    // of a conversation under one key.
    pub fn decode(self, r: &RawUdp) -> Datagram {
        let remote = match r.dir {
            Direction::Send => SocketAddrV4::new(self.addr(r.daddr), self.port(r.dport)),
            Direction::Recv => SocketAddrV4::new(self.addr(r.saddr), self.port(r.sport)),
        };
        Datagram {
            t_ns: r.t_ns,
            dir: r.dir,
            remote,
            size: r.size,
        }
    }

    /// Decode a TCP event with the byte order learned from the UDP probe
    /// (same kernel provider, same field encoding).
    pub fn decode_tcp(self, r: &RawTcp) -> TcpSegment {
        let remote = if r.remote_is_d {
            SocketAddrV4::new(self.addr(r.daddr), self.port(r.dport))
        } else {
            SocketAddrV4::new(self.addr(r.saddr), self.port(r.sport))
        };
        TcpSegment {
            t_ns: r.t_ns,
            pid: r.pid,
            kind: r.kind,
            remote,
            size: r.size,
            send_times: r.send_times,
        }
    }
}

/// A running kernel trace. Dropping it stops the trace (ferrisetw's
/// `KernelTrace` implements `Drop`).
///
/// The field `_trace` starts with `_` because it's never read. It's only kept
/// to keep the trace alive: if it were dropped, the trace would stop.
pub struct UdpTrace {
    _trace: KernelTrace,
    /// The game's PID, whose events are forwarded (`ALL_PIDS` forwards every
    /// process's). This process's own events are forwarded too, for
    /// calibration, by a separate check on its PID.
    pub game_pid: Arc<AtomicU32>,
    /// The Steam client's PID. DS3's peer-to-peer traffic (including the
    /// STUN checks) is sent and received by steam.exe, not by the game.
    pub steam_pid: Arc<AtomicU32>,
    pub rx: Receiver<RawUdp>,
    /// Counters for every place an event can be dropped (see [`Diag`]).
    pub diag: Arc<Diag>,
    /// TCP events from steam.exe, only when started with TCP enabled.
    pub tcp_rx: Option<Receiver<RawTcp>>,
    /// The TCP callback's own counters (its `udp_v4` field counts IPv4 TCP
    /// send/receive/retransmit events).
    pub tcp_diag: Option<Arc<Diag>>,
    /// Remotes the TCP callback drops (see [`TcpSkip`]), with TCP enabled.
    pub tcp_skip: Option<SkipSet>,
}

/// Diagnostic counters, filled on ferrisetw's thread.
///
/// The callback drops events silently at several points (wrong opcode,
/// missing schema, missing field, wrong PID). When calibration fails, these
/// counters show *where* events are lost: no events at all means the session
/// isn't delivering; events with schema errors mean TDH can't describe them;
/// and so on.
#[derive(Default)]
pub struct Diag {
    /// Every event the callback saw, of any opcode.
    pub total: AtomicU64,
    /// Events with the IPv4 UDP send/receive opcodes.
    pub udp_v4: AtomicU64,
    /// IPv4 UDP events whose schema couldn't be looked up.
    pub schema_err: AtomicU64,
    /// IPv4 UDP events missing a field (or with an unexpected field size).
    pub field_err: AtomicU64,
    /// IPv4 UDP events from this process (the calibration packets).
    pub self_pid: AtomicU64,
    /// One bit per opcode seen, to spot e.g. IPv6-only traffic (opcodes 26/27).
    pub opcodes: [AtomicU64; 4],
    /// The first schema or field error, verbatim.
    pub first_err: Mutex<Option<String>>,
    /// TCP only: raw fields of the first few inbound events dropped while
    /// steam.exe's local ports were known, to show the kernel's layout.
    pub dropped_samples: Mutex<Vec<String>>,
    /// Claims on a `dropped_samples` slot, so the lock is taken at most
    /// [`MAX_DROPPED_SAMPLES`] times rather than for every dropped event.
    dropped_claimed: AtomicU32,
}

impl Diag {
    /// Whether a dropped event may still be sampled (claims one slot).
    fn claim_dropped_slot(&self) -> bool {
        // A cheap load first, so the counter stops growing once full.
        self.dropped_claimed.load(Ordering::Relaxed) < MAX_DROPPED_SAMPLES
            && self.dropped_claimed.fetch_add(1, Ordering::Relaxed) < MAX_DROPPED_SAMPLES
    }

    /// Count one event and set its opcode's bit. The bit is read first and
    /// written only when missing, so the usual event (opcode already seen)
    /// does a plain load instead of a read-modify-write.
    fn note_event(&self, op: u8) {
        self.total.fetch_add(1, Ordering::Relaxed);
        let word = &self.opcodes[(op / 64) as usize];
        let bit = 1u64 << (op % 64);
        if word.load(Ordering::Relaxed) & bit == 0 {
            word.fetch_or(bit, Ordering::Relaxed);
        }
    }

    fn note_err(&self, msg: String) {
        if let Ok(mut g) = self.first_err.lock() {
            g.get_or_insert(msg);
        }
    }

    /// One-line summary for error messages.
    pub fn summary(&self) -> String {
        let ops: Vec<String> = (0..256u32)
            .filter(|&op| {
                self.opcodes[(op / 64) as usize].load(Ordering::Relaxed) & (1u64 << (op % 64)) != 0
            })
            .map(|op| op.to_string())
            .collect();
        let first = self
            .first_err
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .unwrap_or_else(|| "none".into());
        format!(
            "events seen={} udp_v4={} schema_err={} field_err={} own_pid={} opcodes=[{}] first_err={}",
            self.total.load(Ordering::Relaxed),
            self.udp_v4.load(Ordering::Relaxed),
            self.schema_err.load(Ordering::Relaxed),
            self.field_err.load(Ordering::Relaxed),
            self.self_pid.load(Ordering::Relaxed),
            ops.join(","),
            first
        ) + &self.samples_suffix()
    }

    fn samples_suffix(&self) -> String {
        match self.dropped_samples.lock() {
            Ok(v) if !v.is_empty() => format!(" dropped_inbound=[{}]", v.join("; ")),
            _ => String::new(),
        }
    }
}

/// Turn one ETW event into a `RawUdp`, or `None` if it's not a UDP IPv4 event
/// from a process of interest.
///
/// Runs on ferrisetw's thread for *every* UDP packet on the PC, so it filters
/// early: wrong opcode → stop; wrong PID → stop.
///
/// Steps:
///   1. Check the opcode (send or receive).
///   2. Look up the event's schema (its field layout) and create a parser.
///   3. Read the `PID` field, and keep only the game's or this program's own (its own
///      packets are needed for calibration).
///   4. Read the remaining fields. `try_parse::<T>("name")` reads a named
///      field as type `T`; any failure is counted in `diag` and the event
///      is dropped.
fn parse_event(
    record: &EventRecord,
    locator: &SchemaLocator,
    self_pid: u32,
    game_pid: u32,
    steam_pid: u32,
    diag: &Diag,
) -> Option<RawUdp> {
    let op = record.opcode();
    diag.note_event(op);
    let dir = match op {
        OP_SEND_V4 => Direction::Send,
        OP_RECV_V4 => Direction::Recv,
        _ => return None,
    };
    diag.udp_v4.fetch_add(1, Ordering::Relaxed);
    let schema = match locator.event_schema(record) {
        Ok(s) => s,
        Err(e) => {
            diag.schema_err.fetch_add(1, Ordering::Relaxed);
            diag.note_err(format!("schema: {e:?}"));
            return None;
        }
    };
    let p = Parser::create(record, &schema);
    // A small macro so each field failure records which field broke.
    macro_rules! field {
        ($name:literal) => {
            match p.try_parse($name) {
                Ok(v) => v,
                Err(e) => {
                    diag.field_err.fetch_add(1, Ordering::Relaxed);
                    diag.note_err(format!("field {}: {e:?}", $name));
                    return None;
                }
            }
        };
    }
    let pid: u32 = field!("PID");
    if pid == self_pid {
        diag.self_pid.fetch_add(1, Ordering::Relaxed);
    }
    if game_pid != ALL_PIDS && pid != game_pid && pid != steam_pid && pid != self_pid {
        return None;
    }
    let ft = record.raw_timestamp();
    Some(RawUdp {
        t_ns: (ft - FILETIME_UNIX_EPOCH) as i128 * 100,
        pid,
        dir,
        daddr: field!("daddr"),
        saddr: field!("saddr"),
        dport: field!("dport"),
        sport: field!("sport"),
        size: field!("size"),
    })
}

/// Turn one `TcpIp` event into a `RawTcp`, or `None` if it isn't one of
/// steam.exe's IPv4 TCP events. Runs on ferrisetw's thread for every TCP
/// event on the PC, so, like [`parse_event`], it checks the opcode first.
/// Sends carry steam.exe's PID, and their local port is remembered in
/// `ports` (raw, undecoded values). Receives, copies and retransmits are
/// kept when their local port is in `ports` (or the PID matches), because
/// the kernel doesn't log steam.exe's PID on receives, and a retransmit
/// driven by TCP's own timer is likely logged the same way. Events whose
/// remote is in `skip` (settled as no peer's, see [`TcpSkip`]) end here too.
fn parse_tcp_event(
    record: &EventRecord,
    locator: &SchemaLocator,
    steam_pid: u32,
    ports: &mut SteamPorts,
    skip: &SkipSet,
    diag: &Diag,
) -> Option<RawTcp> {
    let op = record.opcode();
    diag.note_event(op);
    let kind = match op {
        OP_TCP_SEND_V4 => TcpKind::Send,
        OP_TCP_RECV_V4 => TcpKind::Recv,
        OP_TCP_RETRANSMIT_V4 => TcpKind::Retransmit,
        OP_TCP_COPY_V4 => TcpKind::Copy,
        _ => return None,
    };
    if steam_pid == u32::MAX {
        return None;
    }
    diag.udp_v4.fetch_add(1, Ordering::Relaxed);
    let schema = match locator.event_schema(record) {
        Ok(s) => s,
        Err(e) => {
            diag.schema_err.fetch_add(1, Ordering::Relaxed);
            diag.note_err(format!("tcp schema: {e:?}"));
            return None;
        }
    };
    let p = Parser::create(record, &schema);
    macro_rules! field {
        ($name:literal) => {
            match p.try_parse($name) {
                Ok(v) => v,
                Err(e) => {
                    diag.field_err.fetch_add(1, Ordering::Relaxed);
                    diag.note_err(format!("tcp field {}: {e:?}", $name));
                    return None;
                }
            }
        };
    }
    let pid: u32 = field!("PID");
    let is_steam = pid == steam_pid;
    // Most of the PC's TCP events end here, before two more field reads
    // (see `drops_before_ports` for why the result is the same).
    if drops_before_ports(kind, is_steam, ports) {
        return None;
    }
    let sport: u16 = field!("sport");
    let dport: u16 = field!("dport");
    let Some(remote_is_d) = keep_tcp(kind, is_steam, sport, dport, ports) else {
        let inbound = matches!(kind, TcpKind::Recv | TcpKind::Copy);
        if inbound
            && !ports.is_empty()
            && diag.claim_dropped_slot()
            && let Ok(mut v) = diag.dropped_samples.lock()
        {
            let known: Vec<String> = ports.iter().map(|p| format!("{p:#06x}")).collect();
            v.push(format!(
                "op={op} pid={pid} sport={sport:#06x} dport={dport:#06x} known=[{}]",
                known.join(",")
            ));
        }
        return None;
    };
    let daddr: u32 = field!("daddr");
    let saddr: u32 = field!("saddr");
    let remote = if remote_is_d {
        (daddr, dport)
    } else {
        (saddr, sport)
    };
    if skip.lock().is_ok_and(|set| set.contains(&remote)) {
        return None;
    }
    let ft = record.raw_timestamp();
    Some(RawTcp {
        t_ns: (ft - FILETIME_UNIX_EPOCH) as i128 * 100,
        pid,
        kind,
        daddr,
        saddr,
        dport,
        sport,
        size: field!("size"),
        remote_is_d,
        // Optional: a missing field must not drop the event.
        send_times: (kind == TcpKind::Send)
            .then(|| Some((p.try_parse("startime").ok()?, p.try_parse("endtime").ok()?)))
            .flatten(),
    })
}

/// The TCP keep rule (see [`parse_tcp_event`]). Returns `None` to drop the
/// event, else whether `daddr:dport` is the remote side.
///
/// Outbound events with steam.exe's PID have the local port in `sport`,
/// which is learned. Other events are kept when either port is a learned
/// local port, and the *other* side is the remote. E3 showed why both:
/// receives were never kept when only `dport` was checked, which means the
/// kernel's TCP events name the local side `saddr:sport` in both
/// directions (unlike its UDP events, where "source" follows the packet).
/// Checking both sides stays correct either way.
///
/// Retransmits are kept by port too: one resent by TCP's retransmission
/// timer runs in the kernel, not on a steam.exe thread, so like a receive
/// it may carry no steam.exe PID. Only events with steam.exe's PID (sends
/// and the retransmits it drives itself) teach ports.
fn keep_tcp(
    kind: TcpKind,
    is_steam: bool,
    sport: u16,
    dport: u16,
    ports: &mut SteamPorts,
) -> Option<bool> {
    match kind {
        TcpKind::Send | TcpKind::Retransmit if is_steam => {
            ports.learn(sport);
            Some(true)
        }
        TcpKind::Send => None,
        TcpKind::Recv | TcpKind::Copy | TcpKind::Retransmit => {
            if ports.hit(sport) {
                Some(true)
            } else if ports.hit(dport) || is_steam {
                Some(false)
            } else {
                None
            }
        }
    }
}

/// Whether an event is certain to be dropped before its ports are read:
/// a send without steam.exe's PID, or any event without it while no port
/// has been learned. For both, [`keep_tcp`] returns `None` whatever the
/// ports and changes nothing (`hit` on an empty set is a no-op), and the
/// dropped-sample note in [`parse_tcp_event`] is skipped (a send isn't
/// inbound; an empty set skips it), so returning early is the same result.
fn drops_before_ports(kind: TcpKind, is_steam: bool, ports: &SteamPorts) -> bool {
    !is_steam && (kind == TcpKind::Send || ports.is_empty())
}

/// Start the kernel UDP trace. Requires administrator rights.
// How the pieces connect:
//
//   ferrisetw thread                      main thread (monitor.rs)
//   ----------------                      ------------------------
//   callback(event) ──tx.send(RawUdp)──►  rx.try_recv() in the loop
//   gp.load()  ◄──── shared AtomicU32 ──  game_pid.store(pid)
//   sp.load()  ◄──── shared AtomicU32 ──  steam_pid.store(pid)
//
// - `channel()` creates a Sender (`tx`) and Receiver (`rx`). Sending *moves*
//   the value into the queue, so no locking is needed.
// - `Arc` = "atomically reference-counted": shared ownership across threads.
//   `Arc::clone` just bumps a counter; both handles point at the same atomic.
// - `AtomicU32` can be read and written from several threads without a lock.
//   `Ordering::Relaxed` is enough: only the latest PID is needed eventually,
//   not ordering with other memory.
// - `move |...| { ... }` makes the closure take ownership of `tx`, `gp` and
//   `self_pid`. That's required, because the closure outlives this function.
//   The compiler checks that everything it captures is safe to send to
//   another thread (`Send`).
// - `.map_err(...)` converts ferrisetw's error type into anyhow's, and
//   `.context(...)` adds the likely fix to the message.
pub fn start() -> Result<UdpTrace> {
    start_with(false)
}

/// Start the kernel trace; with `tcp`, also read steam.exe's TCP events (a
/// second provider on the same session, its own callback, channel and
/// counters). Without it, the trace is exactly the UDP-only one.
pub fn start_with(tcp: bool) -> Result<UdpTrace> {
    let (tx, rx): (Sender<RawUdp>, Receiver<RawUdp>) = channel();
    let game_pid = Arc::new(AtomicU32::new(u32::MAX));
    let steam_pid = Arc::new(AtomicU32::new(u32::MAX));
    let self_pid = std::process::id();
    let gp = Arc::clone(&game_pid);
    let sp = Arc::clone(&steam_pid);
    let diag = Arc::new(Diag::default());
    let d = Arc::clone(&diag);
    let callback = move |record: &EventRecord, locator: &SchemaLocator| {
        if let Some(ev) = parse_event(
            record,
            locator,
            self_pid,
            gp.load(Ordering::Relaxed),
            sp.load(Ordering::Relaxed),
            &d,
        ) {
            let _ = tx.send(ev);
        }
    };
    let provider = Provider::kernel(&UDP_IP_PROVIDER)
        .add_callback(callback)
        .build();
    // The name holds this process's number, so only a trace this process
    // left running can have it (an earlier run whose stop failed): stop
    // that one first, or starting would fail on the name.
    let name = format!("ds3sm-udp-{self_pid}");
    let _ = ferrisetw::trace::stop_trace_by_name(&name);
    let mut builder = KernelTrace::new().named(name).enable(provider);
    let (mut tcp_rx, mut tcp_diag, mut tcp_skip) = (None, None, None);
    if tcp {
        let (ttx, trx): (Sender<RawTcp>, Receiver<RawTcp>) = channel();
        let td = Arc::new(Diag::default());
        let (sp2, td2) = (Arc::clone(&steam_pid), Arc::clone(&td));
        let mut ports = SteamPorts::default();
        let skip = SkipSet::default();
        let skip2 = Arc::clone(&skip);
        let tcp_cb = move |record: &EventRecord, locator: &SchemaLocator| {
            if let Some(ev) = parse_tcp_event(
                record,
                locator,
                sp2.load(Ordering::Relaxed),
                &mut ports,
                &skip2,
                &td2,
            ) {
                let _ = ttx.send(ev);
            }
        };
        builder = builder.enable(
            Provider::kernel(&TCP_IP_PROVIDER)
                .add_callback(tcp_cb)
                .build(),
        );
        tcp_rx = Some(trx);
        tcp_diag = Some(td);
        tcp_skip = Some(skip);
    }
    let trace = builder
        .start_and_process()
        .map_err(|e| anyhow!("{e:?}"))
        .context("starting kernel ETW trace (run as administrator)")?;
    Ok(UdpTrace {
        _trace: trace,
        game_pid,
        steam_pid,
        rx,
        diag,
        tcp_rx,
        tcp_diag,
        tcp_skip,
    })
}

/// Name prefixes of ds3sm's own trace sessions, each followed by the
/// process ID of the ds3sm that started it: this module's kernel trace, the
/// relay header reading's and its self-test's control trace (`pktcap.rs`).
const SESSION_PREFIXES: [&str; 3] = ["ds3sm-udp-", "ds3sm-pktmon-", "ds3sm-control-"];

/// The process ID in a ds3sm trace session's name, `None` for a session
/// that isn't one of ds3sm's.
fn session_pid(name: &str) -> Option<u32> {
    let rest = SESSION_PREFIXES.iter().find_map(|p| name.strip_prefix(p))?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse().ok()
}

/// Stop the trace sessions a ds3sm stopped hard (a crash, Task Manager)
/// left running: a session outlives its process and runs in the kernel
/// until the PC restarts. Only sessions named for a ds3sm whose process has
/// ended are stopped (a running ds3sm's, a command-line monitor's say, is
/// left alone, as is anyone else's). Needs administrator rights (without,
/// nothing is listed or stopped). Returns how many were stopped.
pub fn stop_leftover_sessions() -> usize {
    let me = std::process::id();
    let mut stopped = 0;
    for name in session_names() {
        let Some(pid) = session_pid(&name) else {
            continue;
        };
        if pid == me || crate::win::process_running(pid) {
            continue;
        }
        if ferrisetw::trace::stop_trace_by_name(&name).is_ok() {
            stopped += 1;
        }
    }
    stopped
}

/// The names of the PC's running trace sessions (up to 64, Windows' limit
/// for this call; empty on failure).
fn session_names() -> Vec<String> {
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Diagnostics::Etw::{EVENT_TRACE_PROPERTIES, QueryAllTracesW};
    const MAX: usize = 64;
    // Room for the properties, then the session name and log file name
    // (1024 UTF-16 units each), as the call requires.
    const NAME_UNITS: usize = 1024;
    let head = std::mem::size_of::<EVENT_TRACE_PROPERTIES>();
    let size = head + 2 * NAME_UNITS * 2;
    // u64 words keep each block aligned for the structure.
    let mut blocks: Vec<Vec<u64>> = (0..MAX).map(|_| vec![0u64; size.div_ceil(8)]).collect();
    let mut ptrs: Vec<*mut EVENT_TRACE_PROPERTIES> = blocks
        .iter_mut()
        .map(|b| {
            let p = b.as_mut_ptr().cast::<EVENT_TRACE_PROPERTIES>();
            // SAFETY: each block is zeroed, 8-byte aligned and at least
            // `size` bytes, which holds the structure.
            unsafe {
                (*p).Wnode.BufferSize = size as u32;
                (*p).LoggerNameOffset = head as u32;
                (*p).LogFileNameOffset = (head + NAME_UNITS * 2) as u32;
            }
            p
        })
        .collect();
    let mut count = 0u32;
    // SAFETY: every pointer is a block prepared above, alive for the call.
    if unsafe { QueryAllTracesW(&mut ptrs, &mut count) } != ERROR_SUCCESS {
        return Vec::new();
    }
    ptrs.iter()
        .take((count as usize).min(MAX))
        .filter_map(|&p| {
            // SAFETY: Windows filled the block; the name is 0-terminated
            // UTF-16 at `LoggerNameOffset`, within the block.
            unsafe {
                let off = (*p).LoggerNameOffset as usize;
                if off == 0 || off >= size {
                    return None;
                }
                let start = p.cast::<u8>().add(off).cast::<u16>();
                let max = (size - off) / 2;
                let len = (0..max).find(|&i| *start.add(i) == 0)?;
                String::from_utf16(std::slice::from_raw_parts(start, len)).ok()
            }
        })
        .collect()
}

// --- Calibration -----------------------------------------------------------
/// TEST-NET-1 address (RFC 5737): never routed, safe to send to.
const CAL_ADDR: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);
/// Port chosen so the swapped and unswapped values differ (0xC351 vs 0x51C3).
const CAL_PORT: u16 = 50001;
const CAL_SIZE: usize = 37;

/// Work out ETW's byte order by sending one known datagram.
/// Events seen meanwhile (other than the probe) are returned so none are lost.
// Steps:
//   1. Open a UDP socket on any free local port.
//   2. Every 500 ms, send a 37-byte packet to 192.0.2.1:50001.
//   3. Watch the channel for a 37-byte send from this program's own PID.
//   4. Compare its raw address and port with the known values, both as-is and
//      byte-swapped, to learn which interpretation is right.
// `recv_timeout` waits up to 100 ms for an event, so the loop stays
// responsive and can re-send.
pub fn calibrate(trace: &UdpTrace) -> Result<(ByteOrder, Vec<RawUdp>)> {
    let sock = UdpSocket::bind("0.0.0.0:0")?;
    let self_pid = std::process::id();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut kept = Vec::new();
    let mut next_send = Instant::now();
    let mut send_err: Option<String> = None;
    while Instant::now() < deadline {
        if Instant::now() >= next_send {
            // Don't stop on errors: some networks reject TEST-NET outright, and
            // the send event is what's needed. Keep the error for the report.
            if let Err(e) = sock.send_to(&[0u8; CAL_SIZE], SocketAddrV4::new(CAL_ADDR, CAL_PORT)) {
                send_err.get_or_insert(e.to_string());
            }
            next_send = Instant::now() + Duration::from_millis(500);
        }
        match trace.rx.recv_timeout(Duration::from_millis(100)) {
            Ok(ev)
                if ev.pid == self_pid
                    && ev.dir == Direction::Send
                    && ev.size as usize == CAL_SIZE =>
            {
                let swap_addr = Ipv4Addr::from(ev.daddr.swap_bytes()) == CAL_ADDR;
                let plain_addr = Ipv4Addr::from(ev.daddr) == CAL_ADDR;
                let swap_port = ev.dport.swap_bytes() == CAL_PORT;
                let plain_port = ev.dport == CAL_PORT;
                if (swap_addr || plain_addr) && (swap_port || plain_port) {
                    return Ok((
                        ByteOrder {
                            swap_addr,
                            swap_port,
                        },
                        kept,
                    ));
                }
                return Err(anyhow!(
                    "ETW calibration packet had unexpected fields: daddr={:#x} dport={:#x}",
                    ev.daddr,
                    ev.dport
                ));
            }
            Ok(ev) if ev.pid != self_pid => kept.push(ev),
            Ok(_) => {}
            Err(_) => {}
        }
    }
    Err(anyhow!(
        "no ETW UDP event seen for the calibration packet within 5 s ({}; send_err={})",
        trace.diag.summary(),
        send_err.as_deref().unwrap_or("none")
    ))
}

// ---------------------------------------------------------------------------
// Unit test: decoding uses the remote side and applies the byte order.
// ---------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;

    /// The callback must sit on the UdpIp class, not TcpIp (see `UDP_IP_PROVIDER`).
    #[test]
    fn provider_is_udpip_class() {
        assert_eq!(
            UDP_IP_PROVIDER.guid,
            GUID::from("bf3a50c5-a9c9-4988-a005-2df0b7c80f80")
        );
    }

    #[test]
    fn tcp_provider_is_tcpip_class_on_the_same_flag() {
        assert_eq!(
            TCP_IP_PROVIDER.guid,
            GUID::from("9a280ac0-c8e0-11d1-84e2-00c04fb998a2")
        );
        assert_eq!(TCP_IP_PROVIDER.flags, UDP_IP_PROVIDER.flags);
    }

    /// E3: receives carried no steam.exe PID. They're kept by local port,
    /// learned from steam.exe's sends; other processes' traffic is not.
    #[test]
    fn tcp_receives_are_kept_by_steams_local_port() {
        let mut ports = SteamPorts::default();
        // Before any send, a receive on the port isn't known yet.
        assert_eq!(
            keep_tcp(TcpKind::Recv, false, 53795, 49202, &mut ports),
            None
        );
        // A steam.exe send from local port 53795 teaches the port.
        assert_eq!(
            keep_tcp(TcpKind::Send, true, 53795, 49202, &mut ports),
            Some(true)
        );
        // Kernel TCP layout (E3): local side in saddr:sport, so the
        // remote is daddr:dport.
        assert_eq!(
            keep_tcp(TcpKind::Recv, false, 53795, 49202, &mut ports),
            Some(true)
        );
        assert_eq!(
            keep_tcp(TcpKind::Copy, false, 53795, 49202, &mut ports),
            Some(true)
        );
        // UDP-style layout (source = sender) would also be handled.
        assert_eq!(
            keep_tcp(TcpKind::Recv, false, 49202, 53795, &mut ports),
            Some(false)
        );
        // Another process: its sends are dropped and teach nothing.
        assert_eq!(keep_tcp(TcpKind::Send, false, 60000, 443, &mut ports), None);
        assert_eq!(keep_tcp(TcpKind::Recv, false, 443, 60000, &mut ports), None);
        // The set stays bounded.
        for p in 0..200u16 {
            keep_tcp(TcpKind::Send, true, 1000 + p, 80, &mut ports);
        }
        assert!(ports.last_used.len() <= MAX_STEAM_TCP_PORTS);
        assert!(ports.last_used.contains_key(&1199));
    }

    /// Past the bound, only the least recently used port goes: a live
    /// connection that keeps receiving keeps its port through a burst of
    /// new ones.
    #[test]
    fn a_full_port_set_evicts_the_least_recently_used() {
        let mut ports = SteamPorts::default();
        keep_tcp(TcpKind::Send, true, 53795, 49202, &mut ports);
        for p in 0..200u16 {
            keep_tcp(TcpKind::Send, true, 1000 + p, 80, &mut ports);
            // The fallback connection is still receiving.
            keep_tcp(TcpKind::Recv, false, 53795, 49202, &mut ports);
        }
        assert_eq!(ports.last_used.len(), MAX_STEAM_TCP_PORTS);
        assert!(ports.last_used.contains_key(&53795));
        assert!(ports.last_used.contains_key(&1199));
        assert!(!ports.last_used.contains_key(&1000), "oldest gone");
    }

    /// A retransmit without steam.exe's PID (timer-driven, kernel context)
    /// is kept by the learned local port; it teaches no port itself.
    #[test]
    fn tcp_retransmits_are_kept_by_port_too() {
        let mut ports = SteamPorts::default();
        assert_eq!(
            keep_tcp(TcpKind::Retransmit, false, 53795, 49202, &mut ports),
            None
        );
        keep_tcp(TcpKind::Send, true, 53795, 49202, &mut ports);
        assert_eq!(
            keep_tcp(TcpKind::Retransmit, false, 53795, 49202, &mut ports),
            Some(true)
        );
        assert_eq!(
            keep_tcp(TcpKind::Retransmit, true, 53795, 49202, &mut ports),
            Some(true)
        );
        // Another process's retransmit on an unknown port is dropped.
        assert_eq!(
            keep_tcp(TcpKind::Retransmit, false, 60000, 443, &mut ports),
            None
        );
        assert!(!ports.last_used.contains_key(&60000));
    }

    /// The dropped-sample lock is taken for the first few drops only.
    #[test]
    fn dropped_samples_are_claimed_at_most_ten_times() {
        let d = Diag::default();
        let claimed = (0..1000).filter(|_| d.claim_dropped_slot()).count();
        assert_eq!(claimed, MAX_DROPPED_SAMPLES as usize);
        assert_eq!(
            d.dropped_claimed.load(Ordering::Relaxed),
            MAX_DROPPED_SAMPLES
        );
    }

    /// The early drop in `parse_tcp_event` must match `keep_tcp`: every
    /// event it drops is one `keep_tcp` drops too, without changing the
    /// port set, and without the dropped-sample note (inbound and a
    /// non-empty set).
    #[test]
    fn early_tcp_drop_matches_keep_tcp() {
        let kinds = [
            TcpKind::Send,
            TcpKind::Recv,
            TcpKind::Retransmit,
            TcpKind::Copy,
        ];
        let pairs = [(53795, 49202), (49202, 53795), (60000, 443)];
        for learned in [false, true] {
            for kind in kinds {
                for is_steam in [false, true] {
                    for (sport, dport) in pairs {
                        let mut ports = SteamPorts::default();
                        if learned {
                            ports.learn(53795);
                        }
                        if !drops_before_ports(kind, is_steam, &ports) {
                            continue;
                        }
                        assert!(!is_steam);
                        let inbound = matches!(kind, TcpKind::Recv | TcpKind::Copy);
                        assert!(!(inbound && !ports.is_empty()), "no sample lost");
                        let (tick, before) = (ports.tick, ports.last_used.clone());
                        assert_eq!(keep_tcp(kind, is_steam, sport, dport, &mut ports), None);
                        assert_eq!(ports.tick, tick);
                        assert_eq!(ports.last_used, before);
                    }
                }
            }
        }
    }

    /// Opcode bits are set once and kept; every event is counted.
    #[test]
    fn opcode_bits_are_set_once_per_opcode() {
        let d = Diag::default();
        for op in [10u8, 10, 11, 200, 10] {
            d.note_event(op);
        }
        assert_eq!(d.total.load(Ordering::Relaxed), 5);
        assert_eq!(d.opcodes[0].load(Ordering::Relaxed), (1 << 10) | (1 << 11));
        assert_eq!(d.opcodes[3].load(Ordering::Relaxed), 1 << (200 - 192));
    }

    #[test]
    fn tcp_decode_uses_remote_side_for_each_kind() {
        let bo = ByteOrder {
            swap_addr: true,
            swap_port: true,
        };
        let peer = u32::from(Ipv4Addr::new(192, 0, 2, 15)).swap_bytes();
        let me = u32::from(Ipv4Addr::new(192, 0, 2, 9)).swap_bytes();
        let want = SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 15), 49202);
        for (kind, daddr, saddr, dport, sport, remote_is_d) in [
            (TcpKind::Send, peer, me, 49202u16, 53795u16, true),
            (TcpKind::Retransmit, peer, me, 49202, 53795, true),
            (TcpKind::Recv, peer, me, 49202, 53795, true),
            (TcpKind::Recv, me, peer, 53795, 49202, false),
        ] {
            let r = RawTcp {
                t_ns: 1,
                pid: 7,
                kind,
                daddr,
                saddr,
                dport: dport.swap_bytes(),
                sport: sport.swap_bytes(),
                size: 87,
                remote_is_d,
                send_times: None,
            };
            let s = bo.decode_tcp(&r);
            assert_eq!(s.remote, want, "{kind:?}");
            assert_eq!((s.kind, s.size, s.pid), (kind, 87, 7));
        }
    }

    #[test]
    fn decode_uses_remote_side() {
        let bo = ByteOrder {
            swap_addr: true,
            swap_port: true,
        };
        let ip_be = u32::from(Ipv4Addr::new(203, 0, 113, 5)).swap_bytes();
        let r = RawUdp {
            t_ns: 1,
            pid: 1,
            dir: Direction::Recv,
            daddr: 0,
            saddr: ip_be,
            dport: 0,
            sport: 27015u16.swap_bytes(),
            size: 68,
        };
        let d = bo.decode(&r);
        assert_eq!(
            d.remote,
            SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 5), 27015)
        );
    }

    /// A remote that carries steam.exe TCP traffic for the settling time
    /// without being a peer's is dropped in the callback; a remote that
    /// becomes a peer's on the way, or later, is let through.
    #[test]
    fn tcp_remotes_settled_as_no_peers_are_skipped() {
        const S: i128 = 1_000_000_000;
        let raw = |t_ns, daddr, dport| RawTcp {
            t_ns,
            pid: 7,
            kind: TcpKind::Recv,
            daddr,
            saddr: 1,
            dport,
            sport: 2,
            size: 1400,
            remote_is_d: true,
            send_times: None,
        };
        let (cdn, peer) = (u32::from(Ipv4Addr::new(192, 0, 2, 80)), 0xC0000210);
        let ep = SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 80), 443);
        let shared = SkipSet::default();
        let mut sk = TcpSkip::new(Arc::clone(&shared));
        let skipped = |k| shared.lock().unwrap().contains(&k);
        sk.not_peer(&raw(0, cdn, 443), ep);
        sk.not_peer(&raw(29 * S, cdn, 443), ep);
        assert!(!skipped((cdn, 443)), "not settled yet");
        sk.not_peer(&raw(30 * S, cdn, 443), ep);
        assert!(skipped((cdn, 443)));
        // Not a peer: stays skipped. Now a peer's: let through again.
        sk.readmit(|_| false);
        assert!(skipped((cdn, 443)));
        sk.readmit(|e| *e == ep);
        assert!(!skipped((cdn, 443)));
        // A fallback reported late: its first segments were no peer's, then
        // it became one, which ends its settling.
        let pep = SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 16), 49202);
        sk.not_peer(&raw(100 * S, peer, 49202), pep);
        sk.peer(&raw(101 * S, peer, 49202));
        sk.not_peer(&raw(140 * S, peer, 49202), pep);
        assert!(!skipped((peer, 49202)));
        assert_eq!(raw(0, cdn, 443).remote_raw(), (cdn, 443));
        let inbound = RawTcp {
            remote_is_d: false,
            ..raw(0, cdn, 443)
        };
        assert_eq!(inbound.remote_raw(), (1, 2));
    }

    /// Only ds3sm's two session names with a whole process number count.
    #[test]
    fn leftover_sessions_are_known_by_name() {
        assert_eq!(session_pid("ds3sm-udp-4242"), Some(4242));
        assert_eq!(session_pid("ds3sm-pktmon-17"), Some(17));
        for other in [
            "ds3sm-udp-",
            "ds3sm-udp-12x",
            "ds3sm-udp--1",
            "ds3sm-pktmon-99999999999",
            "ds3sm-trace-12",
            "NT Kernel Logger",
            "Ds3sm-udp-12",
            "xds3sm-udp-12",
        ] {
            assert_eq!(session_pid(other), None, "{other}");
        }
    }
}
