//! Automatic block enforcement in the monitor.
//!
//! # Why
//!
//! The game drops a player you blocked on Steam within 2–3 s of the
//! connection forming (E7 T3), but a circulating bypass gets past that check
//! while keeping the blocked account's own Steam ID (T5, 2026-11-27). A
//! blocked player who stays connected is therefore a bypass, and the only
//! lever left is the network.
//!
//! # Rule
//!
//! As soon as Steam has a session with an account this account has blocked
//! (`Steam::i_blocked`, the `B` flag), block every path the monitor knows for
//! that player, and keep adding paths as they appear. The monitor asks Steam
//! about every blocked account directly each poll, not only about the
//! coplay list: the game never adds a blocked player there, so a blocked
//! player never met unblocked went unseen and the bypass got them into the
//! world (T7); asked directly, every such join was cut while still
//! connecting (T7c). The paths:
//! - the player's addresses (Steam's reported remote when it isn't a relay,
//!   the linked address, the endpoint counted for its rates): one **host**
//!   rule each, so a new port doesn't slip through. LAN addresses are
//!   skipped ([`firewall::host_blockable`]);
//! - every relay endpoint carrying the session: one **IP:port** rule each,
//!   never a whole relay host, which carries other players too. Known from
//!   Steam's report, the relay step, and the packets themselves (a relay
//!   whose header names the linked source address, or answering with the
//!   session's credential: exact with several relayed players,
//!   ~2 s into a session); without Packet Monitor, while the blocked player
//!   is the only session, every relay data-port endpoint active since the
//!   session started ([`active_relay_eps`]). T6: the rate-based attribution
//!   alone landed the mode-B relay rule 1–1.5 s after game traffic began;
//!   the wrapped packets name that endpoint ~13 s before the session goes
//!   active;
//! - never an endpoint, or a host, another live peer uses.
//!
//! T2/T5 showed why every path at once: block one, and Steam fails over to
//! the next within 8–11 s (local candidate → public address → relay).
//! Firewall rules only, never a Steam session close (T2: the close makes the
//! game reconnect on a new relay endpoint at once).
//!
//! Relay-endpoint rules go when the session ends (others may be relayed
//! there later); host rules stay for the rest of the run, or until the
//! player is unblocked. Everything is removed when the monitor stops (also
//! on an error exit, through `Drop`, and when the console window is closed,
//! `win::stop_on_console_close`), and leftovers at the next elevated start,
//! even with `--no-enforce`.

use crate::firewall::{self, ENFORCE_RULE_NAME, Target};
use crate::model::SteamId;
use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::{Duration, Instant};

/// What the monitor knows about one blocked player's paths this poll.
#[derive(Clone, Debug, Default)]
pub struct Paths {
    /// Steam's reported remote.
    pub remote: Option<SocketAddrV4>,
    /// The relay detectors say Steam's remote is itself a relay.
    pub remote_is_relay: bool,
    /// Relay endpoints attributed to the player.
    pub relay_eps: Vec<SocketAddrV4>,
    /// The player's linked address (`playerip`).
    pub player_ip: Option<Ipv4Addr>,
    /// The endpoint counted for the player's rates.
    pub player_ep: Option<SocketAddrV4>,
}

/// The rules one blocked player needs (see the module docs). `is_relay_ip`
/// recognises Valve relays; `taken` says another live peer uses a target
/// (the endpoint itself, or any address on the host).
pub fn targets(
    p: &Paths,
    is_relay_ip: impl Fn(Ipv4Addr) -> bool,
    taken: impl Fn(Target) -> bool,
) -> Vec<Target> {
    let mut out: Vec<Target> = Vec::new();
    let mut add = |t: Target| {
        if !out.contains(&t) && !taken(t) {
            out.push(t);
        }
    };
    let relay_remote = p
        .remote
        .filter(|r| p.remote_is_relay || is_relay_ip(*r.ip()));
    let own_ips = p
        .remote
        .filter(|_| relay_remote.is_none())
        .map(|r| *r.ip())
        .into_iter()
        .chain(p.player_ip)
        .chain(p.player_ep.map(|e| *e.ip()));
    for ep in relay_remote.iter().chain(&p.relay_eps) {
        add(Target::Endpoint(*ep));
    }
    for ip in own_ips {
        if !is_relay_ip(ip) && firewall::host_blockable(ip) {
            add(Target::Host(ip));
        }
    }
    // Relay endpoints first, as before: they carry the session right now.
    out
}

/// Steam's relay data ports: every relayed session recorded (E1–E7, T5,
/// T6) ran on port 4379 or 4380 of a relay; relay pings use 27xxx and the
/// relay's STUN service 3478.
pub const RELAY_DATA_PORTS: [u16; 2] = [4379, 4380];

/// Fallback for the relay endpoints of a blocked player's session when the
/// packets can't name them (Packet Monitor unavailable): the relay
/// data-port endpoints that received anything since the session started.
/// Only valid while that player is the only live peer, since then no other
/// session uses a relay data port. `eps` are (endpoint, newest receive ns).
pub fn active_relay_eps(
    eps: &[(SocketAddrV4, i128)],
    since: i128,
    is_relay_ip: impl Fn(Ipv4Addr) -> bool,
) -> Vec<SocketAddrV4> {
    eps.iter()
        .filter(|(ep, last_in)| {
            *last_in >= since && RELAY_DATA_PORTS.contains(&ep.port()) && is_relay_ip(*ep.ip())
        })
        .map(|(ep, _)| *ep)
        .collect()
}

/// Where rules go: the Windows Firewall (`netsh`), or a fake in tests.
pub trait Rules {
    /// Add the rule pair for `t` (all or nothing).
    fn add(&mut self, t: Target) -> anyhow::Result<()>;
    fn remove(&mut self, t: Target);
    /// Remove every enforcement rule; false if there were none.
    fn clear(&mut self) -> bool;
}

/// The real backend: `ds3sm-block` rules through `netsh`.
pub struct Netsh;

impl Rules for Netsh {
    fn add(&mut self, t: Target) -> anyhow::Result<()> {
        firewall::block_named(ENFORCE_RULE_NAME, t)
    }
    fn remove(&mut self, t: Target) {
        firewall::unblock_named(ENFORCE_RULE_NAME, t);
    }
    fn clear(&mut self) -> bool {
        firewall::remove_all_named(ENFORCE_RULE_NAME)
    }
}

/// What the monitor does about enforcement when it starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartMode {
    /// Enforce blocks ([`Enforcer::new`] first removes an earlier run's rules).
    Enforce,
    /// `--no-enforce`, elevated: only remove rules an earlier run left behind
    /// (a console closed mid-run, say), so none outlive it.
    ClearLeftovers,
    /// Not elevated: no rule can be added or removed; say how to remove
    /// leftovers by hand.
    Unelevated,
}

pub fn start_mode(no_enforce: bool, elevated: bool) -> StartMode {
    match (elevated, no_enforce) {
        (false, _) => StartMode::Unelevated,
        (true, true) => StartMode::ClearLeftovers,
        (true, false) => StartMode::Enforce,
    }
}

/// The hint printed when not elevated (no rule is queried: that would need
/// an elevated terminal too).
pub fn leftover_hint() -> String {
    format!(
        "note: leftover block rules, if any, can be removed from an administrator terminal with `netsh advfirewall firewall delete rule name={ENFORCE_RULE_NAME}`"
    )
}

/// How long a target that failed to block waits before the next try. The
/// monitor polls every 500 ms; without this a persistent failure would spawn
/// two `netsh` processes per target per poll.
pub const RETRY: Duration = Duration::from_secs(10);

/// What happened to one rule, for the run log.
pub struct Applied {
    pub target: Target,
    pub error: Option<String>,
}

/// The rules in force, by player.
pub struct Enforcer<R: Rules = Netsh> {
    fw: R,
    rules: HashMap<Target, SteamId>,
    /// Targets whose last add failed, and when.
    failed: HashMap<Target, Instant>,
    /// Any add attempted this run: then `finish` sweeps by name, which also
    /// catches a rule whose rollback failed.
    touched: bool,
}

impl<R: Rules> Enforcer<R> {
    /// Start enforcing; removes rules a crashed earlier run left behind.
    /// Returns whether there were leftovers.
    pub fn new(mut fw: R) -> (Self, bool) {
        let leftovers = fw.clear();
        (
            Self {
                fw,
                rules: HashMap::new(),
                failed: HashMap::new(),
                touched: false,
            },
            leftovers,
        )
    }

    /// Rules in force for `id`.
    pub fn count(&self, id: SteamId) -> usize {
        self.rules.values().filter(|o| **o == id).count()
    }

    /// Add the rules in `wanted` that aren't in force yet. A target already
    /// blocked for another player stays theirs; one that failed less than
    /// [`RETRY`] ago waits.
    pub fn apply(&mut self, id: SteamId, wanted: &[Target], now: Instant) -> Vec<Applied> {
        let mut out = Vec::new();
        for &t in wanted {
            if self.rules.contains_key(&t)
                || self
                    .failed
                    .get(&t)
                    .is_some_and(|f| now.duration_since(*f) < RETRY)
            {
                continue;
            }
            self.touched = true;
            let error = self.fw.add(t).err().map(|e| format!("{e:#}"));
            if error.is_none() {
                self.failed.remove(&t);
                self.rules.insert(t, id);
            } else {
                self.failed.insert(t, now);
            }
            out.push(Applied { target: t, error });
        }
        out
    }

    /// Remove `id`'s rules: only the relay-endpoint ones when its session
    /// ended (`all` false), every one when it is no longer blocked.
    pub fn release(&mut self, id: SteamId, all: bool) -> Vec<Target> {
        let gone: Vec<Target> = self
            .rules
            .iter()
            .filter(|(t, o)| **o == id && (all || matches!(t, Target::Endpoint(_))))
            .map(|(t, _)| *t)
            .collect();
        for t in &gone {
            self.fw.remove(*t);
            self.rules.remove(t);
        }
        gone
    }

    /// Players with at least one rule in force.
    pub fn players(&self) -> Vec<SteamId> {
        let mut v: Vec<SteamId> = self.rules.values().copied().collect();
        v.sort();
        v.dedup();
        v
    }

    /// Remove every rule (the monitor is stopping). Safe to call twice.
    pub fn finish(&mut self) {
        if self.touched {
            self.fw.clear();
            self.rules.clear();
            self.touched = false;
        }
    }
}

impl<R: Rules> Drop for Enforcer<R> {
    /// An error exit from the monitor loop (`?`) skips the normal `finish`
    /// call; this keeps the "rules go when the monitor stops" promise.
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    fn ep(s: &str) -> SocketAddrV4 {
        s.parse().unwrap()
    }
    fn host(s: &str) -> Target {
        Target::Host(s.parse().unwrap())
    }
    fn valve(ip: Ipv4Addr) -> bool {
        ip.octets()[0] == 155 || ip.octets()[0] == 205
    }

    /// T5, relay mode A: Steam's remote is the relay, the player's stream
    /// comes from its public address. Both go; the relay only by port.
    #[test]
    fn relay_by_port_player_by_host() {
        let p = Paths {
            remote: Some(ep("155.133.230.36:4379")),
            remote_is_relay: true,
            relay_eps: vec![],
            player_ip: Some("198.51.100.9".parse().unwrap()),
            player_ep: Some(ep("198.51.100.9:56607")),
        };
        let t = targets(&p, valve, |_| false);
        assert_eq!(
            t,
            vec![
                Target::Endpoint(ep("155.133.230.36:4379")),
                host("198.51.100.9"),
            ]
        );
    }

    /// T5, relay mode B: Steam's remote is not a relay, the traffic runs
    /// through a relay endpoint the monitor attributed. A block that missed
    /// that endpoint did nothing.
    #[test]
    fn mode_b_blocks_the_attributed_relay_too() {
        let p = Paths {
            remote: Some(ep("198.51.100.9:51609")),
            remote_is_relay: false,
            relay_eps: vec![ep("205.196.6.148:4380")],
            player_ip: Some("198.51.100.9".parse().unwrap()),
            player_ep: None,
        };
        let t = targets(&p, valve, |_| false);
        assert_eq!(
            t,
            vec![
                Target::Endpoint(ep("205.196.6.148:4380")),
                host("198.51.100.9"),
            ]
        );
    }

    /// A virtual-LAN candidate Steam reports while connecting is the
    /// player's address too: blocked by host.
    #[test]
    fn virtual_lan_candidate_is_blocked() {
        let p = Paths {
            remote: Some(ep("25.16.1.2:56144")),
            ..Default::default()
        };
        assert_eq!(targets(&p, valve, |_| false), vec![host("25.16.1.2")]);
    }

    /// A remote player's private LAN candidate (T2: tried first on every
    /// reconnect) could be this PC's own router: never a rule.
    #[test]
    fn private_lan_candidate_is_skipped() {
        let p = Paths {
            remote: Some(ep("192.168.1.1:27015")),
            ..Default::default()
        };
        assert!(targets(&p, valve, |_| false).is_empty());
    }

    /// Never a whole relay host, and never a target another player uses.
    #[test]
    fn shared_and_relay_hosts_are_spared() {
        let shared_ep = ep("205.196.6.148:4380");
        let p = Paths {
            remote: Some(ep("155.133.230.36:4379")),
            remote_is_relay: true,
            relay_eps: vec![shared_ep],
            // A linked "player address" that is really a relay: no host rule.
            player_ip: Some("155.133.230.36".parse().unwrap()),
            player_ep: None,
        };
        let t = targets(&p, valve, |x| x == Target::Endpoint(shared_ep));
        assert_eq!(t, vec![Target::Endpoint(ep("155.133.230.36:4379"))]);
    }

    /// Two players behind one address (a household, a VPN exit): a host
    /// rule would cut the one who isn't blocked.
    #[test]
    fn a_host_another_player_uses_is_spared() {
        let p = Paths {
            remote: Some(ep("198.51.100.9:51609")),
            ..Default::default()
        };
        assert!(targets(&p, valve, |x| x == host("198.51.100.9")).is_empty());
    }

    /// T6: the relay endpoints in use while the blocked player was the only
    /// session: both data ports count, a ping port or a quiet old endpoint
    /// doesn't.
    #[test]
    fn fallback_takes_relay_data_ports_active_this_session() {
        let since = 1_000;
        let eps = [
            (ep("205.196.6.148:4380"), 1_500),   // mode-B relay, this session
            (ep("155.133.230.36:4380"), 1_200),  // second port, this session
            (ep("155.133.230.52:4379"), 900),    // last session's relay
            (ep("162.254.195.52:27042"), 1_600), // relay ping
            (ep("198.51.100.9:4380"), 1_600),    // not a relay
        ];
        assert_eq!(
            active_relay_eps(&eps, since, valve),
            vec![ep("205.196.6.148:4380"), ep("155.133.230.36:4380")]
        );
    }

    /// Leftover rules are cleared whenever the monitor is elevated, even with
    /// `--no-enforce`; without elevation only the hint is possible.
    #[test]
    fn start_mode_clears_leftovers_whenever_elevated() {
        assert_eq!(start_mode(false, true), StartMode::Enforce);
        assert_eq!(start_mode(true, true), StartMode::ClearLeftovers);
        assert_eq!(start_mode(false, false), StartMode::Unelevated);
        assert_eq!(start_mode(true, false), StartMode::Unelevated);
        assert!(leftover_hint().contains("delete rule name=ds3sm-block"));
    }

    #[test]
    fn nothing_known_nothing_blocked() {
        assert!(targets(&Paths::default(), valve, |_| false).is_empty());
    }

    /// Records calls; `fail` makes every add fail.
    #[derive(Clone, Default)]
    struct Fake {
        log: Rc<RefCell<Vec<String>>>,
        fail: Rc<RefCell<bool>>,
    }
    impl Rules for Fake {
        fn add(&mut self, t: Target) -> anyhow::Result<()> {
            self.log.borrow_mut().push(format!("add {t}"));
            if *self.fail.borrow() {
                anyhow::bail!("denied")
            }
            Ok(())
        }
        fn remove(&mut self, t: Target) {
            self.log.borrow_mut().push(format!("remove {t}"));
        }
        fn clear(&mut self) -> bool {
            self.log.borrow_mut().push("clear".into());
            false
        }
    }

    #[test]
    fn rules_are_added_once_and_released_by_kind() {
        let fake = Fake::default();
        let (mut e, _) = Enforcer::new(fake.clone());
        let (a, b) = (SteamId(1), SteamId(2));
        let relay = Target::Endpoint(ep("155.133.230.36:4379"));
        let now = Instant::now();
        assert_eq!(e.apply(a, &[relay, host("198.51.100.9")], now).len(), 2);
        // Already in force: nothing new, and another player can't take it.
        assert!(e.apply(a, &[relay], now).is_empty());
        assert!(e.apply(b, &[relay], now).is_empty());
        assert_eq!((e.count(a), e.count(b)), (2, 0));
        // Session ended: the relay rule goes, the host rule stays.
        assert_eq!(e.release(a, false), vec![relay]);
        assert_eq!(e.count(a), 1);
        // Unblocked: everything goes.
        assert_eq!(e.release(a, true), vec![host("198.51.100.9")]);
        assert!(e.players().is_empty());
    }

    #[test]
    fn a_failed_rule_waits_before_the_next_try() {
        let fake = Fake::default();
        *fake.fail.borrow_mut() = true;
        let (mut e, _) = Enforcer::new(fake.clone());
        let t = host("198.51.100.9");
        let t0 = Instant::now();
        let r = e.apply(SteamId(1), &[t], t0);
        assert!(r[0].error.is_some());
        assert!(e.apply(SteamId(1), &[t], t0 + RETRY / 2).is_empty());
        *fake.fail.borrow_mut() = false;
        let r = e.apply(SteamId(1), &[t], t0 + RETRY);
        assert!(r[0].error.is_none());
        assert_eq!(e.count(SteamId(1)), 1);
    }

    /// Dropping the enforcer (an error exit) sweeps the rules, once.
    #[test]
    fn drop_removes_every_rule() {
        let fake = Fake::default();
        {
            let (mut e, _) = Enforcer::new(fake.clone());
            e.apply(SteamId(1), &[host("198.51.100.9")], Instant::now());
            e.finish();
        }
        let log = fake.log.borrow();
        assert_eq!(log.iter().filter(|l| *l == "clear").count(), 2); // start + finish
    }
}
