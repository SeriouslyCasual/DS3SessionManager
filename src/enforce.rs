//! Automatic block enforcement in the monitor (every build; no game memory).
//!
//! # Why
//!
//! The game drops a player you blocked on Steam within 2–3 s of the
//! connection forming (E7), but a circulating bypass gets past that check
//! while keeping the blocked account's own Steam ID (in a live test the
//! game-side ID matched Steam's session, `steam:ok`). A blocked player who
//! stays connected is therefore a bypass, and the only lever left is the
//! network.
//!
//! # Rule
//!
//! As soon as Steam has a session with an account this account has blocked
//! (`Steam::i_blocked`, the `B` flag), block every path the monitor knows for
//! that player, and keep adding paths as they appear. The monitor asks Steam
//! about every blocked account directly each poll, not only about the
//! coplay list: the game never adds a blocked player there, so a blocked
//! player never met unblocked went unseen and the bypass got them into the
//! world; asked directly, every such join was cut while still
//! connecting. The paths:
//! - the player's addresses (Steam's reported remote when it isn't a relay,
//!   the linked address, the endpoints counted for its rates, the addresses
//!   where a check naming its session credential was seen): one **host**
//!   rule each, so a new port doesn't slip through. LAN addresses are
//!   skipped ([`firewall::host_blockable`]);
//! - every relay endpoint carrying the session: one **IP:port** rule each,
//!   never a whole relay host, which carries other players too. Known from
//!   Steam's report, the relay step, and relay endpoints tied to the
//!   session by its packets (exact with several relayed players, ~2 s into
//!   a session); without Packet Monitor, while the blocked player is the
//!   only session, every relay data-port endpoint active since the session
//!   started ([`active_relay_eps`]). In a live test the rate-based
//!   attribution alone landed the mode-B relay rule 1–1.5 s after game
//!   traffic began; the packets tie that endpoint to the session ~13 s
//!   before it goes active;
//! - never a rule on a LAN address, by host or by port;
//! - never an endpoint, or a host, another live peer uses: checked when a
//!   rule is added, and every poll after ([`Enforcer::release_in_use`]), so a
//!   player who isn't blocked and later uses a target (a household member,
//!   a session on the same relay endpoint) is never cut.
//!
//! Live tests showed why every path at once: block one, and Steam fails over
//! to the next within 8–11 s (local candidate → public address → relay).
//! Firewall rules only, never a Steam session close (the close makes the
//! game reconnect on a new relay endpoint at once).
//!
//! Relay-endpoint rules go when the session ends (others may be relayed
//! there later); host rules stay for the rest of the run, or until the
//! player is unblocked. A removal that fails is retried every [`RETRY`]
//! ([`Enforcer::retry_removals`]), at most [`REMOVE_RETRIES`] times, and
//! counted with the player's rules meanwhile. Everything is removed when the monitor stops (also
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
pub struct Paths<'a> {
    /// Steam's reported remote.
    pub remote: Option<SocketAddrV4>,
    /// The relay detectors say Steam's remote is itself a relay.
    pub remote_is_relay: bool,
    /// Relay endpoints attributed to the player.
    pub relay_eps: Vec<SocketAddrV4>,
    /// The player's linked address (`playerip`).
    pub player_ip: Option<Ipv4Addr>,
    /// The player's own endpoints counted for its rates (exact basis only).
    pub player_eps: &'a [SocketAddrV4],
    /// The addresses where a check naming the player's session credential
    /// was seen.
    pub proven: &'a [Ipv4Addr],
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
    // Never a rule on a LAN address, by port either: it could be this PC's
    // own router or another PC here.
    for ep in relay_remote.iter().chain(&p.relay_eps) {
        if firewall::host_blockable(*ep.ip()) {
            add(Target::Endpoint(*ep));
        }
    }
    for ip in own_hosts(p, &is_relay_ip) {
        add(Target::Host(ip));
    }
    // Relay endpoints first, as before: they carry the session right now.
    out
}

/// The player's addresses among the paths, the ones [`targets`] gives
/// a host rule: Steam's remote unless it is a relay, the linked address,
/// every own endpoint's address and every credential-proven address; each
/// once, never a relay, never a LAN address. The monitor compares these
/// (hashed) with the blocked address hashes, so a relay can never match one.
pub fn own_hosts(p: &Paths, is_relay_ip: impl Fn(Ipv4Addr) -> bool) -> Vec<Ipv4Addr> {
    let relay_remote = p
        .remote
        .is_some_and(|r| p.remote_is_relay || is_relay_ip(*r.ip()));
    let candidates = p
        .remote
        .filter(|_| !relay_remote)
        .map(|r| *r.ip())
        .into_iter()
        .chain(p.player_ip)
        .chain(p.player_eps.iter().map(|e| *e.ip()))
        .chain(p.proven.iter().copied());
    let mut out = Vec::new();
    for ip in candidates {
        if !is_relay_ip(ip) && firewall::host_blockable(ip) && !out.contains(&ip) {
            out.push(ip);
        }
    }
    out
}

/// Steam's relay data ports: every relayed session recorded (E1–E7) ran
/// on port 4379 or 4380 of a relay; relay pings use 27xxx and the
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
    /// Remove the rule pair for `t`; false if that failed.
    fn remove(&mut self, t: Target) -> bool;
    /// Remove every rule of this backend's name; false if there were none.
    fn clear(&mut self) -> bool;
}

/// The real backend: `ds3sm-block` rules through `netsh`.
pub struct Netsh;

impl Rules for Netsh {
    fn add(&mut self, t: Target) -> anyhow::Result<()> {
        firewall::block_named(ENFORCE_RULE_NAME, t)
    }
    fn remove(&mut self, t: Target) -> bool {
        firewall::unblock_named(ENFORCE_RULE_NAME, t)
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
        "note: leftover block rules, if any, can be removed from an administrator terminal with `netsh advfirewall firewall delete rule name={ENFORCE_RULE_NAME}` (and name={}, name={})",
        firewall::LEAVE_RULE_NAME,
        firewall::LEAVE_CMD_RULE_NAME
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

/// How many more times a rule whose removal failed is tried, [`RETRY`]
/// apart. `netsh` also fails a delete that matches no rule, so a rule
/// removed by hand meanwhile would otherwise be retried for the whole run;
/// after the last try the sweep by name at [`Enforcer::finish`] removes it.
pub const REMOVE_RETRIES: u8 = 3;

/// A rule whose removal failed: still in Windows, owed a retry.
struct Unremoved {
    owner: SteamId,
    last_try: Instant,
    retries_left: u8,
}

/// The rules in force, by player.
pub struct Enforcer<R: Rules = Netsh> {
    fw: R,
    rules: HashMap<Target, SteamId>,
    /// Targets whose last add failed, and when.
    failed: HashMap<Target, Instant>,
    /// Released targets whose removal failed ([`Enforcer::retry_removals`]).
    unremoved: HashMap<Target, Unremoved>,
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
                unremoved: HashMap::new(),
                touched: false,
            },
            leftovers,
        )
    }

    /// Rules in force for `id`, counting those whose removal failed (they
    /// are still in Windows).
    pub fn count(&self, id: SteamId) -> usize {
        self.rules.values().filter(|o| **o == id).count()
            + self.unremoved.values().filter(|u| u.owner == id).count()
    }

    /// Add the rules in `wanted` that aren't in force yet. A target already
    /// blocked for another player stays theirs; one that failed less than
    /// [`RETRY`] ago waits.
    pub fn apply(&mut self, id: SteamId, wanted: &[Target], now: Instant) -> Vec<Applied> {
        // An older failure no longer delays anything: drop it, so targets
        // never wanted again don't stay for the whole run.
        self.failed.retain(|_, f| now.duration_since(*f) < RETRY);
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
            // Wanted again while its removal is owed: added afresh (a delete
            // by name and address removes any copies together).
            self.unremoved.remove(&t);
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
        let now = Instant::now();
        for t in &gone {
            self.drop_rule(*t, now);
        }
        gone
    }

    /// Remove every rule whose target a player who isn't blocked now uses
    /// (`in_use(owner, target)`: a live or connecting peer other than the
    /// rule's owner, not blocked itself). [`targets`] already spares such a
    /// target when a rule is added, but a host rule stays for the rest of the
    /// run, and a relay endpoint for the session: a household member who
    /// connects later from the same address, or a player who starts on that
    /// relay endpoint, would be cut. The monitor calls this every poll,
    /// before [`Enforcer::apply`]; `apply` then skips the target while it is
    /// in use. Returns (owner, target) per rule removed.
    pub fn release_in_use(
        &mut self,
        in_use: impl Fn(SteamId, Target) -> bool,
    ) -> Vec<(SteamId, Target)> {
        let mut gone: Vec<(SteamId, Target)> = self
            .rules
            .iter()
            .filter(|(t, o)| in_use(**o, **t))
            .map(|(t, o)| (*o, *t))
            .collect();
        gone.sort_by_key(|(o, t)| (*o, t.to_string()));
        let now = Instant::now();
        for (_, t) in &gone {
            self.drop_rule(*t, now);
        }
        gone
    }

    /// Retry the removals that failed, [`RETRY`] apart, at most
    /// [`REMOVE_RETRIES`] times each. The monitor calls this every poll.
    /// One [`Applied`] per try (`error` set when it failed again).
    pub fn retry_removals(&mut self, now: Instant) -> Vec<Applied> {
        let due: Vec<Target> = self
            .unremoved
            .iter()
            .filter(|(_, u)| now.saturating_duration_since(u.last_try) >= RETRY)
            .map(|(t, _)| *t)
            .collect();
        let mut out = Vec::new();
        for t in due {
            let ok = self.fw.remove(t);
            let Some(u) = self.unremoved.get_mut(&t) else {
                continue;
            };
            u.retries_left = u.retries_left.saturating_sub(1);
            u.last_try = now;
            let error = if ok {
                self.unremoved.remove(&t);
                None
            } else if u.retries_left == 0 {
                self.unremoved.remove(&t);
                Some("removal failed; left for the sweep at exit".to_string())
            } else {
                Some("removal failed; retrying".to_string())
            };
            out.push(Applied { target: t, error });
        }
        out
    }

    /// Remove one rule now; a failure is kept for [`Self::retry_removals`].
    fn drop_rule(&mut self, t: Target, now: Instant) {
        let Some(owner) = self.rules.remove(&t) else {
            return;
        };
        if !self.fw.remove(t) {
            self.unremoved.insert(
                t,
                Unremoved {
                    owner,
                    last_try: now,
                    retries_left: REMOVE_RETRIES,
                },
            );
        }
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
            self.unremoved.clear();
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
pub(crate) mod tests {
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

    /// Relay mode A: Steam's remote is a relay; the player's own endpoint
    /// is blocked by host, the relay only by port.
    #[test]
    fn relay_by_port_player_by_host() {
        let p = Paths {
            remote: Some(ep("155.133.230.36:4379")),
            remote_is_relay: true,
            relay_eps: vec![],
            player_ip: Some("198.51.100.9".parse().unwrap()),
            player_eps: &[ep("198.51.100.9:56607")],
            proven: &[],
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

    /// Relay mode B: Steam's remote is not a relay, the traffic runs
    /// through a relay endpoint the monitor attributed. A block that missed
    /// that endpoint did nothing.
    #[test]
    fn mode_b_blocks_the_attributed_relay_too() {
        let p = Paths {
            remote: Some(ep("198.51.100.9:51609")),
            remote_is_relay: false,
            relay_eps: vec![ep("205.196.6.148:4380")],
            player_ip: Some("198.51.100.9".parse().unwrap()),
            ..Default::default()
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

    /// A remote player's private LAN candidate (tried first on every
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
            ..Default::default()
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

    /// The relay endpoints in use while the blocked player was the only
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
        assert!(leftover_hint().contains("name=ds3sm-leave, name=ds3sm-leave-cmd)"));
    }

    /// The player's addresses never include a relay: not Steam's remote
    /// when it is one (by the detectors or by address), not a linked
    /// "player address" that is really a relay, and not a LAN address.
    #[test]
    fn own_hosts_never_include_a_relay() {
        let p = Paths {
            remote: Some(ep("155.133.230.36:4379")),
            remote_is_relay: false,
            relay_eps: vec![ep("205.196.6.148:4380")],
            player_ip: Some("205.196.6.148".parse().unwrap()),
            player_eps: &[ep("198.51.100.9:56607")],
            // A relay address among the proven ones gets no rule either.
            proven: &["155.133.230.36".parse().unwrap()],
        };
        assert_eq!(own_hosts(&p, valve), vec![Ipv4Addr::new(198, 51, 100, 9)]);
        // A remote the detectors call a relay, at an address no list knows.
        let p = Paths {
            remote: Some(ep("203.0.113.5:27015")),
            remote_is_relay: true,
            player_ip: Some("192.168.1.20".parse().unwrap()),
            ..Default::default()
        };
        assert!(own_hosts(&p, valve).is_empty());
        // The same address from two sources counts once.
        let p = Paths {
            remote: Some(ep("198.51.100.9:51609")),
            player_ip: Some("198.51.100.9".parse().unwrap()),
            ..Default::default()
        };
        assert_eq!(own_hosts(&p, valve).len(), 1);
        // Two own endpoints and a proven address on one address: once.
        let eps = [ep("198.51.100.9:1000"), ep("198.51.100.9:1002")];
        let proven = ["198.51.100.9".parse().unwrap()];
        let p = Paths {
            player_eps: &eps,
            proven: &proven,
            ..Default::default()
        };
        assert_eq!(own_hosts(&p, valve), vec![Ipv4Addr::new(198, 51, 100, 9)]);
    }

    /// The player on two addresses at once (its credential on both): a host
    /// rule for each, so a blocked player is cut on both.
    #[test]
    fn every_proven_address_gets_a_host_rule() {
        let p = Paths {
            remote: Some(ep("155.133.230.36:4379")),
            remote_is_relay: true,
            player_ip: Some("198.51.100.9".parse().unwrap()),
            proven: &[
                "198.51.100.9".parse().unwrap(),
                "203.0.113.20".parse().unwrap(),
            ],
            ..Default::default()
        };
        assert_eq!(
            targets(&p, valve, |_| false),
            vec![
                Target::Endpoint(ep("155.133.230.36:4379")),
                host("198.51.100.9"),
                host("203.0.113.20"),
            ]
        );
    }

    #[test]
    fn nothing_known_nothing_blocked() {
        assert!(targets(&Paths::default(), valve, |_| false).is_empty());
    }

    /// A relay endpoint on a LAN address (a misattributed local stream)
    /// never gets a rule, by port either.
    #[test]
    fn lan_endpoints_are_skipped_too() {
        let p = Paths {
            remote: Some(ep("192.168.1.1:4380")),
            remote_is_relay: true,
            relay_eps: vec![ep("10.0.0.5:4379"), ep("205.196.6.148:4380")],
            ..Default::default()
        };
        assert_eq!(
            targets(&p, valve, |_| false),
            vec![Target::Endpoint(ep("205.196.6.148:4380"))]
        );
    }

    /// Records calls; `fail` makes every add fail, `fail_remove` every
    /// remove. Also used by `leave.rs`.
    #[derive(Clone, Default)]
    pub(crate) struct Fake {
        pub(crate) log: Rc<RefCell<Vec<String>>>,
        pub(crate) fail: Rc<RefCell<bool>>,
        pub(crate) fail_remove: Rc<RefCell<bool>>,
    }
    impl Rules for Fake {
        fn add(&mut self, t: Target) -> anyhow::Result<()> {
            self.log.borrow_mut().push(format!("add {t}"));
            if *self.fail.borrow() {
                anyhow::bail!("denied")
            }
            Ok(())
        }
        fn remove(&mut self, t: Target) -> bool {
            self.log.borrow_mut().push(format!("remove {t}"));
            !*self.fail_remove.borrow()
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

    /// A failure is forgotten once it no longer delays a try, even for a
    /// target never wanted again.
    #[test]
    fn old_failures_are_dropped() {
        let fake = Fake::default();
        *fake.fail.borrow_mut() = true;
        let (mut e, _) = Enforcer::new(fake);
        let t0 = Instant::now();
        e.apply(SteamId(1), &[host("198.51.100.9")], t0);
        assert_eq!(e.failed.len(), 1);
        e.apply(SteamId(2), &[], t0 + RETRY / 2);
        assert_eq!(e.failed.len(), 1, "still waiting");
        e.apply(SteamId(2), &[], t0 + RETRY);
        assert!(e.failed.is_empty());
    }

    /// A host rule added while the household member wasn't connected goes
    /// as soon as that player (not blocked) uses the address; a rule nobody
    /// else uses stays, and the blocked owner's own use never counts.
    #[test]
    fn a_rule_another_player_now_uses_is_released() {
        let fake = Fake::default();
        let (mut e, _) = Enforcer::new(fake.clone());
        let blocked = SteamId(1);
        let home = host("198.51.100.9");
        let relay = Target::Endpoint(ep("155.133.230.36:4379"));
        e.apply(blocked, &[home, relay], Instant::now());
        // Nobody else: nothing goes (the owner itself is excluded by the
        // caller's check, modelled here as "only the owner uses it").
        assert!(e.release_in_use(|o, _| o != blocked).is_empty());
        assert_eq!(e.count(blocked), 2);
        // A friend connects from the same address.
        let gone = e.release_in_use(|_, t| t == home);
        assert_eq!(gone, vec![(blocked, home)]);
        assert_eq!(e.count(blocked), 1);
        assert!(
            fake.log
                .borrow()
                .contains(&"remove 198.51.100.9".to_string())
        );
    }

    /// A failed removal is retried every [`RETRY`], counted with the
    /// player's rules meanwhile, and given up after [`REMOVE_RETRIES`] tries
    /// (the sweep at exit removes it); a success ends the retries.
    #[test]
    fn a_failed_removal_is_retried() {
        let fake = Fake::default();
        let (mut e, _) = Enforcer::new(fake.clone());
        let id = SteamId(1);
        let t = host("198.51.100.9");
        e.apply(id, &[t], Instant::now());
        *fake.fail_remove.borrow_mut() = true;
        assert_eq!(e.release(id, true), vec![t]);
        assert_eq!(e.count(id), 1, "still in Windows");
        assert!(e.players().is_empty());
        let t0 = Instant::now();
        assert!(e.retry_removals(t0).is_empty(), "too early");
        let r = e.retry_removals(t0 + RETRY);
        assert!(r[0].error.is_some());
        *fake.fail_remove.borrow_mut() = false;
        assert!(e.retry_removals(t0 + RETRY + RETRY / 2).is_empty());
        let r = e.retry_removals(t0 + RETRY * 2);
        assert!(r[0].error.is_none());
        assert_eq!(e.count(id), 0);
        assert!(e.retry_removals(t0 + RETRY * 4).is_empty());
        // Failing every time: given up after the last retry.
        e.apply(id, &[t], Instant::now());
        *fake.fail_remove.borrow_mut() = true;
        e.release(id, true);
        let t0 = Instant::now();
        let tries: usize = (1..=REMOVE_RETRIES as u32 + 2)
            .map(|k| e.retry_removals(t0 + RETRY * k).len())
            .sum();
        assert_eq!(tries, REMOVE_RETRIES as usize);
        assert_eq!(e.count(id), 0);
        // Wanted again while owed: added afresh, no longer owed.
        e.apply(id, &[t], Instant::now());
        e.release(id, true);
        e.apply(id, &[t], Instant::now());
        assert_eq!(e.count(id), 1);
        assert!(e.retry_removals(Instant::now() + RETRY * 2).is_empty());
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
