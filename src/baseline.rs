//! Your own connection, next to the players' ("Am I lagging?", first part).
//!
//! A small thread sends, once a second:
//! - an ICMP echo to the **router** (your local network: Wi-Fi, cable);
//! - a STUN binding request to the **Valve relay** Steam itself uses (your
//!   internet connection up to Steam's network). Valve relays don't answer
//!   ping but do answer STUN on port 3478, as they do for Steam (captures:
//!   classic RFC 3489 binding responses with a MAPPED-ADDRESS).
//!
//! The first STUN answer also names this PC's public address, used once, in
//! memory only, to estimate the home location when `ds3sm.toml` doesn't set
//! one. With `--no-baseline` only that is asked for: one request a second
//! until the first answer, at most [`ADDRESS_TRIES`] in all.
//!
//! Cost: two tiny packets a second on a mostly sleeping thread. The monitor
//! logs one summary row per target every 10 s (`baseline` table), not each
//! probe. [`verdict`] turns "two players stalled at once" plus the baseline
//! into a likely cause.
//!
//! The thorough check ([`burst`], `ds3sm-cli check`) is the second part: a short
//! burst on demand, in the section below `Recent`.

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

/// STUN binding request / success response (RFC 3489).
const BINDING_REQUEST: u16 = 0x0001;
const BINDING_SUCCESS: u16 = 0x0101;
const ATTR_MAPPED: u16 = 0x0001;
const ATTR_XOR_MAPPED: u16 = 0x0020;
const MAGIC: u32 = 0x2112_A442;
pub const STUN_PORT: u16 = 3478;
const PROBE_EVERY: Duration = Duration::from_secs(1);
const TIMEOUT: Duration = Duration::from_millis(900);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Target {
    Router,
    Relay,
}

impl Target {
    pub fn as_str(self) -> &'static str {
        match self {
            Target::Router => "router",
            Target::Relay => "relay",
        }
    }
}

#[derive(Debug)]
pub enum Msg {
    /// This PC's public address (first STUN answer only).
    PublicIp(Ipv4Addr),
    /// One probe: round trip in ms, or `None` when lost.
    Probe {
        target: Target,
        t_ns: i128,
        rtt_ms: Option<f64>,
    },
}

/// A classic STUN binding request with this transaction ID.
pub fn stun_request(txid: &[u8; 16]) -> [u8; 20] {
    let mut p = [0u8; 20];
    p[..2].copy_from_slice(&BINDING_REQUEST.to_be_bytes());
    p[4..].copy_from_slice(txid);
    p
}

/// The mapped (public) address in a binding success answering `txid`.
pub fn stun_mapped(p: &[u8], txid: &[u8; 16]) -> Option<SocketAddrV4> {
    let be16 = |i: usize| Some(u16::from_be_bytes([*p.get(i)?, *p.get(i + 1)?]));
    if be16(0)? != BINDING_SUCCESS || p.get(4..20)? != txid {
        return None;
    }
    let end = (20 + usize::from(be16(2)?)).min(p.len());
    let mut i = 20;
    let mut xor = None;
    while i + 4 <= end {
        let (at, len) = (be16(i)?, usize::from(be16(i + 2)?));
        let v = p.get(i + 4..i + 4 + len)?;
        if len == 8 && v[1] == 1 {
            let port = u16::from_be_bytes([v[2], v[3]]);
            let ip = Ipv4Addr::new(v[4], v[5], v[6], v[7]);
            match at {
                ATTR_MAPPED => return Some(SocketAddrV4::new(ip, port)),
                ATTR_XOR_MAPPED => {
                    let m = MAGIC.to_be_bytes();
                    let ip = u32::from(ip) ^ MAGIC;
                    xor = Some(SocketAddrV4::new(
                        Ipv4Addr::from(ip),
                        port ^ u16::from_be_bytes([m[0], m[1]]),
                    ));
                }
                _ => {}
            }
        }
        i += 4 + ((len + 3) & !3);
    }
    xor
}

/// The likely cause when two or more players stall at the same moment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The router stopped answering too: Wi-Fi, cable or router.
    LocalNetwork,
    /// The router was fine, the Valve relay wasn't: your internet
    /// connection or ISP.
    Internet,
    /// Both answered normally: beyond your connection (a Steam relay path
    /// the players share, or the players themselves).
    NotYou,
    /// No internet baseline (off, or the relay isn't known yet): several
    /// players at once still points to you.
    ProbablyYou,
}

impl Verdict {
    pub fn text(self) -> &'static str {
        match self {
            Verdict::LocalNetwork => "your local network (Wi-Fi, cable or router) stalled too",
            Verdict::Internet => {
                "your router was fine but Steam's relay stopped answering: your internet connection or ISP"
            }
            Verdict::NotYou => {
                "your router and Steam's relay answered normally: likely not your connection (a shared Steam path or the players)"
            }
            Verdict::ProbablyYou => {
                "several players at once usually means your side (baseline off)"
            }
        }
    }
    pub fn log_name(self) -> &'static str {
        match self {
            Verdict::LocalNetwork => "local_network",
            Verdict::Internet => "internet",
            Verdict::NotYou => "not_you",
            Verdict::ProbablyYou => "probably_you",
        }
    }
}

/// `router_bad`/`relay_bad`: a lost probe or a spike near the stall.
/// `None` = that target isn't being probed.
pub fn verdict(router_bad: Option<bool>, relay_bad: Option<bool>) -> Verdict {
    match (router_bad, relay_bad) {
        (Some(true), _) => Verdict::LocalNetwork,
        (_, Some(true)) => Verdict::Internet,
        (Some(false), Some(false)) => Verdict::NotYou,
        _ => Verdict::ProbablyYou,
    }
}

/// Recent probes of one target, for the table and the stall check.
#[derive(Default)]
pub struct Recent {
    probes: std::collections::VecDeque<(i128, Option<f64>)>,
}

/// How much history the table and the stall check look at.
const RECENT_NS: i128 = 30_000_000_000;

impl Recent {
    pub fn push(&mut self, t_ns: i128, rtt: Option<f64>) {
        self.probes.push_back((t_ns, rtt));
        while self
            .probes
            .front()
            .is_some_and(|(t, _)| t_ns - t > RECENT_NS)
        {
            self.probes.pop_front();
        }
    }

    pub fn is_empty(&self) -> bool {
        self.probes.is_empty()
    }

    /// (median ms, lost, sent) over the last 30 s.
    pub fn summary(&self) -> Option<(f64, usize, usize)> {
        let mut v: Vec<f64> = self.probes.iter().filter_map(|(_, r)| *r).collect();
        let lost = self.probes.len() - v.len();
        if self.probes.is_empty() {
            return None;
        }
        v.sort_by(f64::total_cmp);
        let med = v.get(v.len() / 2).copied().unwrap_or(f64::NAN);
        Some((med, lost, self.probes.len()))
    }

    /// The newest `N` probes, oldest first: when each was sent and its
    /// answer time (`None`: lost). Empty places come first.
    pub fn newest<const N: usize>(&self) -> [Option<(i128, Option<f64>)>; N] {
        let mut out = [None; N];
        let skip = self.probes.len().saturating_sub(N);
        let start = N - (self.probes.len() - skip);
        for (place, probe) in out[start..].iter_mut().zip(self.probes.iter().skip(skip)) {
            *place = Some(*probe);
        }
        out
    }

    /// (sent, lost, median, max) for probes at or after `since_ns`.
    pub fn stats_since(&self, since_ns: i128) -> (usize, usize, Option<f64>, Option<f64>) {
        let w: Vec<Option<f64>> = self
            .probes
            .iter()
            .filter(|(t, _)| *t >= since_ns)
            .map(|(_, r)| *r)
            .collect();
        let mut v: Vec<f64> = w.iter().flatten().copied().collect();
        v.sort_by(f64::total_cmp);
        (
            w.len(),
            w.len() - v.len(),
            v.get(v.len() / 2).copied(),
            v.last().copied(),
        )
    }

    /// A lost probe, or one 50+ ms above the median, within `win_ns` of `t`.
    pub fn bad_near(&self, t_ns: i128, win_ns: i128) -> bool {
        let med = self.summary().map_or(f64::INFINITY, |s| s.0);
        self.probes
            .iter()
            .filter(|(pt, _)| (pt - t_ns).abs() <= win_ns)
            .any(|(_, r)| r.is_none_or(|r| r > med + 50.0))
    }
}

// ---------------------------------------------------------------------------
// The thorough check ("Am I lagging?", second part): a short burst on demand.
// ---------------------------------------------------------------------------
//
// The 1/s baseline is cheap but coarse: 30 samples over 30 s can miss a
// burst of Wi-Fi loss. The thorough check probes the router and up to three
// Valve relays 20 times a second each for 10 s, then compares them: trouble
// at the router is the local network, trouble at every relay with a clean
// router is the internet connection, trouble at one relay is that route.
//
// Traffic at the defaults (4 targets x 20/s x 10 s = 800 probes):
// - relay: 48 B STUN request + 84 B answer (IP and UDP headers included),
//   3 x 20 x 132 B = 7,920 B/s;
// - router: 36 B ICMP echo + 36 B reply, 20 x 72 B = 1,440 B/s;
// about 9.4 kB/s (75 kbit/s) for 10 s, 94 kB in all: far below what the
// game itself sends, and nothing is sent once the check ends.

/// How long and how fast the thorough check probes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BurstPlan {
    pub secs: u64,
    /// Probes per second to each target.
    pub rate_hz: u32,
    /// A reply later than this counts as lost.
    pub timeout_ms: u64,
}

impl Default for BurstPlan {
    fn default() -> Self {
        BurstPlan {
            secs: 10,
            rate_hz: 20,
            timeout_ms: 500,
        }
    }
}

impl BurstPlan {
    /// The plan with every value in a safe range (1–60 s, 1–50 /s,
    /// 50–2000 ms), so a typo can't turn the check into a flood.
    fn clamped(&self) -> Self {
        BurstPlan {
            secs: self.secs.clamp(1, 60),
            rate_hz: self.rate_hz.clamp(1, 50),
            timeout_ms: self.timeout_ms.clamp(50, 2000),
        }
    }
}

/// One thing the burst probes: the router by ICMP echo, or a Valve relay by
/// STUN on port 3478.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BurstTarget {
    pub kind: Target,
    pub ip: Ipv4Addr,
}

impl BurstTarget {
    /// The printed name: `router`, or the relay's site code (never the
    /// address).
    pub fn label(&self) -> String {
        match self.kind {
            Target::Router => "router".into(),
            Target::Relay => crate::valve::site(self.ip)
                .map_or("Valve relay".into(), |s| format!("relay {}", s.code)),
        }
    }
}

/// One scheduled probe: when (from the start), to which target, and its
/// sequence number for that target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot {
    pub at: Duration,
    pub target: usize,
    pub seq: u32,
}

/// Every probe of the burst, in sending order. Targets take turns and the
/// gaps are equal (4 targets at 20/s: one probe every 12.5 ms, each target
/// every 50 ms), so no target ever gets probes back to back.
pub fn schedule(n_targets: usize, plan: &BurstPlan) -> Vec<Slot> {
    if n_targets == 0 {
        return Vec::new();
    }
    let p = plan.clamped();
    let per_target = p.secs * u64::from(p.rate_hz);
    let gap_ns = 1e9 / (f64::from(p.rate_hz) * n_targets as f64);
    (0..per_target * n_targets as u64)
        .map(|k| Slot {
            at: Duration::from_nanos((k as f64 * gap_ns) as u64),
            target: (k % n_targets as u64) as usize,
            seq: (k / n_targets as u64) as u32,
        })
        .collect()
}

/// What the burst measured for one target.
#[derive(Clone, Debug, PartialEq)]
pub struct BurstResult {
    pub target: BurstTarget,
    pub sent: u32,
    pub lost: u32,
    /// Min, median, p95 and max of the answered probes; `ipdv` is the
    /// jitter (mean absolute difference of consecutive RTTs, `stats.rs`).
    /// `None` when nothing answered.
    pub rtt: Option<crate::stats::Summary>,
    /// Most probes lost in a row (at 20/s, 3 in a row is a 150 ms hole).
    pub longest_loss_run: u32,
}

impl BurstResult {
    /// The result from per-probe outcomes in sending order (`None` = lost).
    pub fn from_samples(target: BurstTarget, samples: &[Option<f64>]) -> Self {
        let rtts: Vec<f64> = samples.iter().flatten().copied().collect();
        // A window as large as the burst: `Rolling` then summarises it all.
        let rtt = (!rtts.is_empty()).then(|| {
            let mut w = crate::stats::Rolling::new(rtts.len());
            rtts.iter().for_each(|&r| w.push(r));
            w.summary()
        });
        BurstResult {
            target,
            sent: samples.len() as u32,
            lost: (samples.len() - rtts.len()) as u32,
            rtt: rtt.flatten(),
            longest_loss_run: longest_loss_run(samples),
        }
    }

    pub fn loss_pct(&self) -> f64 {
        if self.sent == 0 {
            0.0
        } else {
            100.0 * f64::from(self.lost) / f64::from(self.sent)
        }
    }

    /// One printed line, e.g.
    /// `router      sent 200 lost 0 (0.0%)  min 0.5 med 0.9 p95 1.8 max 4.0 ms  jitter 0.3 ms  loss run 0`.
    pub fn line(&self) -> String {
        let head = format!("{:<11} ", self.target.label());
        if self.sent == 0 {
            return format!("{head}not tested");
        }
        let rtt = self.rtt.map_or("no answers".into(), |s| {
            format!(
                "min {:.1} med {:.1} p95 {:.1} max {:.1} ms  jitter {:.1} ms",
                s.min, s.median, s.p95, s.max, s.ipdv
            )
        });
        format!(
            "{head}sent {} lost {} ({:.1}%)  {rtt}  loss run {}",
            self.sent,
            self.lost,
            self.loss_pct(),
            self.longest_loss_run
        )
    }
}

/// Most `None`s in a row.
pub fn longest_loss_run(samples: &[Option<f64>]) -> u32 {
    let (mut run, mut best) = (0u32, 0u32);
    for s in samples {
        run = if s.is_none() { run + 1 } else { 0 };
        best = best.max(run);
    }
    best
}

/// Below this many probes a target isn't judged (the check was cancelled
/// early, or the target couldn't be probed).
pub const MIN_SENT: u32 = 10;
/// Loss at or above this share is bad. A wired router loses nothing; good
/// Wi-Fi well under 1%.
pub const LOSS_BAD_PCT: f64 = 2.0;
/// This many probes lost in a row is bad even when total loss is low: at
/// 20/s it is a hole of 150 ms or more, which players feel as a hitch.
pub const LOSS_RUN_BAD: u32 = 3;
/// Router p95 above this is bad: a router on a cable answers in 1–2 ms, so
/// tens of ms mean Wi-Fi retries or a busy router.
pub const ROUTER_P95_BAD_MS: f64 = 20.0;
/// Relay p95 this far above the relay's own median is bad. The median itself
/// depends on distance, so only the spread (spikes) is judged.
pub const RELAY_SPREAD_BAD_MS: f64 = 30.0;

/// `Some(true)` bad, `Some(false)` clean, `None` not judged.
fn is_bad(r: &BurstResult) -> Option<bool> {
    if r.sent < MIN_SENT {
        return None;
    }
    let lossy = r.loss_pct() >= LOSS_BAD_PCT || r.longest_loss_run >= LOSS_RUN_BAD;
    let spiky = r.rtt.is_some_and(|s| match r.target.kind {
        Target::Router => s.p95 > ROUTER_P95_BAD_MS,
        Target::Relay => s.p95 - s.median > RELAY_SPREAD_BAD_MS,
    });
    Some(lossy || spiky)
}

/// The thorough check's conclusion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckVerdict {
    /// The router lost or delayed probes: Wi-Fi, cable or router.
    LocalNetwork,
    /// Router clean (or not testable), every relay tested was bad.
    Internet { relays: usize },
    /// Router and some relays clean; these relays (labels) were bad.
    Route(Vec<String>),
    /// Everything answered cleanly.
    NotYou,
    /// Router clean, no relay tested.
    RouterOnly,
    /// Too little to judge.
    NoData,
}

impl CheckVerdict {
    pub fn text(&self) -> String {
        match self {
            CheckVerdict::LocalNetwork => {
                "your local network (Wi-Fi, cable or router) is losing or delaying packets: fix that first".into()
            }
            CheckVerdict::Internet { relays: 1 } => {
                "your router is fine but the Valve relay is not: your internet connection or ISP, or the route to that relay".into()
            }
            CheckVerdict::Internet { .. } => {
                "your router is fine but every Valve relay is not: your internet connection or ISP".into()
            }
            CheckVerdict::Route(bad) => format!(
                "your router and the other relays are fine; only {} had trouble: that route, not your connection",
                bad.join(", ")
            ),
            CheckVerdict::NotYou => {
                "your router and Steam's relays answered cleanly: if the game lags, it is likely not your connection".into()
            }
            CheckVerdict::RouterOnly => {
                "your local network is fine; no Valve relay was tested, so your internet connection is unchecked".into()
            }
            CheckVerdict::NoData => {
                "not enough answers to judge (cancelled, or nothing could be probed)".into()
            }
        }
    }
}

/// Turn burst results into a conclusion (thresholds above).
pub fn conclude(results: &[BurstResult]) -> CheckVerdict {
    let router = results
        .iter()
        .filter(|r| r.target.kind == Target::Router)
        .find_map(is_bad);
    let relays: Vec<(&BurstResult, bool)> = results
        .iter()
        .filter(|r| r.target.kind == Target::Relay)
        .filter_map(|r| is_bad(r).map(|b| (r, b)))
        .collect();
    let bad: Vec<String> = relays
        .iter()
        .filter(|(_, b)| *b)
        .map(|(r, _)| r.target.label())
        .collect();
    match router {
        Some(true) => CheckVerdict::LocalNetwork,
        _ if !bad.is_empty() && bad.len() == relays.len() => CheckVerdict::Internet {
            relays: relays.len(),
        },
        _ if !bad.is_empty() => CheckVerdict::Route(bad),
        _ if !relays.is_empty() => CheckVerdict::NotYou,
        Some(false) => CheckVerdict::RouterOnly,
        None => CheckVerdict::NoData,
    }
}

/// Most relays the check probes.
pub const MAX_CHECK_RELAYS: usize = 3;
/// Site order with no game and no home location: far apart on purpose
/// (Europe, North America east and west, Asia, South America), so the three
/// picked aren't all on one route.
const SPREAD_ORDER: &[&str] = &["fra", "iad", "lax", "sgp", "gru", "tyo", "syd"];

/// Choose up to three relays, one per site, from `candidates`: Valve relay
/// addresses known to answer STUN on 3478 (the monitor: the relays Steam
/// itself talks to on that port; `ds3sm-cli check`: the `--relay` addresses).
/// - `current` known (the monitor's baseline relay): it, then the two
///   candidates whose sites are nearest to its site;
/// - else with a home location: the three sites nearest home;
/// - else: the built-in spread order, then the rest as given.
///
/// Addresses at no known site sort last, in the order given.
pub fn pick_relays(
    current: Option<Ipv4Addr>,
    candidates: &[Ipv4Addr],
    home: Option<crate::geo::LatLon>,
) -> Vec<Ipv4Addr> {
    use crate::geo::{LatLon, great_circle_km};
    use crate::valve::site;
    let at = |ip: Ipv4Addr| {
        site(ip).map(|p| LatLon {
            lat: p.lat,
            lon: p.lon,
        })
    };
    let origin = current.and_then(at).or(home);
    let key = |ip: Ipv4Addr| -> f64 {
        match (origin, site(ip)) {
            (Some(o), Some(p)) => great_circle_km(
                o,
                LatLon {
                    lat: p.lat,
                    lon: p.lon,
                },
            ),
            (None, Some(p)) => SPREAD_ORDER
                .iter()
                .position(|c| *c == p.code)
                .map_or(f64::from(u16::MAX), |i| i as f64),
            _ => f64::INFINITY,
        }
    };
    let mut rest: Vec<Ipv4Addr> = candidates
        .iter()
        .copied()
        .filter(|ip| Some(*ip) != current)
        .collect();
    // A stable sort keeps the given order among equal keys.
    rest.sort_by(|a, b| key(*a).total_cmp(&key(*b)));
    let mut out: Vec<Ipv4Addr> = current.into_iter().collect();
    for ip in rest {
        if out.len() == MAX_CHECK_RELAYS {
            break;
        }
        // One per site; addresses at no known site count as their own.
        let s = site(ip).map(|p| p.code);
        if !out.contains(&ip) && (s.is_none() || out.iter().all(|o| site(*o).map(|p| p.code) != s))
        {
            out.push(ip);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// The probe thread (Windows: ICMP and the default gateway).
// ---------------------------------------------------------------------------

/// Handle to the probe thread.
pub struct Prober {
    pub rx: Receiver<Msg>,
    relay_tx: Sender<Ipv4Addr>,
    relay: Option<Ipv4Addr>,
}

impl Prober {
    /// Start probing. `continuous = false`: only learn the public address.
    pub fn start(continuous: bool) -> Self {
        let (tx, rx) = channel();
        let (relay_tx, relay_rx) = channel();
        std::thread::Builder::new()
            .name("ds3sm-baseline".into())
            .spawn(move || run(continuous, &tx, &relay_rx))
            .ok();
        Self {
            rx,
            relay_tx,
            relay: None,
        }
    }

    /// Tell the thread which Valve relay to probe (first call wins).
    pub fn set_relay(&mut self, ip: Ipv4Addr) {
        if self.relay.is_none() {
            self.relay = Some(ip);
            let _ = self.relay_tx.send(ip);
        }
    }

    pub fn relay(&self) -> Option<Ipv4Addr> {
        self.relay
    }
}

fn now_ns() -> i128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i128)
}

fn run(continuous: bool, tx: &Sender<Msg>, relay_rx: &Receiver<Ipv4Addr>) {
    let router = if continuous { gateway() } else { None };
    let icmp = router.and_then(|_| Icmp::open());
    let sock = UdpSocket::bind("0.0.0.0:0").ok();
    if let Some(s) = &sock {
        let _ = s.set_read_timeout(Some(TIMEOUT));
    }
    let mut relay: Option<Ipv4Addr> = None;
    let mut have_ip = false;
    let mut seq: u64 = 0;
    loop {
        let tick = Instant::now();
        if relay.is_none() {
            match relay_rx.try_recv() {
                Ok(r) => relay = Some(r),
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                // The run that started this thread has ended.
                Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
            }
        }
        if !keep_probing(continuous, have_ip, seq) {
            return;
        }
        // Relay: STUN (also gives the public address once).
        if let (Some(r), Some(s)) = (relay, &sock) {
            seq += 1;
            let mut txid = [0u8; 16];
            txid[..8].copy_from_slice(b"ds3smbl0");
            txid[8..].copy_from_slice(&seq.to_be_bytes());
            let sent_at = Instant::now();
            let t_ns = now_ns();
            let mut got = None;
            if s.send_to(&stun_request(&txid), (r, STUN_PORT)).is_ok() {
                let mut buf = [0u8; 256];
                // Each wait gets only the round's remaining time, so a late
                // answer to an earlier probe can't stretch the round.
                loop {
                    let left = TIMEOUT.saturating_sub(sent_at.elapsed());
                    if left.is_zero() || s.set_read_timeout(Some(left)).is_err() {
                        break;
                    }
                    match s.recv(&mut buf) {
                        Ok(n) => {
                            if let Some(m) = stun_mapped(&buf[..n], &txid) {
                                got = Some((sent_at.elapsed().as_secs_f64() * 1e3, *m.ip()));
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            }
            if let Some((_, ip)) = got
                && !have_ip
            {
                have_ip = true;
                if tx.send(Msg::PublicIp(ip)).is_err() {
                    return;
                }
            }
            if continuous
                && tx
                    .send(Msg::Probe {
                        target: Target::Relay,
                        t_ns,
                        rtt_ms: got.map(|g| g.0),
                    })
                    .is_err()
            {
                return;
            }
        }
        // Router: ICMP echo.
        if let (Some(gw), Some(ic)) = (router, &icmp) {
            let t_ns = now_ns();
            let rtt = ic.echo(gw, TIMEOUT);
            if tx
                .send(Msg::Probe {
                    target: Target::Router,
                    t_ns,
                    rtt_ms: rtt,
                })
                .is_err()
            {
                return;
            }
        }
        if let Some(rest) = PROBE_EVERY.checked_sub(tick.elapsed()) {
            std::thread::sleep(rest);
        }
    }
}

/// Requests sent for the public address alone (`--no-baseline`) before
/// giving up: a relay that doesn't answer a few in a row isn't asked all run.
const ADDRESS_TRIES: u64 = 5;

/// Whether the probe thread goes on after `sent` relay requests: always
/// when probing continuously, else until the address is known or
/// [`ADDRESS_TRIES`] requests went unanswered.
fn keep_probing(continuous: bool, have_ip: bool, sent: u64) -> bool {
    continuous || (!have_ip && sent < ADDRESS_TRIES)
}

/// The default gateway (router) for internet-bound traffic.
fn gateway() -> Option<Ipv4Addr> {
    use windows::Win32::NetworkManagement::IpHelper::{GetBestRoute, MIB_IPFORWARDROW};
    let mut row = MIB_IPFORWARDROW::default();
    // A public destination; addresses are in network byte order.
    let dest = u32::from_ne_bytes([1, 1, 1, 1]);
    // SAFETY: valid out-pointer to a correctly typed row.
    let r = unsafe { GetBestRoute(dest, None, &mut row) };
    if r != 0 {
        return None;
    }
    let hop = Ipv4Addr::from(row.dwForwardNextHop.to_ne_bytes());
    (!hop.is_unspecified()).then_some(hop)
}

/// An ICMP handle (`IcmpCreateFile`), closed on drop.
struct Icmp(windows::Win32::Foundation::HANDLE);

impl Icmp {
    fn open() -> Option<Self> {
        use windows::Win32::NetworkManagement::IpHelper::IcmpCreateFile;
        // SAFETY: no arguments; returns a handle or an error.
        unsafe { IcmpCreateFile() }.ok().map(Self)
    }

    /// One echo; round trip in ms (Windows reports whole ms, so a LAN
    /// router reads 0–1), or `None` when lost.
    fn echo(&self, ip: Ipv4Addr, timeout: Duration) -> Option<f64> {
        use windows::Win32::NetworkManagement::IpHelper::{ICMP_ECHO_REPLY, IcmpSendEcho};
        let data = [0x61u8; 8];
        let mut buf = vec![0u8; std::mem::size_of::<ICMP_ECHO_REPLY>() + data.len() + 8];
        let dest = u32::from_ne_bytes(ip.octets());
        let t0 = Instant::now();
        // SAFETY: valid handle; request and reply buffers sized as documented
        // (reply = ICMP_ECHO_REPLY + data + 8 bytes for an ICMP error).
        let n = unsafe {
            IcmpSendEcho(
                self.0,
                dest,
                data.as_ptr().cast(),
                data.len() as u16,
                None,
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
                timeout.as_millis() as u32,
            )
        };
        if n == 0 {
            return None;
        }
        // SAFETY: Windows wrote at least one reply at the buffer's start, and
        // the buffer is longer than one reply. A `Vec<u8>` promises only
        // 1-byte alignment, less than the reply's (it holds a pointer), so
        // it is copied out with an unaligned read rather than referenced.
        let reply = unsafe { std::ptr::read_unaligned(buf.as_ptr().cast::<ICMP_ECHO_REPLY>()) };
        // Status 0 = IP_SUCCESS. The reply's own RoundTripTime is whole ms;
        // the measured time is finer.
        (reply.Status == 0).then(|| t0.elapsed().as_secs_f64() * 1e3)
    }
}

impl Drop for Icmp {
    fn drop(&mut self) {
        use windows::Win32::NetworkManagement::IpHelper::IcmpCloseHandle;
        // SAFETY: the handle came from IcmpCreateFile and is closed once.
        unsafe {
            let _ = IcmpCloseHandle(self.0);
        }
    }
}

/// Longest the router echo may block the burst loop. A router slower than
/// this counts as lost (that slow is a local-network problem either way),
/// and `stop` is still seen within about 100 ms.
const ROUTER_WAIT: Duration = Duration::from_millis(100);
/// Longest a single wait for relay answers lasts before `stop` is checked.
const STOP_POLL: Duration = Duration::from_millis(50);
/// Transaction-ID prefix of burst probes (the 1/s baseline uses `ds3smbl0`),
/// followed by the target index, a zero byte and the sequence number.
const BURST_TAG: &[u8; 6] = b"ds3smb";

fn burst_txid(target: usize, seq: u32) -> [u8; 16] {
    let mut t = [0u8; 16];
    t[..6].copy_from_slice(BURST_TAG);
    t[6] = target as u8;
    t[8..].copy_from_slice(&u64::from(seq).to_be_bytes());
    t
}

/// The (target, seq) a STUN answer claims to answer, from its transaction
/// ID; the caller still checks the sender and the whole answer.
fn burst_ids(p: &[u8]) -> Option<(usize, u32)> {
    let t = p.get(4..20)?;
    if &t[..6] != BURST_TAG || t[7] != 0 || t[8..12] != [0; 4] {
        return None;
    }
    let seq = u32::from_be_bytes([t[12], t[13], t[14], t[15]]);
    Some((usize::from(t[6]), seq))
}

/// Run the thorough check: probe `targets` per `plan`, interleaved and
/// evenly spaced (see [`schedule`]), on the calling thread, and return one
/// result per target in the same order. Returns early, with what it has,
/// within about 100 ms of `stop` being set.
///
/// One thread, one UDP socket and the ICMP handle; no async runtime. Waiting
/// for the next send slot is done inside `recv_from` (with a timeout), so
/// relay answers are read as they arrive. The router echo is blocking but
/// short (`ROUTER_WAIT`); while it waits, a relay answer stays queued and
/// reads a little late, which only happens when the router is already slow.
/// Windows wakes a socket wait on its timer tick (often 15.6 ms), so a
/// probe can leave up to a tick after its slot; times stay tied to the start,
/// so the delay never adds up. A probe more than one period late (its
/// target's next probe already due, after a router stall) is skipped (not
/// sent, not counted), so a stall never turns into a run of catch-up probes
/// and a target never gets two probes back to back.
///
/// The monitor (`Command::ThoroughCheck`, `monitor/check.rs`) calls it on a
/// short-lived thread of its own (`ds3sm-check`), not on the `Prober`
/// thread, so the 1/s baseline and its table keep running; targets from
/// [`check_targets`] with the `Prober`'s relay as `current` and the Valve
/// relays Steam talks to on 3478 as candidates.
pub fn burst(targets: &[BurstTarget], plan: &BurstPlan, stop: &AtomicBool) -> Vec<BurstResult> {
    // The target index travels in one byte of the transaction ID; the check
    // never needs more than a router and three relays anyway.
    let targets = &targets[..targets.len().min(MAX_CHECK_RELAYS + 1)];
    let plan = plan.clamped();
    let slots = schedule(targets.len(), &plan);
    let timeout = Duration::from_millis(plan.timeout_ms);
    let max_late = Duration::from_nanos(1_000_000_000 / u64::from(plan.rate_hz));
    let has = |k: Target| targets.iter().any(|t| t.kind == k);
    let icmp = if has(Target::Router) {
        Icmp::open()
    } else {
        None
    };
    let sock = if has(Target::Relay) {
        UdpSocket::bind("0.0.0.0:0").ok()
    } else {
        None
    };
    let per_target = (plan.secs * u64::from(plan.rate_hz)) as usize;
    // Per target and sequence number: when it was sent, and its RTT.
    let mut sent_at: Vec<Vec<Option<Instant>>> = vec![vec![None; per_target]; targets.len()];
    let mut rtt: Vec<Vec<Option<f64>>> = vec![vec![None; per_target]; targets.len()];
    let mut last_send = None;
    let start = Instant::now();
    let mut next = 0;
    let mut buf = [0u8; 256];
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        let wait = if let Some(s) = slots.get(next) {
            let due = start + s.at;
            if now >= due {
                next += 1;
                if now - due <= max_late {
                    let t = targets[s.target];
                    let seq = s.seq as usize;
                    match t.kind {
                        Target::Router => {
                            if let Some(ic) = &icmp {
                                sent_at[s.target][seq] = Some(now);
                                rtt[s.target][seq] = ic.echo(t.ip, ROUTER_WAIT.min(timeout));
                            }
                        }
                        Target::Relay => {
                            let req = stun_request(&burst_txid(s.target, s.seq));
                            if let Some(so) = &sock
                                && so.send_to(&req, (t.ip, STUN_PORT)).is_ok()
                            {
                                sent_at[s.target][seq] = Some(now);
                                last_send = Some(now);
                            }
                        }
                    }
                }
                continue;
            }
            due - now
        } else {
            // All sent: wait for the last relay answers, then stop.
            match last_send {
                Some(l) if now < l + timeout => l + timeout - now,
                _ => break,
            }
        };
        let wait = wait.min(STOP_POLL).max(Duration::from_millis(1));
        let Some(so) = &sock else {
            std::thread::sleep(wait);
            continue;
        };
        let _ = so.set_read_timeout(Some(wait));
        // Timeouts, and the "connection reset" Windows reports on a UDP
        // socket after an ICMP unreachable, both just end this wait.
        let Ok((n, from)) = so.recv_from(&mut buf) else {
            continue;
        };
        let got = Instant::now();
        let Some((ti, seq)) = burst_ids(&buf[..n]) else {
            continue;
        };
        let (Some(t), Some(Some(sent))) = (
            targets.get(ti),
            sent_at.get(ti).and_then(|v| v.get(seq as usize)).copied(),
        ) else {
            continue;
        };
        // From the probed relay, a full binding success for this exact
        // probe (the mapped address in it is not kept), and in time.
        if t.kind == Target::Relay
            && from.ip() == std::net::IpAddr::V4(t.ip)
            && stun_mapped(&buf[..n], &burst_txid(ti, seq)).is_some()
            && got - sent <= timeout
        {
            rtt[ti][seq as usize].get_or_insert((got - sent).as_secs_f64() * 1e3);
        }
    }
    // Probes still inside their timeout when stopped early had no fair
    // chance to answer: left out rather than counted as lost.
    let end = Instant::now();
    targets
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let samples: Vec<Option<f64>> = sent_at[i]
                .iter()
                .zip(&rtt[i])
                .filter_map(|(s, r)| {
                    let s = (*s)?;
                    (r.is_some() || end - s >= timeout || t.kind == Target::Router).then_some(*r)
                })
                .collect();
            BurstResult::from_samples(*t, &samples)
        })
        .collect()
}

/// The thorough check's targets: the router (the default gateway, when
/// there is one), then up to three relays from [`pick_relays`]. Looks up
/// the route, so the monitor calls it on the check thread.
pub fn check_targets(
    current: Option<Ipv4Addr>,
    candidates: &[Ipv4Addr],
    home: Option<crate::geo::LatLon>,
) -> Vec<BurstTarget> {
    let router = gateway().map(|ip| BurstTarget {
        kind: Target::Router,
        ip,
    });
    let relays = pick_relays(current, candidates, home)
        .into_iter()
        .map(|ip| BurstTarget {
            kind: Target::Relay,
            ip,
        });
    router.into_iter().chain(relays).collect()
}

/// `ds3sm-cli check`: the thorough check from the command line, without the
/// game and without Steam. Tests the router and the given Valve relays
/// (`relays`, at most three, one per site; see [`pick_relays`]), prints one
/// line per target and the conclusion. Ctrl+C stops it early.
pub fn run_check(secs: u64, relays: &[Ipv4Addr]) -> anyhow::Result<()> {
    if let Some(ip) = relays
        .iter()
        .find(|ip| !crate::valve::is_relay_address(**ip))
    {
        // Only Valve's relays: the check must never point traffic at
        // someone else's machine.
        anyhow::bail!("{ip} is not a Valve relay address");
    }
    let home = crate::config::load().home;
    let targets = check_targets(None, relays, home);
    if !targets.iter().any(|t| t.kind == Target::Router) {
        println!("router: not found (no default route)");
    }
    if relays.is_empty() {
        println!(
            "no Valve relay given: testing the router only (the monitor tests the relays Steam is using)"
        );
    }
    let plan = BurstPlan {
        secs,
        ..BurstPlan::default()
    };
    let names: Vec<String> = targets.iter().map(BurstTarget::label).collect();
    println!(
        "testing {} for {} s ({} probes a second each)...",
        names.join(", "),
        plan.clamped().secs,
        plan.rate_hz
    );
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    {
        let stop = stop.clone();
        // Best effort: without the handler Ctrl+C simply ends the program.
        let _ = ctrlc::set_handler(move || stop.store(true, Ordering::SeqCst));
    }
    let results = burst(&targets, &plan, &stop);
    for r in &results {
        println!("{}", r.line());
    }
    println!("conclusion: {}", conclude(&results).text());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Without the continuous baseline, the address is asked for until the
    /// first answer, a few times at most; the baseline itself never stops.
    #[test]
    fn the_address_alone_is_asked_for_a_few_times_at_most() {
        assert!(keep_probing(false, false, 0));
        assert!(keep_probing(false, false, ADDRESS_TRIES - 1));
        assert!(!keep_probing(false, false, ADDRESS_TRIES));
        assert!(!keep_probing(false, true, 1));
        assert!(keep_probing(true, true, 1_000));
        assert!(keep_probing(true, false, 1_000));
    }

    #[test]
    fn the_newest_probes_come_oldest_first_with_empty_places_in_front() {
        let mut r = Recent::default();
        assert_eq!(r.newest::<3>(), [None; 3]);
        r.push(1, Some(4.0));
        r.push(2, None);
        assert_eq!(
            r.newest::<3>(),
            [None, Some((1, Some(4.0))), Some((2, None))]
        );
        r.push(3, Some(5.0));
        r.push(4, Some(6.0));
        assert_eq!(
            r.newest::<3>(),
            [Some((2, None)), Some((3, Some(5.0))), Some((4, Some(6.0)))]
        );
    }

    /// The answer layout Valve's relays send (as in the captures, with a
    /// documentation address): MAPPED, SOURCE and CHANGED addresses.
    fn answer(txid: &[u8; 16]) -> Vec<u8> {
        let mut p = vec![0x01, 0x01, 0x00, 0x24];
        p.extend_from_slice(txid);
        for (at, ip) in [
            (0x0001u16, [203, 0, 113, 7]),
            (0x0004, [155, 133, 1, 1]),
            (0x0005, [155, 133, 1, 2]),
        ] {
            p.extend_from_slice(&at.to_be_bytes());
            p.extend_from_slice(&[0, 8, 0, 1, 0xFA, 0x6E]);
            p.extend_from_slice(&ip);
        }
        p
    }

    #[test]
    fn reads_the_mapped_address_for_our_request_only() {
        let txid = *b"ds3smbl000000001";
        let req = stun_request(&txid);
        assert_eq!(&req[..4], &[0, 1, 0, 0]);
        let a = answer(&txid);
        assert_eq!(
            stun_mapped(&a, &txid),
            Some(SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 7), 0xFA6E))
        );
        assert_eq!(stun_mapped(&a, b"someone-elses-id"), None);
        assert_eq!(stun_mapped(&a[..10], &txid), None);
    }

    #[test]
    fn xor_mapped_is_decoded() {
        let txid = *b"ds3smbl000000002";
        let mut p = vec![0x01, 0x01, 0x00, 0x0C];
        p.extend_from_slice(&txid);
        let ip = u32::from(Ipv4Addr::new(203, 0, 113, 9)) ^ MAGIC;
        p.extend_from_slice(&[0x00, 0x20, 0, 8, 0, 1]);
        p.extend_from_slice(&(1234u16 ^ 0x2112).to_be_bytes());
        p.extend_from_slice(&ip.to_be_bytes());
        assert_eq!(
            stun_mapped(&p, &txid),
            Some(SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 9), 1234))
        );
    }

    #[test]
    fn verdicts() {
        assert_eq!(verdict(Some(true), Some(true)), Verdict::LocalNetwork);
        assert_eq!(verdict(Some(false), Some(true)), Verdict::Internet);
        assert_eq!(verdict(Some(false), Some(false)), Verdict::NotYou);
        assert_eq!(verdict(None, None), Verdict::ProbablyYou);
        // A healthy router alone says nothing about the internet side.
        assert_eq!(verdict(Some(false), None), Verdict::ProbablyYou);
    }

    #[test]
    fn recent_flags_loss_and_spikes_near_a_time() {
        let mut r = Recent::default();
        let s = 1_000_000_000;
        for i in 0..10 {
            r.push(i * s, Some(20.0));
        }
        assert!(!r.bad_near(5 * s, 2 * s));
        r.push(10 * s, None);
        assert!(r.bad_near(10 * s, s));
        r.push(11 * s, Some(90.0));
        assert!(r.bad_near(11 * s, 0));
        assert_eq!(r.summary().map(|x| (x.1, x.2)), Some((1, 12)));
    }

    // --- thorough check (no test sends a packet) ---

    // Valve relay addresses in three sites' /24s and a documentation
    // address as a stand-in router.
    const SEA: Ipv4Addr = Ipv4Addr::new(205, 196, 6, 10);
    const AMS: Ipv4Addr = Ipv4Addr::new(155, 133, 248, 10);
    const ATL: Ipv4Addr = Ipv4Addr::new(162, 254, 199, 10);
    const GW: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);

    fn router() -> BurstTarget {
        BurstTarget {
            kind: Target::Router,
            ip: GW,
        }
    }
    fn relay(ip: Ipv4Addr) -> BurstTarget {
        BurstTarget {
            kind: Target::Relay,
            ip,
        }
    }
    /// `n` probes at `ms`, with the given indices lost.
    fn res(t: BurstTarget, n: usize, ms: f64, lost: &[usize]) -> BurstResult {
        let s: Vec<Option<f64>> = (0..n).map(|i| (!lost.contains(&i)).then_some(ms)).collect();
        BurstResult::from_samples(t, &s)
    }

    #[test]
    fn schedule_interleaves_targets_evenly() {
        let plan = BurstPlan::default();
        let s = schedule(4, &plan);
        assert_eq!(s.len(), 4 * 20 * 10);
        // Round robin, each target's sequence counting up.
        assert_eq!(
            s[..5].iter().map(|x| (x.target, x.seq)).collect::<Vec<_>>(),
            [(0, 0), (1, 0), (2, 0), (3, 0), (0, 1)]
        );
        // Equal 12.5 ms gaps (to the nanosecond's rounding), never back to back.
        for w in s.windows(2) {
            let g = (w[1].at - w[0].at).as_secs_f64() * 1e3;
            assert!((g - 12.5).abs() < 1e-3, "{g}");
            assert_ne!(w[0].target, w[1].target);
        }
        // Each target every 50 ms; the last probe just before 10 s.
        assert_eq!(s[4].at - s[0].at, Duration::from_millis(50));
        assert!(s.last().unwrap().at < Duration::from_secs(10));
        assert!(schedule(0, &plan).is_empty());
    }

    #[test]
    fn plan_is_clamped_to_a_safe_range() {
        let wild = BurstPlan {
            secs: 10_000,
            rate_hz: 100_000,
            timeout_ms: 0,
        };
        assert_eq!(
            wild.clamped(),
            BurstPlan {
                secs: 60,
                rate_hz: 50,
                timeout_ms: 50
            }
        );
        assert_eq!(schedule(1, &wild).len(), 60 * 50);
    }

    #[test]
    fn burst_ids_round_trip_and_reject_others() {
        let t = burst_txid(3, 4711);
        let mut p = stun_request(&t).to_vec();
        assert_eq!(burst_ids(&p), Some((3, 4711)));
        // The 1/s baseline's IDs and short packets are not burst answers.
        p[4..12].copy_from_slice(b"ds3smbl0");
        assert_eq!(burst_ids(&p), None);
        assert_eq!(burst_ids(&p[..12]), None);
        // A matching ID still needs a real binding success.
        assert!(stun_mapped(&stun_request(&t), &t).is_none());
        assert!(stun_mapped(&answer(&t), &t).is_some());
    }

    #[test]
    fn result_statistics_and_loss_runs() {
        let s = [
            Some(10.0),
            None,
            Some(14.0),
            None,
            None,
            None,
            Some(12.0),
            Some(20.0),
        ];
        let r = BurstResult::from_samples(relay(SEA), &s);
        assert_eq!((r.sent, r.lost, r.longest_loss_run), (8, 4, 3));
        assert_eq!(r.loss_pct(), 50.0);
        let st = r.rtt.unwrap();
        assert_eq!((st.min, st.median, st.max), (10.0, 13.0, 20.0));
        // Jitter over consecutive answered RTTs: |14-10|, |12-14|, |20-12|.
        assert!((st.ipdv - 14.0 / 3.0).abs() < 1e-9);
        assert_eq!(longest_loss_run(&[]), 0);
        assert_eq!(longest_loss_run(&[None, None]), 2);
        let none = BurstResult::from_samples(router(), &[None, None]);
        assert!(none.rtt.is_none());
        assert!(none.line().contains("no answers"));
        assert!(
            BurstResult::from_samples(router(), &[])
                .line()
                .ends_with("not tested")
        );
        // The printed line names the site, never the address.
        assert!(r.line().starts_with("relay sea"));
        assert!(!r.line().contains("205."));
    }

    #[test]
    fn conclusions_follow_the_thresholds() {
        let clean = |t| res(t, 200, 15.0, &[]);
        let r = res(router(), 200, 1.0, &[]);
        // All clean.
        assert_eq!(
            conclude(&[r.clone(), clean(relay(SEA)), clean(relay(AMS))]),
            CheckVerdict::NotYou
        );
        // Router: 4/200 lost = 2% is bad; 3 lost apart is not.
        let lossy = res(router(), 200, 1.0, &[1, 50, 100, 150]);
        assert_eq!(
            conclude(&[lossy, clean(relay(SEA))]),
            CheckVerdict::LocalNetwork
        );
        let light = res(router(), 200, 1.0, &[1, 50, 100]);
        assert_eq!(conclude(&[light, clean(relay(SEA))]), CheckVerdict::NotYou);
        // Router: 3 in a row is a hole, even at 1.5% loss.
        let hole = res(router(), 200, 1.0, &[7, 8, 9]);
        assert_eq!(conclude(&[hole]), CheckVerdict::LocalNetwork);
        // Router: slow p95 (Wi-Fi retries).
        let mut slow = vec![Some(1.0); 180];
        slow.extend([Some(40.0); 20]);
        let slow = BurstResult::from_samples(router(), &slow);
        assert!(slow.rtt.unwrap().p95 > ROUTER_P95_BAD_MS);
        assert_eq!(conclude(&[slow]), CheckVerdict::LocalNetwork);
        // Relay spikes: p95 40 ms over the median is bad, a far relay with a
        // steady 180 ms is not.
        let mut spiky = vec![Some(20.0); 180];
        spiky.extend([Some(60.0); 20]);
        let spiky = BurstResult::from_samples(relay(AMS), &spiky);
        let far = res(relay(ATL), 200, 180.0, &[]);
        assert_eq!(
            conclude(&[r.clone(), clean(relay(SEA)), spiky.clone(), far.clone()]),
            CheckVerdict::Route(vec!["relay ams".into()])
        );
        // Every relay bad with a clean router: internet.
        let dead = |t| res(t, 200, 15.0, &(0..200).collect::<Vec<_>>());
        assert_eq!(
            conclude(&[r.clone(), dead(relay(SEA)), spiky]),
            CheckVerdict::Internet { relays: 2 }
        );
        assert_eq!(
            conclude(&[r.clone(), dead(relay(SEA))]),
            CheckVerdict::Internet { relays: 1 }
        );
        // Router only, nothing, or cancelled too early to judge.
        assert_eq!(conclude(std::slice::from_ref(&r)), CheckVerdict::RouterOnly);
        assert_eq!(conclude(&[]), CheckVerdict::NoData);
        let early = res(router(), (MIN_SENT - 1) as usize, 1.0, &[0, 1, 2]);
        assert_eq!(conclude(&[early]), CheckVerdict::NoData);
        // No router found, relays clean: still not you.
        assert_eq!(conclude(&[far]), CheckVerdict::NotYou);
        assert!(
            CheckVerdict::Route(vec!["relay ams".into()])
                .text()
                .contains("relay ams")
        );
    }

    #[test]
    fn relays_are_picked_one_per_site_nearest_first() {
        use crate::geo::LatLon;
        let sea2 = Ipv4Addr::new(205, 196, 6, 20);
        let all = [AMS, sea2, ATL, SEA];
        // The current relay's site first, then the other two (sea2 is the
        // same site and skipped).
        assert_eq!(pick_relays(Some(SEA), &all, None), [SEA, ATL, AMS]);
        // Home in Paris: the nearest site first.
        let paris = LatLon {
            lat: 48.86,
            lon: 2.35,
        };
        assert_eq!(pick_relays(None, &all, Some(paris)), [AMS, ATL, sea2]);
        // Neither: the given order where no site is in the spread list.
        assert_eq!(pick_relays(None, &all, None), [AMS, sea2, ATL]);
        // Never more than three, never a duplicate.
        assert_eq!(pick_relays(None, &[SEA, SEA], None), [SEA]);
        assert!(pick_relays(None, &[], Some(paris)).is_empty());
    }
}
