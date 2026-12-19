//! Detecting relayed sessions and finding the Valve relay endpoints that
//! carry them.
//!
//! # The problem
//!
//! When Steam relays a session, the game's packets go through a Valve relay
//! server instead of straight to the other player. Steam reports this in two
//! different ways (both seen on the same PCs, experiments E1 and E2):
//!
//! | mode | Steam's relay flag | Steam's remote address | where the packets go |
//! |------|--------------------|------------------------|----------------------|
//! | E1   | **yes**            | an address that carries no packets | one relay endpoint, never named |
//! | E2   | **no**             | a relay endpoint       | that endpoint carries this PC's sends and the STUN replies; the player's traffic arrives **wrapped from another relay endpoint**, on the same relay host or a different one |
//!
//! The E2 layout fits two relay allocations, one per player: this PC
//! sends unwrapped to the other player's allocation (which Steam then
//! reports as an ordinary address), and their traffic comes back through
//! this PC's own allocation, wrapped. The two can sit on different relay
//! hosts (seen in the relay tests: `:4379` on one relay host, `:4380` on
//! another), and
//! for distant players presumably at different relay sites.
//!
//! So Steam's flag alone isn't reliable, and in both modes some or all of
//! the traffic sits on endpoints Steam never names.
//!
//! # Four detectors
//!
//! Each is evaluated for every peer on every poll and logged (event
//! `relay_evidence`), so their agreement can be measured:
//!
//! - **F**, Steam's flag: `using_relay`.
//! - **P**, traffic asymmetry (no lists involved): Steam's remote carries this
//!   PC's game-rate sends but almost nothing back (only the ~2/s STUN replies),
//!   while a relay address receives game-rate inbound traffic. A direct
//!   peer sends its ~20/s back on the same endpoint. Never fires for a
//!   remote on a private or other local address (relays are public, and a
//!   LAN peer can answer from a sibling port). While another live peer is
//!   relayed (their streams share the nearby relay endpoint), only the exact
//!   case fires ([`own_stream_pattern`]): the player's own forwarded stream,
//!   counted per player, runs at game rate. Then the remote is not a relay (a
//!   one-sided session).
//! - **A**, ASN database: the optional DB-IP ASN file says the remote IP
//!   belongs to Valve's network (AS32590).
//! - **L**, built-in list: the remote IP is in Valve's announced address
//!   space or at a listed Steam relay site, including partner-hosted ones
//!   (`valve.rs`).
//!
//! `--relay-detect` chooses which of them decide; a peer is treated as
//! relayed if any deciding detector fires.
//!
//! # Attribution
//!
//! While **exactly one** live peer is relayed, every steam.exe endpoint
//! that no other peer claims and that looks like part of the session counts
//! for it ([`relay_set`]): a relay address (lists or ASN) at game rate, on
//! any host or site, that doesn't carry its own 56/68-byte checks.
//! With several relayed peers this rate-based step attributes nothing; the
//! monitor instead ties relay endpoints to each session exactly from the
//! packet capture's relay headers and connectivity-check credentials
//! (`pktcap.rs`, `PeerView::session_relays` in `monitor.rs`). In E1 mode, where
//! Steam's remote carries no packets, [`pick`] also finds the busiest
//! game-like endpoint on a relay address.
//!
//! The "relay host" shown and placed (`relay_ip` in the monitor) is the one
//! carrying the RTT: Steam's remote in E2 mode, the picked endpoint in E1.
//! When only the exact P case says the remote is not a relay, it is the
//! session's relay tied by the packets (`session_relays`), or none.
//! While exactly one peer is relayed, an endpoint the packets tie to another
//! player's session, live or just ended, never counts for it.
//!
//! Inferred attributions are shown as `yes*`, so they're never presented as
//! Steam's word.

use std::collections::HashSet;
use std::fmt;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::str::FromStr;

/// Minimum combined (in + out) packets/second for an endpoint to look like a
/// game session. DS3 co-op runs at roughly 55 packets/s; Steam's background
/// chatter with its servers is far below this.
pub const MIN_RELAY_PPS: f64 = 5.0;

/// Detector P: Steam's remote must carry at least this many sends/second
/// (game rate; E2 relay tests: ~33/s)...
pub const ASYM_MIN_OUT_PPS: f64 = 10.0;
/// ...but receive at most this many/second: only the STUN replies (~2/s),
/// with margin. A direct peer sends ~20/s back.
pub const ASYM_MAX_IN_PPS: f64 = 5.0;
/// Detector P and attribution: an endpoint receiving at least this many
/// packets/second carries inbound game traffic (E2 relay tests: ~18–21/s).
pub const GAME_IN_PPS: f64 = 8.0;

/// Relay header added to each packet the relay delivers on a wrapped port
/// (E2: Steam's relay framing around the original packet).
pub const WRAP_IN_BYTES: u64 = 44;
/// Relay header added to each packet sent on a wrapped port (E2: a send
/// request with cookie, username, destination and data attributes).
pub const WRAP_OUT_BYTES: u64 = 64;

// ---------------------------------------------------------------------------
// Detectors and evidence
// ---------------------------------------------------------------------------

/// Which detectors decide whether a peer counts as relayed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Detectors {
    pub flag: bool,
    pub pattern: bool,
    pub asn: bool,
    pub list: bool,
}

impl Detectors {
    /// Every detector decides (the default set); only the tests name it.
    #[cfg(test)]
    pub const ALL: Detectors = Detectors {
        flag: true,
        pattern: true,
        asn: true,
        list: true,
    };
}

/// Parses `"F,P,A,L"` (any subset, any order, case-insensitive; the full
/// names `flag`, `pattern`, `asn`, `list` work too). Implementing the
/// standard `FromStr` trait is what lets clap parse it from the command line.
impl FromStr for Detectors {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut d = Detectors {
            flag: false,
            pattern: false,
            asn: false,
            list: false,
        };
        for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            match part.to_ascii_lowercase().as_str() {
                "f" | "flag" => d.flag = true,
                "p" | "pattern" => d.pattern = true,
                "a" | "asn" => d.asn = true,
                "l" | "list" => d.list = true,
                other => return Err(format!("unknown relay detector '{other}' (use F, P, A, L)")),
            }
        }
        Ok(d)
    }
}

impl fmt::Display for Detectors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut v = Vec::new();
        for (on, c) in [
            (self.flag, "F"),
            (self.pattern, "P"),
            (self.asn, "A"),
            (self.list, "L"),
        ] {
            if on {
                v.push(c);
            }
        }
        write!(f, "{}", v.join(","))
    }
}

/// What each detector says about one peer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Evidence {
    pub flag: bool,
    pub pattern: bool,
    /// `None` when no ASN database is loaded.
    pub asn: Option<bool>,
    pub list: bool,
}

impl Evidence {
    /// Evidence that Steam's **reported remote is itself a relay** (P, A or
    /// L), as opposed to the flag, which says nothing about the address.
    pub fn remote_is_relay(&self, d: &Detectors) -> bool {
        (d.pattern && self.pattern) || (d.asn && self.asn == Some(true)) || (d.list && self.list)
    }

    /// Whether the peer counts as relayed under the deciding detectors.
    pub fn relayed(&self, d: &Detectors) -> bool {
        (d.flag && self.flag) || self.remote_is_relay(d)
    }

    /// The detectors that fired, e.g. `"PAL"`, or `"-"` for none.
    pub fn letters(&self) -> String {
        let s: String = [
            (self.flag, 'F'),
            (self.pattern, 'P'),
            (self.asn == Some(true), 'A'),
            (self.list, 'L'),
        ]
        .iter()
        .filter(|(on, _)| *on)
        .map(|(_, c)| *c)
        .collect();
        if s.is_empty() { "-".into() } else { s }
    }

    /// Log form, e.g. `"F=0 P=1 A=? L=1"` (`?` = no ASN database).
    pub fn log_detail(&self) -> String {
        let b = |x: bool| if x { '1' } else { '0' };
        let a = match self.asn {
            Some(x) => b(x),
            None => '?',
        };
        format!(
            "F={} P={} A={} L={}",
            b(self.flag),
            b(self.pattern),
            a,
            b(self.list)
        )
    }
}

// ---------------------------------------------------------------------------
// Endpoint rules
// ---------------------------------------------------------------------------

/// One steam.exe endpoint that might be (part of) a relay.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Candidate {
    pub ep: SocketAddrV4,
    /// Packets/second, both directions combined.
    pub pps: f64,
    /// Packets/second received from / sent to it.
    pub pps_in: f64,
    pub pps_out: f64,
    /// Has carried both a request-sized send and a reply-sized receive.
    pub stun_like: bool,
    /// Its IP is a relay address (built-in list or ASN database).
    pub relay_addr: bool,
}

impl Candidate {
    /// A candidate from per-direction rates.
    pub fn new(
        ep: SocketAddrV4,
        pps_in: f64,
        pps_out: f64,
        stun_like: bool,
        relay_addr: bool,
    ) -> Self {
        Self {
            ep,
            pps: pps_in + pps_out,
            pps_in,
            pps_out,
            stun_like,
            relay_addr,
        }
    }

    /// Game-rate traffic with the 56/68-byte checks: what a relay endpoint
    /// carrying a session looks like.
    pub fn looks_like_game(&self) -> bool {
        self.stun_like && self.pps >= MIN_RELAY_PPS
    }
}

/// E1-mode rule: the busiest game-like steam.exe endpoint on a relay address,
/// only when exactly one peer needs it. Relay traffic always comes from a
/// relay address (online run 1: without this rule, another player's direct
/// endpoint not yet reported by Steam was picked). `flag_only_peers` counts
/// live peers Steam flags as relayed whose reported remote isn't a relay;
/// `claimed` holds endpoints Steam reports for peers and the relay
/// endpoints the packets tie to another player's session.
pub fn pick(
    flag_only_peers: usize,
    candidates: &[Candidate],
    claimed: &HashSet<SocketAddrV4>,
) -> Option<SocketAddrV4> {
    if flag_only_peers != 1 {
        return None;
    }
    candidates
        .iter()
        .filter(|c| c.relay_addr && c.looks_like_game() && !claimed.contains(&c.ep))
        .max_by(|a, b| a.pps.total_cmp(&b.pps))
        .map(|c| c.ep)
}

/// Whether an address can only be reached on a local network: private
/// (RFC 1918), shared carrier-grade NAT space (RFC 6598, `100.64.0.0/10`),
/// link-local, loopback, unspecified, broadcast, or a virtual-LAN range
/// (25/8 Hamachi, 26/8 Radmin; see [`crate::geo::is_virtual_lan`]). Valve's
/// relays are always on public addresses, so such a remote is never a relay.
/// The same rule as [`crate::geo::is_non_public`], so detector P and the
/// location lookup agree on what is local.
pub fn is_local_address(ip: Ipv4Addr) -> bool {
    crate::geo::is_non_public(ip.into())
}

/// Detector P: Steam's remote carries this PC's game-rate sends but almost nothing
/// back, while a relay address receives game-rate inbound traffic.
/// `claimed` holds endpoints Steam reports for, or ds3sm attributed to,
/// *other* peers, which never count as that other endpoint.
///
/// The exact case ([`own_stream_pattern`], `own_stream` and its hold
/// `held`) is tried first.
/// Otherwise P stays silent while another live peer is relayed
/// (`others_relayed`): every relayed peer's inbound stream then arrives on
/// the same nearby relay endpoint, so it can't be evidence for this one.
/// Online run 1: a direct peer whose inbound rate dipped for a second fired
/// P from another relayed peer's stream. The other detectors still decide in
/// that case.
///
/// A remote on a local address never fires P. On a LAN, after Steam returns
/// from its TCP fallback (E3), the peer can answer from a sibling socket:
/// this PC's sends go to `:49908` while its ~15/s arrive from `:49909` on the same
/// host. That's the same asymmetry as a relay, but no relay is involved.
pub fn pattern(
    remote: SocketAddrV4,
    candidates: &[Candidate],
    claimed: &HashSet<SocketAddrV4>,
    others_relayed: bool,
    own_stream: Option<f64>,
    held: bool,
) -> bool {
    if own_stream_pattern(remote, candidates, own_stream, held) {
        return true;
    }
    if others_relayed || is_local_address(*remote.ip()) {
        return false;
    }
    let Some(r) = candidates.iter().find(|c| c.ep == remote) else {
        return false;
    };
    r.pps_out >= ASYM_MIN_OUT_PPS
        && r.pps_in <= ASYM_MAX_IN_PPS
        && candidates.iter().any(|c| {
            c.ep != remote
                && c.relay_addr
                && c.ep.port() != STUN_SERVER_PORT
                && c.pps_in >= GAME_IN_PPS
                && !claimed.contains(&c.ep)
        })
}

/// Detector P's exact case: Steam's remote has the same asymmetry as for
/// [`pattern`] while the player's own forwarded stream, counted per player,
/// arrives at game rate (`own_stream`, packets/s; the caller passes it only
/// when it is fresh and the player's alone). No other peer's stream can
/// count, so neither `others_relayed` nor a claimed endpoint applies. Seen
/// online: a one-sided session flipped between relayed and direct each time
/// another relayed player joined or left, while its traffic was steady.
///
/// This PC's sending rate ([`ASYM_MIN_OUT_PPS`]) gates the entry only:
/// once the case has fired for the session on this remote, the caller
/// passes `held`, and it holds while the remote is unchanged (the caller's
/// part), the player's stream stays at game rate and the remote's
/// inbound stays at most [`ASYM_MAX_IN_PPS`]. Any of them failing releases
/// it at once. Seen online: while a one-sided session ramped up, this PC's
/// rate to the remote hovered around the threshold (6.8, 10.2, 9.2, 7.2,
/// 14.4/s) and P flipped six times in 16 s, though the player's stream
/// ran at 15–25/s throughout.
pub fn own_stream_pattern(
    remote: SocketAddrV4,
    candidates: &[Candidate],
    own_stream: Option<f64>,
    held: bool,
) -> bool {
    if !own_stream.is_some_and(|pps| pps >= GAME_IN_PPS) || is_local_address(*remote.ip()) {
        return false;
    }
    candidates
        .iter()
        .find(|c| c.ep == remote)
        .is_some_and(|r| r.pps_in <= ASYM_MAX_IN_PPS && (held || r.pps_out >= ASYM_MIN_OUT_PPS))
}

/// The standard STUN server port (RFC 3489/8489). The relay hosts also run a
/// STUN server there, which Steam queries for its own NAT discovery even on
/// direct sessions (seen in the relay-detection test 1: a 20-byte request
/// and 56-byte reply now and then). That's not the session's traffic.
pub const STUN_SERVER_PORT: u16 = 3478;

/// The endpoints that count for the one relayed peer, besides Steam's own
/// reported remote (`exclude`). Call it only when exactly one live peer is
/// relayed. An endpoint qualifies if no other peer claims it, it isn't the
/// STUN server port, it's a relay address (lists or ASN), and it runs at
/// game rate. An unlisted endpoint receiving game-rate traffic no longer
/// counts: online, those were other players' direct endpoints and unrelated
/// steam.exe streams (run 1), and the partner-hosted relay sites are in the
/// built-in list. An endpoint carrying its own 56/68-byte checks doesn't
/// count either: a session has one check endpoint (Steam's remote, or
/// `e1_pick`), so another one is a different relayed peer's, seen while
/// that peer joins or leaves (run 1: its RTT samples landed on this peer).
/// Endpoints already attributed (`previous`) stay while they carry any
/// traffic, so a short dip below game rate doesn't flap the attribution.
/// `e1_pick` (E1 mode) is included unless claimed. Sorted, so comparing with
/// the previous attribution is a plain `==`.
pub fn relay_set(
    candidates: &[Candidate],
    exclude: Option<SocketAddrV4>,
    claimed: &HashSet<SocketAddrV4>,
    previous: &[SocketAddrV4],
    e1_pick: Option<SocketAddrV4>,
) -> Vec<SocketAddrV4> {
    let mut v: Vec<SocketAddrV4> = candidates
        .iter()
        .filter(|c| {
            Some(c.ep) != exclude
                && c.ep.port() != STUN_SERVER_PORT
                && !claimed.contains(&c.ep)
                && c.relay_addr
                && !c.stun_like
                && (c.pps >= MIN_RELAY_PPS || (previous.contains(&c.ep) && c.pps > 0.0))
        })
        .map(|c| c.ep)
        .chain(e1_pick.filter(|e| Some(*e) != exclude && !claimed.contains(e)))
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// What a relay endpoint carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// Carries the 56/68-byte connectivity checks (and so the RTT samples).
    Stun,
    /// Carries relay-wrapped traffic (E2: the other player's packets).
    Wrapped,
}

impl Role {
    pub fn of(stun_like: bool) -> Self {
        if stun_like { Role::Stun } else { Role::Wrapped }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Role::Stun => "relay_stun",
            Role::Wrapped => "relay_wrapped",
        }
    }
}

/// Estimated game payload bytes (in, out) on a wrapped endpoint: raw bytes
/// minus the relay header per packet. `None` for a `Stun` endpoint, whose
/// packets aren't wrapped. The header sizes were measured in E2 mode only.
pub fn payload_estimate(
    role: Role,
    bytes_in: u64,
    pkts_in: u64,
    bytes_out: u64,
    pkts_out: u64,
) -> Option<(u64, u64)> {
    match role {
        Role::Stun => None,
        Role::Wrapped => Some((
            bytes_in.saturating_sub(WRAP_IN_BYTES * pkts_in),
            bytes_out.saturating_sub(WRAP_OUT_BYTES * pkts_out),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn ep(last: u8, port: u16) -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, last), port)
    }

    fn c(last: u8, pps: f64, stun_like: bool) -> Candidate {
        Candidate::new(ep(last, 4380), pps / 2.0, pps / 2.0, stun_like, true)
    }

    /// A candidate with per-direction rates.
    fn cd(e: SocketAddrV4, pin: f64, pout: f64, stun_like: bool, relay_addr: bool) -> Candidate {
        Candidate::new(e, pin, pout, stun_like, relay_addr)
    }

    #[test]
    fn one_relayed_peer_gets_the_busiest_game_like_endpoint() {
        let cands = [c(1, 3.0, true), c(2, 60.0, true), c(3, 90.0, false)];
        assert_eq!(pick(1, &cands, &HashSet::new()), Some(ep(2, 4380)));
    }

    #[test]
    fn no_attribution_unless_exactly_one_relayed_peer() {
        let cands = [c(2, 60.0, true)];
        assert_eq!(pick(0, &cands, &HashSet::new()), None);
        assert_eq!(pick(2, &cands, &HashSet::new()), None);
    }

    #[test]
    fn direct_peer_endpoints_are_never_picked() {
        let cands = [c(2, 60.0, true), c(4, 40.0, true)];
        let claimed: HashSet<_> = [ep(2, 4380)].into();
        assert_eq!(pick(1, &cands, &claimed), Some(ep(4, 4380)));
    }

    #[test]
    fn only_relay_addresses_are_picked() {
        // Online run 1: another player's direct endpoint (not a relay
        // address, not yet reported by Steam) must not be picked.
        let direct = cd(ep(9, 36696), 18.0, 17.0, true, false);
        assert_eq!(pick(1, &[direct], &HashSet::new()), None);
        let relay = cd(ep(148, 4380), 32.0, 50.0, true, true);
        assert_eq!(
            pick(1, &[direct, relay], &HashSet::new()),
            Some(ep(148, 4380))
        );
    }

    #[test]
    fn background_traffic_is_not_a_relay() {
        // Too slow, or never carried request/reply-sized packets.
        let cands = [c(1, 2.0, true), c(2, 80.0, false)];
        assert_eq!(pick(1, &cands, &HashSet::new()), None);
    }

    #[test]
    fn detectors_parse_letters_and_names() {
        let d: Detectors = "f, Pattern ,L".parse().unwrap();
        assert_eq!(
            d,
            Detectors {
                flag: true,
                pattern: true,
                asn: false,
                list: true
            }
        );
        assert_eq!(d.to_string(), "F,P,L");
        assert_eq!("F,P,A,L".parse::<Detectors>().unwrap(), Detectors::ALL);
        assert!("F,X".parse::<Detectors>().is_err());
    }

    #[test]
    fn evidence_decides_only_with_enabled_detectors() {
        let e2 = Evidence {
            flag: false,
            pattern: true,
            asn: Some(true),
            list: true,
        };
        assert!(e2.relayed(&Detectors::ALL));
        assert!(e2.remote_is_relay(&Detectors::ALL));
        let only_flag: Detectors = "F".parse().unwrap();
        assert!(!e2.relayed(&only_flag));
        assert_eq!(e2.letters(), "PAL");
        assert_eq!(e2.log_detail(), "F=0 P=1 A=1 L=1");

        let e1 = Evidence {
            flag: true,
            ..Default::default()
        };
        assert!(e1.relayed(&Detectors::ALL));
        assert!(!e1.remote_is_relay(&Detectors::ALL));
        assert_eq!(e1.letters(), "F");
        assert_eq!(e1.log_detail(), "F=1 P=0 A=? L=0");
        assert_eq!(Evidence::default().letters(), "-");
    }

    #[test]
    fn pattern_fires_on_asymmetry_same_host_or_not() {
        // E2 layout: Steam reports :4379 (this PC's sends, ~2/s replies back); the
        // other player's traffic arrives wrapped on :4380.
        let reported = ep(134, 4379);
        for wrapped in [ep(134, 4380), ep(148, 4380), ep(9, 27050)] {
            let cands = [
                cd(reported, 2.0, 33.0, true, true),
                cd(wrapped, 20.0, 2.0, false, true),
            ];
            assert!(
                pattern(reported, &cands, &HashSet::new(), false, None, false),
                "{wrapped}"
            );
        }
    }

    #[test]
    fn pattern_is_false_for_direct_peers_and_quiet_or_claimed_endpoints() {
        let reported = ep(15, 58864);
        // A direct peer: ~19/s comes back on the same endpoint.
        let direct = cd(reported, 19.0, 37.0, true, false);
        let busy_other = cd(ep(16, 50000), 20.0, 2.0, false, false);
        assert!(!pattern(
            reported,
            &[direct, busy_other],
            &HashSet::new(),
            false,
            None,
            false
        ));
        // Asymmetric, but nothing else receives game traffic.
        let asym = cd(reported, 2.0, 33.0, true, true);
        let quiet = cd(ep(16, 50000), 1.0, 0.5, false, true);
        assert!(!pattern(
            reported,
            &[asym, quiet],
            &HashSet::new(),
            false,
            None,
            false
        ));
        // The busy endpoint is another peer's, or the STUN server port.
        let other = ep(16, 50001);
        let claimed: HashSet<_> = [other].into();
        assert!(!pattern(
            reported,
            &[asym, cd(other, 20.0, 2.0, false, true)],
            &claimed,
            false,
            None,
            false
        ));
        let stun = cd(ep(16, STUN_SERVER_PORT), 20.0, 2.0, false, true);
        assert!(!pattern(
            reported,
            &[asym, stun],
            &HashSet::new(),
            false,
            None,
            false
        ));
        // Steam's remote carries no traffic at all (E1 mode): not P's case.
        assert!(!pattern(
            reported,
            &[busy_other],
            &HashSet::new(),
            false,
            None,
            false
        ));
    }

    #[test]
    fn pattern_ignores_non_relay_inbound_and_other_relayed_peers() {
        // Online run 1: a direct internet peer's inbound dipped below 5/s
        // while another peer's stream (not a relay address) ran at 160/s.
        let reported = ep(68, 36149);
        let dipped = cd(reported, 5.0, 24.0, true, false);
        let stream = cd(ep(9, 59401), 160.0, 2.0, false, false);
        assert!(!pattern(
            reported,
            &[dipped, stream],
            &HashSet::new(),
            false,
            None,
            false
        ));
        // The shared nearby relay carries other relayed peers' streams.
        let shared = cd(ep(148, 4380), 40.0, 2.0, false, true);
        assert!(pattern(
            reported,
            &[dipped, shared],
            &HashSet::new(),
            false,
            None,
            false
        ));
        assert!(!pattern(
            reported,
            &[dipped, shared],
            &HashSet::new(),
            true,
            None,
            false
        ));
    }

    #[test]
    fn pattern_ignores_lan_peer_answering_from_a_sibling_port() {
        // E3, after the TCP fallback ended: this PC sends ~34/s to Steam's remote
        // :49908 and get only the ~2/s STUN replies there, while the peer's
        // ~15/s arrive from :49909 on the same LAN host.
        let lan = |port| SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 15), port);
        let reported = lan(49908);
        let cands = [
            cd(reported, 2.0, 34.0, true, false),
            cd(lan(49909), 15.0, 1.0, true, false),
        ];
        assert!(!pattern(
            reported,
            &cands,
            &HashSet::new(),
            false,
            None,
            false
        ));

        // On public addresses neither: the sibling port isn't a relay address.
        let reported = ep(15, 49908);
        let cands = [
            cd(reported, 2.0, 34.0, true, false),
            cd(ep(15, 49909), 15.0, 1.0, true, false),
        ];
        assert!(!pattern(
            reported,
            &cands,
            &HashSet::new(),
            false,
            None,
            false
        ));
    }

    #[test]
    fn own_stream_fires_p_even_next_to_other_relayed_peers() {
        // One-sided: this PC sends ~45/s to Steam's remote and gets the ~2/s
        // check replies there; the player's stream runs at 25/s.
        let reported = ep(30, 27015);
        let remote = cd(reported, 2.0, 45.0, true, false);
        // Another relayed peer's stream on the shared relay endpoint (claimed
        // or not) changes nothing for this case.
        let shared = ep(148, 4380);
        let claimed: HashSet<_> = [shared].into();
        for (cands, others) in [
            (vec![remote], false),
            (vec![remote, cd(shared, 40.0, 2.0, false, true)], true),
        ] {
            assert!(own_stream_pattern(reported, &cands, Some(25.0), false));
            assert!(pattern(
                reported,
                &cands,
                &claimed,
                others,
                Some(25.0),
                false
            ));
        }
        // With another relayed peer, the guarded rule alone stays silent.
        let cands = [remote, cd(shared, 40.0, 2.0, false, true)];
        assert!(!pattern(
            reported,
            &cands,
            &HashSet::new(),
            true,
            None,
            false
        ));
        // The stream below game rate, or none: not the exact case.
        assert!(!own_stream_pattern(
            reported,
            &cands,
            Some(GAME_IN_PPS - 0.2),
            false
        ));
        assert!(!own_stream_pattern(reported, &cands, None, false));
        assert!(!pattern(
            reported,
            &cands,
            &HashSet::new(),
            true,
            Some(4.0),
            false
        ));
    }

    #[test]
    fn own_stream_needs_the_asymmetry_and_a_public_remote() {
        let reported = ep(30, 27015);
        // A direct peer: its stream comes back on the remote itself.
        let direct = cd(reported, 19.0, 37.0, true, false);
        assert!(!own_stream_pattern(reported, &[direct], Some(25.0), false));
        // This PC hardly sends there: not a session on that endpoint.
        let quiet = cd(reported, 1.0, 3.0, true, false);
        assert!(!own_stream_pattern(reported, &[quiet], Some(25.0), false));
        // Steam's remote carries no traffic at all.
        assert!(!own_stream_pattern(reported, &[], Some(25.0), false));
        // A remote on a local address never fires P.
        let lan = SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 15), 49908);
        let asym = cd(lan, 2.0, 34.0, true, false);
        assert!(!own_stream_pattern(lan, &[asym], Some(25.0), false));
        assert!(!pattern(
            lan,
            &[asym],
            &HashSet::new(),
            false,
            Some(25.0),
            false
        ));
    }

    /// Online: while a one-sided session ramped up, this PC's rate to
    /// Steam's remote hovered around the entry threshold, with the
    /// player's stream at 15–25/s and 1–2/s coming back. Without the
    /// hold P flipped at each crossing; with it, P stays from its first
    /// firing.
    #[test]
    fn own_stream_holds_once_fired_while_the_send_rate_hovers() {
        let reported = ep(30, 27015);
        // (this PC's rate to the remote, inbound from it, own stream)
        let polls = [
            (6.8, 1.0, 22.2),
            (10.2, 1.6, 25.2),
            (9.2, 2.2, 23.8),
            (7.2, 2.0, 19.8),
            (14.4, 1.8, 23.2),
            (19.4, 2.2, 20.2),
        ];
        let run = |hold: bool| -> Vec<bool> {
            let mut latched = false;
            polls
                .iter()
                .map(|&(out, pin, own)| {
                    let cands = [cd(reported, pin, out, true, false)];
                    let fired = own_stream_pattern(reported, &cands, Some(own), hold && latched);
                    latched = fired;
                    fired
                })
                .collect()
        };
        assert_eq!(run(false), [false, true, false, false, true, true]);
        assert_eq!(run(true), [false, true, true, true, true, true]);
        // The hold needs nothing more than `pattern` passes through.
        let cands = [cd(reported, 2.0, 7.2, true, false)];
        assert!(pattern(
            reported,
            &cands,
            &HashSet::new(),
            true,
            Some(19.8),
            true
        ));
        assert!(!pattern(
            reported,
            &cands,
            &HashSet::new(),
            true,
            Some(19.8),
            false
        ));
    }

    #[test]
    fn the_hold_lets_go_at_once_on_a_path_change() {
        let reported = ep(30, 27015);
        let held = |pin: f64, pout: f64, own: Option<f64>| {
            own_stream_pattern(reported, &[cd(reported, pin, pout, true, false)], own, true)
        };
        // Held below the entry rate, and with no sends at all.
        assert!(held(2.0, 3.0, Some(20.0)));
        assert!(held(2.0, 0.0, Some(20.0)));
        // The player's stream drops below game rate, or goes stale.
        assert!(!held(2.0, 30.0, Some(GAME_IN_PPS - 0.2)));
        assert!(!held(2.0, 30.0, None));
        // Their packets come straight back on the remote: direct now.
        assert!(!held(ASYM_MAX_IN_PPS + 1.0, 30.0, Some(20.0)));
        // No traffic counted on the remote at all.
        assert!(!own_stream_pattern(reported, &[], Some(20.0), true));
        // A local address never fires P, held or not.
        let lan = SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 15), 49908);
        let asym = cd(lan, 2.0, 34.0, true, false);
        assert!(!own_stream_pattern(lan, &[asym], Some(25.0), true));
    }

    #[test]
    fn local_addresses_are_recognized() {
        for ip in [
            [10, 0, 0, 1],
            [172, 16, 5, 4],
            [192, 168, 1, 15],
            [100, 64, 0, 1],
            [100, 127, 255, 254],
            [169, 254, 1, 1],
            [127, 0, 0, 1],
            [0, 0, 0, 0],
            // Virtual LANs (Hamachi, Radmin), as for the location lookup.
            [25, 1, 2, 3],
            [26, 200, 0, 1],
        ] {
            assert!(is_local_address(Ipv4Addr::from(ip)), "{ip:?}");
        }
        for ip in [
            [155, 133, 226, 78],
            [100, 128, 0, 1],
            [172, 32, 0, 1],
            [203, 0, 113, 15],
            [24, 255, 255, 255],
            [27, 0, 0, 1],
        ] {
            assert!(!is_local_address(Ipv4Addr::from(ip)), "{ip:?}");
        }
    }

    #[test]
    fn relay_set_takes_relay_endpoints_on_any_host() {
        let reported = ep(134, 4379);
        let cands = [
            cd(reported, 2.0, 33.0, true, true),
            cd(ep(148, 4380), 20.0, 2.0, false, true), // other host, wrapped
            cd(ep(148, STUN_SERVER_PORT), 0.2, 0.2, false, true), // NAT discovery
            cd(ep(77, 443), 0.5, 0.5, false, false),   // background chatter
            cd(ep(20, 4380), 20.0, 2.0, false, true),  // another peer's
        ];
        let claimed: HashSet<_> = [ep(20, 4380)].into();
        assert_eq!(
            relay_set(&cands, Some(reported), &claimed, &[], None),
            vec![ep(148, 4380)]
        );
    }

    #[test]
    fn relay_set_skips_another_sessions_check_endpoint() {
        // Online run 1: while another relayed peer joined, its own check
        // endpoint (stun-like, on a different relay) was attributed here.
        let reported = ep(196, 4379);
        let cands = [
            cd(reported, 2.0, 50.0, true, true),
            cd(ep(6, 4379), 2.0, 48.0, true, true), // another peer's checks
            cd(ep(148, 4380), 25.0, 2.0, false, true), // wrapped inbound
        ];
        assert_eq!(
            relay_set(&cands, Some(reported), &HashSet::new(), &[], None),
            vec![ep(148, 4380)]
        );
    }

    #[test]
    fn relay_set_skips_unlisted_inbound_and_keeps_e1_pick() {
        // Not a relay address, though receiving game-rate traffic: online,
        // that was another player's direct endpoint (run 1).
        let unlisted = cd(ep(50, 3000), 20.0, 2.0, false, false);
        assert!(relay_set(&[unlisted], None, &HashSet::new(), &[], None).is_empty());
        // Listed but too slow, and not previously attributed: left out.
        let slow = cd(ep(51, 4380), 1.0, 1.0, false, true);
        assert!(relay_set(&[slow], None, &HashSet::new(), &[], None).is_empty());
        // ...unless already attributed (no flapping on a short dip).
        assert_eq!(
            relay_set(&[slow], None, &HashSet::new(), &[ep(51, 4380)], None),
            vec![ep(51, 4380)]
        );
        // E1 mode: the picked endpoint counts, unless claimed.
        assert_eq!(
            relay_set(&[], None, &HashSet::new(), &[], Some(ep(52, 4380))),
            vec![ep(52, 4380)]
        );
        let claimed: HashSet<_> = [ep(52, 4380)].into();
        assert!(relay_set(&[], None, &claimed, &[], Some(ep(52, 4380))).is_empty());
    }

    #[test]
    fn payload_estimate_strips_relay_headers_on_wrapped_ports() {
        // 10 packets of 129 B in (85 B inside), 2 of 132 B out (68 B inside).
        assert_eq!(
            payload_estimate(Role::Wrapped, 1290, 10, 264, 2),
            Some((850, 136))
        );
        assert_eq!(payload_estimate(Role::Stun, 1290, 10, 264, 2), None);
        assert_eq!(payload_estimate(Role::Wrapped, 10, 1, 0, 0), Some((0, 0)));
        assert_eq!(Role::of(true), Role::Stun);
        assert_eq!(Role::of(false).as_str(), "relay_wrapped");
    }
}
