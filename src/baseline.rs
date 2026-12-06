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
//! one. With `--no-baseline` only that one request is sent.
//!
//! Cost: two tiny packets a second on a mostly sleeping thread. The monitor
//! logs one summary row per target every 10 s (`baseline` table), not each
//! probe. [`verdict`] turns "two players stalled at once" plus the baseline
//! into a likely cause.

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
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
            relay = relay_rx.try_recv().ok();
        }
        if !continuous && have_ip {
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
                while sent_at.elapsed() < TIMEOUT {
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
        // SAFETY: Windows wrote at least one reply at the buffer's start.
        let reply = unsafe { &*(buf.as_ptr() as *const ICMP_ECHO_REPLY) };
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
