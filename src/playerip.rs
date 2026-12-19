//! Which session each observed endpoint belongs to, from Steam's own report
//! and from packet metadata; a link is made only when exactly one player
//! fits. Output: at most one [`Link`] per Steam ID; an exact link always
//! replaces one that is not.
//!
//! A link is used only for the player's country, province/state and
//! distance; the address itself is never shown.

use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddrV4};

use crate::gturn::Cred;
use crate::model::SteamId;

/// How far a sighting may come before / after a relay episode start. In
/// one capture the sighting always came *before* Steam reported the relay
/// episode, by 2.4–5.5 s (the most for a
/// VPN player with a 510 ms ping); Steam is polled every 0.5 s.
pub const BEFORE_NS: i128 = 8_000_000_000;
pub const AFTER_NS: i128 = 3_000_000_000;
/// How old a sighting must be before it is judged. A competing sighting can
/// start up to `BEFORE_NS + AFTER_NS` later and needs time to show up (the
/// direct-stream rate check covers 5 s and ends 1.5 s back; ETW delivers
/// ~1 s late). Judging earlier could link on incomplete information.
pub const SETTLE_NS: i128 = BEFORE_NS + AFTER_NS + 14_000_000_000;

/// Whether a sighting at `seen` fits a relay episode starting at `start`.
fn fits(start: i128, seen: i128) -> bool {
    (-AFTER_NS..=BEFORE_NS).contains(&(start - seen))
}
/// How long starts, sightings and credentials are kept.
const HISTORY_NS: i128 = 15 * 60 * 1_000_000_000;

/// A credential answered within this long is still in use (Steam checks
/// about twice a second, 2.05 checks/s).
const CRED_LIVE_NS: i128 = 5_000_000_000;
/// With nothing new reported, [`Matcher::resolve`] does its full pass only
/// when a sighting settles, something expires, or this long has passed.
const RESOLVE_EVERY_NS: i128 = 5_000_000_000;
/// A credential learned from a relay endpoint this shortly before a second
/// player turned out to share that endpoint may be the newcomer's (in one run the
/// second session's checks started 3 s before Steam listed it).
const SHARE_GUARD_NS: i128 = 10_000_000_000;
/// An endpoint that carried a player's credential stays one of the player's
/// own endpoints this long after it was last heard (checks come about twice
/// a second per path).
pub const OWN_EP_LIVE_NS: i128 = 15_000_000_000;
/// At most this many own endpoints per player (the most recently heard).
pub const OWN_EP_MAX: usize = 8;
/// At most this many proven addresses per player (the most recently heard).
const PROVEN_ADDRS_MAX: usize = 4;
/// An address counts as proven a player's only while one of its credentials
/// was heard from it this recently (either way).
pub const PROVEN_LIVE_NS: i128 = 60_000_000_000;
/// Endpoints of a credential no player owns are kept this long after they
/// were last heard (an ended session's credentials lose their owner).
const UNOWNED_CRED_KEEP_NS: i128 = 60_000_000_000;

/// How a check naming one of this PC's credentials was seen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Heard {
    /// From the endpoint itself.
    Direct,
    /// Seen another way.
    Wrapped,
}

/// One of a player's own endpoints ([`Matcher::direct_endpoints`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct OwnEp {
    pub ep: SocketAddrV4,
    /// It carried one of the player's credentials itself. Otherwise it is
    /// the fallback: the newest direct sighting on the linked address, given
    /// only when no endpoint carried a credential and the caller asked for
    /// it (a relayed session). On an address two players share it can be
    /// the other player's stream, so the caller counts it only on an exact
    /// link, and never for a session that is not relayed.
    pub by_cred: bool,
}

/// When an endpoint was last heard with a credential, each way.
#[derive(Clone, Copy, Debug, Default)]
struct EpHeard {
    direct: Option<i128>,
    wrapped: Option<i128>,
}

impl EpHeard {
    /// The last time it was heard either way.
    fn last(&self) -> i128 {
        self.direct.max(self.wrapped).unwrap_or(i128::MIN)
    }
}

/// Where a player's address came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Source {
    /// Steam's own reported remote (direct path).
    Steam,
    /// Connectivity checks naming this PC's credential for the player's
    /// session (exact).
    Credential,
    /// An inbound-only stream at game rate (timing).
    Direct,
    /// Other packet metadata (timing).
    Wrapper,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::Steam => "steam",
            Source::Credential => "session_credential",
            Source::Direct => "direct_stream",
            Source::Wrapper => "relay_header",
        }
    }

    /// Exact sources need no timing.
    pub fn exact(self) -> bool {
        matches!(self, Source::Steam | Source::Credential)
    }
}

/// One new address seen at time `t_ns` (the stream's first packet).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sighting {
    pub ep: SocketAddrV4,
    pub t_ns: i128,
    pub source: Source,
}

/// A player's address, and how it was found (`source.exact()` tells whether
/// timing was involved).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Link {
    pub ip: Ipv4Addr,
    pub source: Source,
}

#[derive(Default)]
pub struct Matcher {
    starts: Vec<(SteamId, i128)>,
    sightings: Vec<Sighting>,
    seen: HashSet<(SocketAddrV4, Source)>,
    /// When each sighted address was last heard (a sighting, new or
    /// repeated): a timing link sighted once is still heard at a later
    /// relay start ([`Matcher::accounted_for`]). Kept [`BEFORE_NS`] longer
    /// than the starts, so its expiry never changes an answer.
    heard: HashMap<Ipv4Addr, i128>,
    /// Every address Steam reported, and each player's newest one (with time).
    steam_ips: HashSet<Ipv4Addr>,
    steam_latest: HashMap<SteamId, (Ipv4Addr, i128)>,
    /// This PC's credential per session → the player, from relay answers.
    cred_owner: HashMap<Cred, SteamId>,
    /// Credentials seen on endpoints of two different players: never trusted.
    cred_conflict: HashSet<Cred>,
    /// The endpoint whose checks name each credential (kept while it is
    /// heard, so a player checking from two addresses doesn't flip).
    cred_ep: HashMap<Cred, (SocketAddrV4, i128)>,
    /// Every endpoint whose checks named a credential, and when it was last
    /// heard each way ([`Heard`]).
    cred_eps: HashMap<(Cred, SocketAddrV4), EpHeard>,
    /// When each credential was last answered.
    cred_heard: HashMap<Cred, i128>,
    /// Credentials learned only from a relay endpoint's single reporter, and when.
    cred_by_endpoint: HashMap<Cred, i128>,
    links: HashMap<SteamId, Link>,
    /// When each link was made or last confirmed: an exact link's newest
    /// evidence, a timing link's resolve time. Compared with `ended` to tell
    /// whether a link belongs to the player's current session.
    linked_at: HashMap<SteamId, i128>,
    /// When each player's last session ended: endpoints seen up to then
    /// belonged to that session, not to the player's next one.
    ended: HashMap<SteamId, i128>,
    /// Something [`Matcher::resolve`] reads has changed since its last pass.
    dirty: bool,
    /// When the last pass's answer can next change without new input (a
    /// sighting settles or an entry expires); `None` before the first pass.
    next_due: Option<i128>,
}

impl Matcher {
    /// The player's session ended (Steam no longer lists it). Its link (the
    /// player's address) is kept, but endpoints seen so far stop counting as
    /// the player's direct stream: E6 counted the previous session's
    /// VPN exit for 2 s after a re-summon through another exit.
    /// Its credentials end with it: a check naming one later is not this
    /// player's (once 4 checks 8 min after a session ended were credited).
    pub fn session_ended(&mut self, id: SteamId, t_ns: i128) {
        self.dirty = true;
        self.ended.insert(id, t_ns);
        self.cred_owner.retain(|_, o| *o != id);
    }

    /// A relay answered a check naming `cred` at `t_ns`.
    pub fn cred_heard(&mut self, cred: Cred, t_ns: i128) {
        let e = self.cred_heard.entry(cred).or_insert(t_ns);
        *e = (*e).max(t_ns);
    }

    /// Whether `id` owns a credential other than `cred` that is still answered.
    pub fn has_other_live_cred(&self, id: SteamId, cred: &Cred, t_ns: i128) -> bool {
        self.cred_owner.iter().any(|(c, o)| {
            *o == id
                && c != cred
                && self
                    .cred_heard
                    .get(c)
                    .is_some_and(|h| t_ns - *h <= CRED_LIVE_NS)
        })
    }

    /// A relay's answer naming `cred` arrived on an endpoint Steam reports
    /// for `id` alone. Weaker than [`Self::relay_credential`]: another
    /// player's session may use the endpoint before Steam lists it, so a
    /// player that already has a live credential gets no second one this way.
    pub fn endpoint_credential(&mut self, id: SteamId, cred: Cred, t_ns: i128) {
        if self.cred_conflict.contains(&cred) {
            return;
        }
        self.dirty = true;
        match self.cred_owner.get(&cred) {
            Some(o) if *o == id => {}
            Some(_) => self.relay_credential(id, cred),
            None if self.has_other_live_cred(id, &cred, t_ns) => {}
            None => {
                self.cred_owner.insert(cred, id);
                self.cred_by_endpoint.insert(cred, t_ns);
            }
        }
    }

    /// Players `ids` were just found sharing one relay endpoint: credentials
    /// learned from an endpoint shortly before may belong to the newcomer.
    pub fn endpoint_shared(&mut self, ids: &[SteamId], t_ns: i128) {
        let recent: Vec<Cred> = self
            .cred_by_endpoint
            .iter()
            .filter(|(c, at)| {
                t_ns - **at <= SHARE_GUARD_NS
                    && self.cred_owner.get(*c).is_some_and(|o| ids.contains(o))
            })
            .map(|(c, _)| *c)
            .collect();
        self.dirty |= !recent.is_empty();
        for c in recent {
            self.cred_owner.remove(&c);
            self.cred_by_endpoint.remove(&c);
        }
    }

    /// The endpoints counted for `id`'s rates in its current session: those
    /// that carried one of its credentials within [`OWN_EP_LIVE_NS`] of
    /// `t_ns` (`by_cred`); when there is none and `fallback` is set, its
    /// newest direct sighting on its linked address instead. Sorted by
    /// endpoint, at most [`OWN_EP_MAX`] (the most recently heard).
    pub fn direct_endpoints(&self, id: SteamId, t_ns: i128, fallback: bool) -> Vec<OwnEp> {
        let since = self.ended.get(&id).copied().unwrap_or(i128::MIN);
        let mut newest: HashMap<SocketAddrV4, i128> = HashMap::new();
        for ((c, e), h) in &self.cred_eps {
            if let Some(d) = h.direct
                && self.cred_owner.get(c) == Some(&id)
                && d > since
                && t_ns - d <= OWN_EP_LIVE_NS
            {
                let n = newest.entry(*e).or_insert(d);
                *n = (*n).max(d);
            }
        }
        if newest.is_empty() {
            // The fallback, alone.
            let link = self.links.get(&id).filter(|_| fallback);
            return link
                .and_then(|l| {
                    self.sightings
                        .iter()
                        .filter(|s| {
                            s.source == Source::Direct && *s.ep.ip() == l.ip && s.t_ns > since
                        })
                        .max_by_key(|s| s.t_ns)
                })
                .map(|s| OwnEp {
                    ep: s.ep,
                    by_cred: false,
                })
                .into_iter()
                .collect();
        }
        newest_first(newest, OWN_EP_MAX)
            .into_iter()
            .map(|ep| OwnEp { ep, by_cred: true })
            .collect()
    }

    /// The addresses where a check naming one of `id`'s session credentials
    /// was seen within [`PROVEN_LIVE_NS`] of `t_ns`. Sorted, at most four (the
    /// most recently heard).
    pub fn proven_addrs(&self, id: SteamId, t_ns: i128) -> Vec<Ipv4Addr> {
        let since = self.ended.get(&id).copied().unwrap_or(i128::MIN);
        let mut newest: HashMap<Ipv4Addr, i128> = HashMap::new();
        for ((c, e), h) in &self.cred_eps {
            let t = h.last();
            if self.cred_owner.get(c) == Some(&id) && t > since && t_ns - t <= PROVEN_LIVE_NS {
                let n = newest.entry(*e.ip()).or_insert(t);
                *n = (*n).max(t);
            }
        }
        newest_first(newest, PROVEN_ADDRS_MAX)
    }

    /// A relayed player's relay episode started (it became relayed, or Steam
    /// moved it to another relay endpoint).
    pub fn relay_start(&mut self, id: SteamId, t_ns: i128) {
        self.dirty = true;
        self.starts.push((id, t_ns));
    }

    /// Steam reported `ip` (a public, non-relay address) for `id`.
    pub fn steam_reported(&mut self, id: SteamId, ip: Ipv4Addr, t_ns: i128) {
        self.dirty = true;
        self.steam_ips.insert(ip);
        self.steam_latest.insert(id, (ip, t_ns));
    }

    /// A relay's answer naming this PC's credential `cred` arrived on an
    /// endpoint Steam reports for `id` alone (the caller checks that no other
    /// live player reports the same endpoint).
    pub fn relay_credential(&mut self, id: SteamId, cred: Cred) {
        if self.cred_conflict.contains(&cred) {
            return;
        }
        self.dirty = true;
        match self.cred_owner.insert(cred, id) {
            Some(o) if o != id => {
                self.cred_owner.remove(&cred);
                self.cred_conflict.insert(cred);
            }
            _ => {}
        }
    }

    /// A check naming this PC's credential `cred` came from `ep`, seen as
    /// `how` says.
    /// Returns `true` the first time this endpoint is seen with it (either
    /// way). The credential keeps its endpoint while that one is still
    /// heard, so a player checking from two addresses at once doesn't flip
    /// its link every poll (once 200 links in 100 s); a port change on the
    /// same address moves at once.
    ///
    /// Called for every check (about two a second per player), so a repeat
    /// marks the next pass due only when its newer time can change the
    /// pass's answer (see [`Self::cred_refresh_matters`]).
    pub fn player_credential(
        &mut self,
        ep: SocketAddrV4,
        cred: Cred,
        how: Heard,
        t_ns: i128,
    ) -> bool {
        let new = !self.cred_eps.contains_key(&(cred, ep));
        let h = self.cred_eps.entry((cred, ep)).or_default();
        let old_last = h.last();
        let at = match how {
            Heard::Direct => &mut h.direct,
            Heard::Wrapped => &mut h.wrapped,
        };
        *at = Some(at.map_or(t_ns, |o| o.max(t_ns)));
        let new_last = h.last();
        let mut changed = new;
        let mut ep_times = None;
        match self.cred_ep.get(&cred).copied() {
            Some((e, t)) if e == ep => {
                self.cred_ep.insert(cred, (ep, t.max(t_ns)));
                ep_times = Some((t, t.max(t_ns)));
            }
            Some((e, t)) if e.ip() != ep.ip() && t_ns - t <= CRED_LIVE_NS => {}
            Some((_, t)) if t_ns < t => {}
            _ => {
                self.cred_ep.insert(cred, (ep, t_ns));
                changed = true;
            }
        }
        if !changed {
            changed = self.cred_refresh_matters(&cred, *ep.ip(), (old_last, new_last), ep_times);
        }
        self.dirty |= changed;
        new
    }

    /// Whether newer times for a known credential endpoint can change what
    /// [`Self::resolve`] finds; `heard` and `ep_times` are the endpoint's
    /// last-heard time and its credential's chosen-endpoint time, before
    /// and after. Only an owned credential counts there, in two places: the
    /// exact link takes the newest of the owner's credentials and Steam's
    /// report (a newer time can overtake another), and a relay start is
    /// accounted for by the owner's checks heard since shortly before it (a
    /// newer time can reach a start). Expiry needs nothing: a pass due at
    /// the older expiry finds the newer time.
    fn cred_refresh_matters(
        &self,
        cred: &Cred,
        ip: Ipv4Addr,
        heard: (i128, i128),
        ep_times: Option<(i128, i128)>,
    ) -> bool {
        let Some(&id) = self.cred_owner.get(cred) else {
            return false;
        };
        let overtakes = ep_times.is_some_and(|(old, new)| {
            new > old
                && self
                    .steam_latest
                    .get(&id)
                    .map(|&(_, t)| t)
                    .into_iter()
                    .chain(
                        self.cred_ep
                            .iter()
                            .filter(|(c, _)| *c != cred && self.cred_owner.get(*c) == Some(&id))
                            .map(|(_, &(_, t))| t),
                    )
                    .any(|t| old <= t && t <= new)
        });
        let reaches_start = heard.1 > heard.0
            && self.links.get(&id).is_some_and(|l| l.ip == ip)
            && self.starts.iter().any(|&(p, st)| {
                let from = st - BEFORE_NS;
                p == id && heard.0 < from && from <= heard.1
            });
        overtakes || reaches_start
    }

    /// Record a sighting; `false` if this endpoint was already seen this way.
    /// Either way its address is heard at `s.t_ns`; a repeat marks the next
    /// pass due only when that makes a linked player's relay start
    /// accounted for (it is called for every wrapped packet).
    pub fn sighting(&mut self, s: Sighting) -> bool {
        let ip = *s.ep.ip();
        let old = self.heard.get(&ip).copied();
        if old.is_none_or(|o| s.t_ns > o) {
            self.heard.insert(ip, s.t_ns);
            // Some start of a player linked to this address now has it heard
            // since shortly before, where it did not.
            let newly = |start: i128| {
                let from = start - BEFORE_NS;
                old.is_none_or(|o| o < from) && s.t_ns >= from
            };
            self.dirty |= self
                .links
                .iter()
                .any(|(id, l)| l.ip == ip && self.starts.iter().any(|(p, t)| p == id && newly(*t)));
        }
        if !self.seen.insert((s.ep, s.source)) {
            return false;
        }
        self.dirty = true;
        self.sightings.push(s);
        true
    }

    /// The player whose session uses this PC's credential `cred`, if known.
    pub fn owner_of(&self, cred: &Cred) -> Option<SteamId> {
        self.cred_owner.get(cred).copied()
    }

    pub fn link(&self, id: SteamId) -> Option<Link> {
        self.links.get(&id).copied()
    }

    /// The exact address for `id`, if any: the newest of Steam's report and
    /// a credential-linked endpoint.
    fn exact(&self, id: SteamId) -> Option<(Link, i128)> {
        let steam = self.steam_latest.get(&id).map(|&(ip, t)| {
            (
                Link {
                    ip,
                    source: Source::Steam,
                },
                t,
            )
        });
        let cred = self
            .cred_ep
            .iter()
            .filter(|(c, _)| self.cred_owner.get(*c) == Some(&id))
            .max_by_key(|(_, (_, t))| *t)
            .map(|(_, &(e, t))| {
                (
                    Link {
                        ip: *e.ip(),
                        source: Source::Credential,
                    },
                    t,
                )
            });
        [steam, cred].into_iter().flatten().max_by_key(|(_, t)| *t)
    }

    /// Whether `id`'s relay episode starting at `start` is accounted for by
    /// its current link: the link was made in the player's current session
    /// and that address is still being heard around the start (a sighting
    /// fitting it, the address heard in a sighting since shortly before,
    /// new or repeated, or the player's checks or Steam's report from it
    /// since shortly before). Such a player is no candidate for another
    /// address. A link from an earlier session, or an address no longer
    /// heard, says nothing about where the player is now.
    fn accounted_for(&self, id: SteamId, start: i128) -> bool {
        let Some(l) = self.links.get(&id) else {
            return false;
        };
        let since = self.ended.get(&id).copied().unwrap_or(i128::MIN);
        if self.linked_at.get(&id).is_none_or(|t| *t <= since) {
            return false;
        }
        let from = start - BEFORE_NS;
        self.sightings
            .iter()
            .any(|o| *o.ep.ip() == l.ip && fits(start, o.t_ns))
            || self.heard.get(&l.ip).is_some_and(|t| *t >= from)
            || self.cred_eps.iter().any(|((c, e), h)| {
                *e.ip() == l.ip && h.last() >= from && self.cred_owner.get(c) == Some(&id)
            })
            || self
                .steam_latest
                .get(&id)
                .is_some_and(|&(ip, t)| ip == l.ip && t >= from)
    }

    /// When the answer of a pass made at `now_ns` can next change with no
    /// new input: a sighting settles, or a start, sighting or credential
    /// entry expires (as `retain` below counts it, an unowned credential's
    /// entries after [`UNOWNED_CRED_KEEP_NS`]); at the latest
    /// [`RESOLVE_EVERY_NS`] from now.
    fn due_after(&self, now_ns: i128) -> i128 {
        let expires = |c: &Cred, t: i128| t + cred_keep_ns(&self.cred_owner, c) + 1;
        let settles = self
            .sightings
            .iter()
            .map(|s| s.t_ns + SETTLE_NS)
            .filter(|&d| d > now_ns);
        self.starts
            .iter()
            .map(|s| s.1 + HISTORY_NS + 1)
            .chain(self.sightings.iter().map(|s| s.t_ns + HISTORY_NS + 1))
            .chain(self.cred_ep.iter().map(|(c, (_, t))| expires(c, *t)))
            .chain(self.cred_eps.iter().map(|((c, _), h)| expires(c, h.last())))
            .chain(settles)
            .fold(now_ns + RESOLVE_EVERY_NS, i128::min)
    }

    /// Link what can be linked; returns the links made or changed.
    ///
    /// Called every poll, so a call with nothing new since the last pass,
    /// and before any sighting settles or entry expires, returns at once:
    /// a full pass would find the same state and make nothing.
    pub fn resolve(&mut self, now_ns: i128) -> Vec<(SteamId, Link)> {
        if !self.dirty && self.next_due.is_some_and(|d| now_ns < d) {
            return Vec::new();
        }
        let made = self.resolve_now(now_ns);
        self.dirty = false;
        self.next_due = Some(self.due_after(now_ns));
        made
    }

    fn resolve_now(&mut self, now_ns: i128) -> Vec<(SteamId, Link)> {
        self.starts.retain(|s| now_ns - s.1 <= HISTORY_NS);
        self.sightings.retain(|s| now_ns - s.t_ns <= HISTORY_NS);
        // Keep the duplicate filter as small as the history (an old stream
        // can't come back as new: the monitor only takes fresh streams).
        let live: HashSet<(SocketAddrV4, Source)> =
            self.sightings.iter().map(|s| (s.ep, s.source)).collect();
        self.seen.retain(|k| live.contains(k));
        // Past every start it could account for (those go after HISTORY_NS).
        self.heard
            .retain(|_, t| now_ns - *t <= HISTORY_NS + BEFORE_NS);
        // A credential no player owns (not yet, or its session ended) is
        // kept a minute, which bounds the entries an ended session leaves.
        let owner = &self.cred_owner;
        self.cred_ep
            .retain(|c, (_, t)| now_ns - *t <= cred_keep_ns(owner, c));
        self.cred_eps
            .retain(|(c, _), h| now_ns - h.last() <= cred_keep_ns(owner, c));
        self.cred_heard.retain(|_, t| now_ns - *t <= HISTORY_NS);
        self.cred_by_endpoint
            .retain(|c, _| self.cred_owner.contains_key(c));
        let mut made = Vec::new();
        // Exact links first.
        let ids: HashSet<SteamId> = self
            .steam_latest
            .keys()
            .chain(self.cred_owner.values())
            .copied()
            .collect();
        for id in ids {
            if let Some((l, t)) = self.exact(id) {
                if self.links.get(&id) != Some(&l) {
                    self.links.insert(id, l);
                    made.push((id, l));
                }
                self.linked_at.insert(id, t);
            }
        }
        // Then timing, until nothing changes. The linked addresses are
        // built once: a timing link only ever adds a player who had no link
        // (checked below), so the set grows by that link's address alone.
        let mut linked_ips: HashSet<Ipv4Addr> = self.links.values().map(|l| l.ip).collect();
        linked_ips.extend(&self.steam_ips);
        loop {
            let found = self.sightings.iter().find_map(|s| {
                if linked_ips.contains(s.ep.ip()) || now_ns - s.t_ns < SETTLE_NS {
                    return None;
                }
                let near = |t: i128| fits(t, s.t_ns);
                // Every player whose start fits, except those whose current
                // link accounts for that start. A player linked earlier who
                // came back from a new address still counts, so the match
                // is ambiguous rather than handed to someone else.
                let peers: HashSet<SteamId> = self
                    .starts
                    .iter()
                    .filter(|(id, t)| near(*t) && !self.accounted_for(*id, *t))
                    .map(|(id, _)| *id)
                    .collect();
                let [p] = peers.into_iter().collect::<Vec<_>>()[..] else {
                    return None;
                };
                // Timing never relinks a linked player (an exact link
                // replaces its link instead); when in doubt, link nothing.
                if self.links.contains_key(&p) {
                    return None;
                }
                // Every unlinked address near p's matching starts.
                let ips: HashSet<Ipv4Addr> = self
                    .starts
                    .iter()
                    .filter(|(id, t)| *id == p && near(*t))
                    .flat_map(|(_, t)| {
                        self.sightings
                            .iter()
                            .filter(move |o| fits(*t, o.t_ns))
                            .map(|o| *o.ep.ip())
                    })
                    .filter(|ip| !linked_ips.contains(ip))
                    .collect();
                (ips.len() == 1).then_some((
                    p,
                    Link {
                        ip: *s.ep.ip(),
                        source: s.source,
                    },
                ))
            });
            let Some((p, l)) = found else { break };
            linked_ips.insert(l.ip);
            self.links.insert(p, l);
            self.linked_at.insert(p, now_ns);
            made.push((p, l));
        }
        made
    }
}

/// How long a credential's endpoint entries are kept after they were last
/// heard: [`HISTORY_NS`] while a player owns the credential,
/// [`UNOWNED_CRED_KEEP_NS`] otherwise.
fn cred_keep_ns(owner: &HashMap<Cred, SteamId>, c: &Cred) -> i128 {
    if owner.contains_key(c) {
        HISTORY_NS
    } else {
        UNOWNED_CRED_KEEP_NS
    }
}

/// The keys of `newest` sorted, keeping at most `max` of the most recently
/// heard.
fn newest_first<K: Ord + Copy>(newest: HashMap<K, i128>, max: usize) -> Vec<K> {
    let mut v: Vec<(K, i128)> = newest.into_iter().collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    v.truncate(max);
    let mut keys: Vec<K> = v.into_iter().map(|(k, _)| k).collect();
    keys.sort();
    keys
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: i128 = 1_000_000_000;

    fn ep(last: u8, port: u16) -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, last), port)
    }
    fn ip(last: u8) -> Ipv4Addr {
        *ep(last, 0).ip()
    }
    fn see(m: &mut Matcher, last: u8, port: u16, t: i128, source: Source) {
        m.sighting(Sighting {
            ep: ep(last, port),
            t_ns: t * S,
            source,
        });
    }
    fn cred(c: u8) -> Cred {
        [c; 16]
    }
    /// The endpoints of [`Matcher::direct_endpoints`] alone.
    fn direct(m: &Matcher, id: u64, t: i128) -> Vec<SocketAddrV4> {
        m.direct_endpoints(SteamId(id), t, true)
            .into_iter()
            .map(|o| o.ep)
            .collect()
    }

    #[test]
    fn a_new_session_drops_the_old_direct_endpoint() {
        let mut m = Matcher::default();
        m.relay_start(SteamId(1), 100 * S);
        see(&mut m, 20, 16597, 99, Source::Direct);
        m.resolve(130 * S);
        // A sighting on the (timing) linked address, not by credential.
        assert_eq!(
            m.direct_endpoints(SteamId(1), 130 * S, true),
            vec![OwnEp {
                ep: ep(20, 16597),
                by_cred: false
            }]
        );
        // The session ends; the player's address is still known...
        m.session_ended(SteamId(1), 200 * S);
        assert_eq!(m.link(SteamId(1)).map(|l| l.ip), Some(ip(20)));
        // ...but the old stream no longer counts for the next session.
        assert!(direct(&m, 1, 200 * S).is_empty());
        // A fresh stream from the same address after the end counts again.
        see(&mut m, 20, 40000, 210, Source::Direct);
        assert_eq!(direct(&m, 1, 210 * S), vec![ep(20, 40000)]);
    }

    #[test]
    fn one_relayed_player_and_one_stream_link_by_timing() {
        let mut m = Matcher::default();
        m.relay_start(SteamId(1), 100 * S);
        see(&mut m, 20, 16597, 99, Source::Direct);
        // Not judged before it has settled (a competitor could still appear).
        assert!(m.resolve(110 * S).is_empty());
        let made = m.resolve(130 * S);
        assert_eq!(made.len(), 1);
        let l = m.link(SteamId(1)).unwrap();
        assert_eq!((l.ip, l.source), (ip(20), Source::Direct));
        assert!(!l.source.exact());
        assert_eq!(direct(&m, 1, 130 * S), vec![ep(20, 16597)]);
        // Nothing new the second time.
        assert!(m.resolve(131 * S).is_empty());
    }

    /// A VPN player seen in a run: its sighting came 5.5 s before Steam
    /// reported the relay. A sighting after the start fits only briefly.
    #[test]
    fn the_window_is_wider_before_the_start_than_after() {
        let mut m = Matcher::default();
        m.relay_start(SteamId(1), 2022 * S + S / 2);
        see(&mut m, 50, 28694, 2017, Source::Wrapper);
        assert_eq!(m.resolve(2050 * S).len(), 1);
        assert!(fits(10 * S, 3 * S) && fits(10 * S, 13 * S));
        assert!(!fits(10 * S, S) && !fits(10 * S, 14 * S));
    }

    #[test]
    fn far_apart_or_ambiguous_does_not_link() {
        let mut m = Matcher::default();
        m.relay_start(SteamId(1), 100 * S);
        see(&mut m, 20, 1, 120, Source::Direct);
        assert!(m.resolve(200 * S).is_empty());
        // Two players start together, one stream: can't tell whose.
        let mut m = Matcher::default();
        m.relay_start(SteamId(1), 100 * S);
        m.relay_start(SteamId(2), 101 * S);
        see(&mut m, 20, 1, 100, Source::Direct);
        assert!(m.resolve(130 * S).is_empty());
        // One player, two addresses at once: can't tell which.
        let mut m = Matcher::default();
        m.relay_start(SteamId(1), 100 * S);
        see(&mut m, 20, 1, 100, Source::Direct);
        see(&mut m, 21, 1, 101, Source::Wrapper);
        assert!(m.resolve(130 * S).is_empty());
    }

    /// Seen in a run (t ≈ 2990 s): two players start relay episodes together, and
    /// two sightings appear. A later relay change of one player coincides
    /// with a sighting's port change, which links it; the
    /// other player then links by elimination.
    #[test]
    fn a_later_port_change_settles_both_by_elimination() {
        let mut m = Matcher::default();
        m.relay_start(SteamId(1), 2993 * S);
        m.relay_start(SteamId(2), 2993 * S);
        see(&mut m, 30, 53528, 2992, Source::Direct);
        see(&mut m, 31, 51385, 2989, Source::Wrapper);
        assert!(m.resolve(3020 * S).is_empty());
        m.relay_start(SteamId(1), 3128 * S);
        see(&mut m, 31, 56234, 3127, Source::Wrapper);
        let made = m.resolve(3160 * S);
        assert_eq!(made.len(), 2);
        assert_eq!(m.link(SteamId(1)).map(|l| l.ip), Some(ip(31)));
        assert_eq!(m.link(SteamId(2)).map(|l| l.ip), Some(ip(30)));
        assert_eq!(m.link(SteamId(2)).map(|l| l.source), Some(Source::Direct));
        assert!(direct(&m, 1, 3160 * S).is_empty(), "wrapped, not direct");
    }

    /// Seen in a run (t ≈ 2804 s): two players started 3 s apart, too close for
    /// timing. Their credentials link both at once, with no settling delay.
    #[test]
    fn credentials_link_exactly_where_timing_cannot() {
        let mut m = Matcher::default();
        m.relay_start(SteamId(1), 2804 * S);
        m.relay_start(SteamId(2), 2807 * S);
        see(&mut m, 40, 27016, 2801, Source::Direct);
        see(&mut m, 41, 56844, 2804, Source::Direct);
        m.relay_credential(SteamId(1), cred(1));
        m.relay_credential(SteamId(2), cred(2));
        assert!(m.player_credential(ep(40, 27016), cred(1), Heard::Direct, 2801 * S));
        assert!(m.player_credential(ep(41, 56844), cred(2), Heard::Direct, 2804 * S));
        assert!(
            !m.player_credential(ep(41, 56844), cred(2), Heard::Direct, 2805 * S),
            "known"
        );
        let made = m.resolve(2808 * S);
        assert_eq!(made.len(), 2);
        let l = m.link(SteamId(2)).unwrap();
        assert_eq!((l.ip, l.source), (ip(41), Source::Credential));
        assert!(l.source.exact());
        // Its credential's endpoint (also its sighting): exact by itself.
        assert_eq!(
            m.direct_endpoints(SteamId(2), 2808 * S, true),
            vec![OwnEp {
                ep: ep(41, 56844),
                by_cred: true
            }]
        );
    }

    /// Seen in a run: a second player's session used a relay endpoint 3 s before Steam
    /// listed it, while the first player was its only reporter. The first
    /// player's own credential was still answering, so the newcomer's
    /// credential must not become the first player's.
    #[test]
    fn a_second_live_credential_on_one_endpoint_is_not_taken() {
        let mut m = Matcher::default();
        m.endpoint_credential(SteamId(1), cred(1), 100 * S);
        m.cred_heard(cred(1), 104 * S);
        m.endpoint_credential(SteamId(1), cred(2), 105 * S);
        assert_eq!(m.owner_of(&cred(1)), Some(SteamId(1)));
        assert_eq!(m.owner_of(&cred(2)), None);
        assert!(m.has_other_live_cred(SteamId(1), &cred(2), 105 * S));
        // Once the first credential has gone quiet, a new one is a renewal.
        m.endpoint_credential(SteamId(1), cred(2), 120 * S);
        assert_eq!(m.owner_of(&cred(2)), Some(SteamId(1)));
    }

    #[test]
    fn sharing_revokes_credentials_learned_just_before() {
        let mut m = Matcher::default();
        m.endpoint_credential(SteamId(1), cred(1), 100 * S);
        m.endpoint_credential(SteamId(1), cred(2), 200 * S);
        m.endpoint_shared(&[SteamId(1), SteamId(2)], 203 * S);
        assert_eq!(m.owner_of(&cred(1)), Some(SteamId(1)), "long held");
        assert_eq!(m.owner_of(&cred(2)), None, "may be the newcomer's");
        // An exact source still names it later.
        m.relay_credential(SteamId(2), cred(2));
        assert_eq!(m.owner_of(&cred(2)), Some(SteamId(2)));
    }

    #[test]
    fn credentials_end_with_the_session() {
        let mut m = Matcher::default();
        m.relay_credential(SteamId(1), cred(1));
        m.session_ended(SteamId(1), 50 * S);
        assert_eq!(m.owner_of(&cred(1)), None);
    }

    /// Seen in a run: one player's checks came from two addresses at once; the link
    /// flipped every poll. It stays on the first while that one is heard,
    /// and both endpoints are known as the player's.
    #[test]
    fn checks_from_two_addresses_do_not_flip_the_link() {
        let mut m = Matcher::default();
        m.relay_credential(SteamId(1), cred(1));
        for i in 0..20 {
            m.player_credential(ep(40, 64374), cred(1), Heard::Direct, (100 + i) * S);
            m.player_credential(ep(41, 64372), cred(1), Heard::Direct, (100 + i) * S + S / 2);
            m.resolve((100 + i) * S + S / 2);
            assert_eq!(m.link(SteamId(1)).map(|l| l.ip), Some(ip(40)));
        }
        assert_eq!(
            direct(&m, 1, 119 * S + S / 2),
            vec![ep(40, 64374), ep(41, 64372)]
        );
        assert_eq!(m.proven_addrs(SteamId(1), 120 * S), vec![ip(40), ip(41)]);
        // The first address goes quiet: the link moves.
        m.player_credential(ep(41, 64372), cred(1), Heard::Direct, 130 * S);
        m.resolve(130 * S);
        assert_eq!(m.link(SteamId(1)).map(|l| l.ip), Some(ip(41)));
    }

    /// A player's checks come about twice a second: a repeat that changes
    /// nothing the pass reads leaves it skipped; a new endpoint, a moved
    /// one, or a newer time that overtakes Steam's report marks it due.
    #[test]
    fn repeated_checks_mark_the_pass_due_only_when_they_matter() {
        let mut m = Matcher::default();
        m.relay_credential(SteamId(1), cred(1));
        m.player_credential(ep(40, 7), cred(1), Heard::Direct, 100 * S);
        assert!(m.dirty, "a new endpoint");
        assert_eq!(m.resolve(100 * S).len(), 1);
        assert!(!m.dirty);
        for i in 1..10 {
            m.player_credential(ep(40, 7), cred(1), Heard::Direct, 100 * S + i * S / 2);
            assert!(!m.dirty, "repeat {i}");
            assert!(m.resolve(100 * S + i * S / 2).is_empty());
        }
        // Heard the other way too: the same endpoint, nothing new.
        m.player_credential(ep(40, 7), cred(1), Heard::Wrapped, 105 * S);
        assert!(!m.dirty);
        // Steam reports another address, then the checks go on: the next
        // check's newer time overtakes the report, and the link moves back.
        m.steam_reported(SteamId(1), ip(42), 106 * S);
        assert_eq!(m.resolve(106 * S).len(), 1);
        assert_eq!(m.link(SteamId(1)).map(|l| l.ip), Some(ip(42)));
        m.player_credential(ep(40, 7), cred(1), Heard::Direct, 107 * S);
        assert!(m.dirty, "overtakes Steam's report");
        assert_eq!(m.resolve(107 * S).len(), 1);
        assert_eq!(m.link(SteamId(1)).map(|l| l.ip), Some(ip(40)));
        // A port change on the same address moves the endpoint at once.
        m.player_credential(ep(40, 8), cred(1), Heard::Direct, 108 * S);
        assert!(m.dirty);
        // A relay start the checks reach only now: due again.
        m.resolve(108 * S);
        m.relay_start(SteamId(1), 120 * S);
        m.resolve(120 * S);
        m.player_credential(ep(40, 8), cred(1), Heard::Direct, 112 * S);
        assert!(m.dirty, "reaches the start's 8 s before");
        // An unowned credential's repeats never do.
        m.resolve(121 * S);
        m.player_credential(ep(43, 1), cred(5), Heard::Direct, 121 * S);
        m.resolve(121 * S);
        m.player_credential(ep(43, 1), cred(5), Heard::Direct, 122 * S);
        assert!(!m.dirty);
    }

    #[test]
    fn a_credential_on_two_players_endpoints_is_never_trusted() {
        let mut m = Matcher::default();
        m.relay_credential(SteamId(1), cred(1));
        m.relay_credential(SteamId(2), cred(1));
        m.relay_credential(SteamId(1), cred(1));
        m.player_credential(ep(40, 1), cred(1), Heard::Direct, 10 * S);
        assert!(m.resolve(20 * S).is_empty());
        // A player's check with no relay answer to match links nothing either.
        m.player_credential(ep(41, 1), cred(9), Heard::Direct, 10 * S);
        assert!(m.resolve(21 * S).is_empty());
    }

    #[test]
    fn exact_links_replace_timing_and_the_newest_exact_source_wins() {
        let mut m = Matcher::default();
        m.relay_start(SteamId(1), 100 * S);
        see(&mut m, 20, 1, 100, Source::Direct);
        m.resolve(125 * S);
        assert_eq!(m.link(SteamId(1)).map(|l| l.source), Some(Source::Direct));
        // Steam reports the player's address while direct.
        m.steam_reported(SteamId(1), ip(40), 200 * S);
        assert_eq!(m.resolve(200 * S).len(), 1);
        assert_eq!(m.link(SteamId(1)).map(|l| l.ip), Some(ip(40)));
        // Later relayed again, from a new address seen by credential: newer wins.
        m.relay_credential(SteamId(1), cred(1));
        m.player_credential(ep(41, 7), cred(1), Heard::Direct, 300 * S);
        assert_eq!(m.resolve(300 * S).len(), 1);
        assert_eq!(
            m.link(SteamId(1)),
            Some(Link {
                ip: ip(41),
                source: Source::Credential
            })
        );
        // And when Steam reports again later, Steam's (newer) report wins.
        m.steam_reported(SteamId(1), ip(42), 400 * S);
        m.resolve(400 * S);
        assert_eq!(m.link(SteamId(1)).map(|l| l.ip), Some(ip(42)));
        assert!(m.resolve(401 * S).is_empty(), "stable");
        // A stream from a Steam-reported address can't link to anyone else.
        m.relay_start(SteamId(2), 500 * S);
        see(&mut m, 40, 9, 500, Source::Direct);
        m.resolve(525 * S);
        assert_eq!(m.link(SteamId(2)), None);
    }

    /// A player linked in an earlier session comes back from a new address,
    /// together with an unlinked player: the new address could be either's,
    /// so it goes to neither (it used to go to the unlinked one).
    #[test]
    fn a_returning_linked_player_still_counts_as_a_candidate() {
        let mut m = Matcher::default();
        m.relay_start(SteamId(1), 100 * S);
        see(&mut m, 20, 1, 99, Source::Direct);
        m.resolve(130 * S);
        assert_eq!(m.link(SteamId(1)).map(|l| l.ip), Some(ip(20)));
        m.session_ended(SteamId(1), 200 * S);
        // Both start relay episodes; one new address appears.
        m.relay_start(SteamId(1), 300 * S);
        m.relay_start(SteamId(2), 301 * S);
        see(&mut m, 21, 1, 299, Source::Direct);
        assert!(m.resolve(330 * S).is_empty());
        assert_eq!(m.link(SteamId(2)), None);
        assert_eq!(m.link(SteamId(1)).map(|l| l.ip), Some(ip(20)), "kept");
        // Alone, the returning player isn't relinked by timing either.
        let mut m = Matcher::default();
        m.relay_start(SteamId(1), 100 * S);
        see(&mut m, 20, 1, 99, Source::Direct);
        m.resolve(130 * S);
        m.session_ended(SteamId(1), 200 * S);
        m.relay_start(SteamId(1), 300 * S);
        see(&mut m, 21, 1, 299, Source::Direct);
        assert!(m.resolve(330 * S).is_empty());
        assert_eq!(m.link(SteamId(1)).map(|l| l.ip), Some(ip(20)));
    }

    /// A player linked in its current session whose linked address is still
    /// heard (its checks) doesn't make another player's new address
    /// ambiguous.
    #[test]
    fn a_current_link_still_heard_is_no_candidate() {
        let mut m = Matcher::default();
        m.relay_credential(SteamId(1), cred(1));
        m.player_credential(ep(20, 7), cred(1), Heard::Direct, 100 * S);
        m.relay_start(SteamId(1), 100 * S);
        m.relay_start(SteamId(2), 102 * S);
        see(&mut m, 21, 1, 101, Source::Direct);
        m.player_credential(ep(20, 7), cred(1), Heard::Direct, 120 * S);
        m.resolve(130 * S);
        assert_eq!(m.link(SteamId(1)).map(|l| l.ip), Some(ip(20)));
        assert_eq!(
            m.link(SteamId(2)),
            Some(Link {
                ip: ip(21),
                source: Source::Direct
            })
        );
        // Had the player's checks gone quiet before its start, it would
        // still count, and nothing would link.
        let mut m = Matcher::default();
        m.relay_credential(SteamId(1), cred(1));
        m.player_credential(ep(20, 7), cred(1), Heard::Direct, 50 * S);
        m.relay_start(SteamId(1), 100 * S);
        m.relay_start(SteamId(2), 102 * S);
        see(&mut m, 21, 1, 101, Source::Direct);
        m.resolve(130 * S);
        assert_eq!(m.link(SteamId(2)), None);
    }

    /// A player linked by timing in its current session (wrapped only: no
    /// checks, no Steam report) whose address is still heard, a repeat of
    /// its one sighting, when Steam moves it to another relay endpoint, is
    /// no candidate for a newcomer's address. The repeat that makes it so
    /// marks the next pass due.
    #[test]
    fn a_timing_link_still_heard_is_no_candidate_at_a_later_start() {
        let mut m = Matcher::default();
        m.relay_start(SteamId(1), 100 * S);
        see(&mut m, 20, 1, 99, Source::Wrapper);
        m.resolve(130 * S);
        assert_eq!(m.link(SteamId(1)).map(|l| l.ip), Some(ip(20)));
        // Player 1 moves to another relay endpoint, player 2 starts and a
        // new address appears; player 1's wrapped packets have not come
        // since 150 s.
        see(&mut m, 20, 1, 150, Source::Wrapper);
        m.relay_start(SteamId(1), 300 * S);
        m.relay_start(SteamId(2), 301 * S);
        see(&mut m, 21, 1, 300, Source::Wrapper);
        assert!(m.resolve(326 * S).is_empty(), "player 1 still counts");
        // Its packets again (a repeat): accounted for, the pass due at once.
        see(&mut m, 20, 1, 326, Source::Wrapper);
        assert!(m.dirty);
        assert_eq!(
            m.resolve(326 * S + S / 2),
            [(
                SteamId(2),
                Link {
                    ip: ip(21),
                    source: Source::Wrapper
                }
            )]
        );
        assert_eq!(m.link(SteamId(1)).map(|l| l.ip), Some(ip(20)));
        // Further repeats change nothing and mark nothing.
        see(&mut m, 20, 1, 327, Source::Wrapper);
        assert!(!m.dirty);
        // Unheard since shortly before the start, as before: nothing links.
        let mut m = Matcher::default();
        m.relay_start(SteamId(1), 100 * S);
        see(&mut m, 20, 1, 99, Source::Wrapper);
        m.resolve(130 * S);
        see(&mut m, 20, 1, 150, Source::Wrapper);
        m.relay_start(SteamId(1), 300 * S);
        m.relay_start(SteamId(2), 301 * S);
        see(&mut m, 21, 1, 300, Source::Wrapper);
        assert!(m.resolve(400 * S).is_empty());
        assert_eq!(m.link(SteamId(2)), None);
    }

    /// Calls with nothing new return early, and give exactly what a full
    /// pass would: a sighting is still judged the moment it settles, and
    /// history still expires on time.
    #[test]
    fn idle_calls_skip_the_pass_without_changing_results() {
        let mut m = Matcher::default();
        m.relay_start(SteamId(1), 100 * S);
        see(&mut m, 20, 1, 99, Source::Direct);
        assert!(m.resolve(100 * S).is_empty());
        let settle = 99 * S + SETTLE_NS;
        assert!(m.next_due.is_some_and(|d| d <= settle));
        // Polls every 0.5 s: nothing until it settles, then the link.
        let mut t = 100 * S;
        let mut got = None;
        while t <= settle {
            let made = m.resolve(t);
            if !made.is_empty() {
                got = Some((t, made));
            }
            t += S / 2;
        }
        let (at, made) = got.expect("linked once settled");
        assert_eq!(at, settle);
        assert_eq!(made[0].0, SteamId(1));
        // Expiry is due on time too: the start and sighting are gone 15 min on.
        let gone = 99 * S + HISTORY_NS + 1;
        m.resolve(gone - 1);
        assert_eq!(m.sightings.len(), 1);
        m.resolve(gone);
        assert!(m.sightings.is_empty());
    }

    #[test]
    fn duplicate_sightings_are_ignored_and_history_expires() {
        let mut m = Matcher::default();
        assert!(m.sighting(Sighting {
            ep: ep(20, 1),
            t_ns: 0,
            source: Source::Direct
        }));
        assert!(!m.sighting(Sighting {
            ep: ep(20, 1),
            t_ns: S,
            source: Source::Direct
        }));
        m.relay_start(SteamId(1), 0);
        // 20 minutes later the old start and sighting are gone.
        assert!(m.resolve(20 * 60 * S).is_empty());
        assert_eq!(m.link(SteamId(1)), None);
    }

    fn heard(m: &mut Matcher, last: u8, port: u16, c: u8, how: Heard, t: i128) -> bool {
        m.player_credential(ep(last, port), cred(c), how, t)
    }

    /// A player whose checks are seen another way with two, then three ports
    /// of one address in turn: none is a direct endpoint, the address counts.
    #[test]
    fn alternating_header_ports_are_no_direct_endpoints() {
        let mut m = Matcher::default();
        m.relay_credential(SteamId(1), cred(1));
        for i in 0..20 {
            let port = if i < 10 {
                50000 + (i % 2) as u16 * 2
            } else {
                50000 + (i % 3) as u16 * 2
            };
            heard(&mut m, 40, port, 1, Heard::Wrapped, 100 * S + i * S / 2);
            m.resolve(100 * S + i * S / 2);
            assert!(
                m.direct_endpoints(SteamId(1), 100 * S + i * S / 2, true)
                    .is_empty()
            );
        }
        assert_eq!(m.proven_addrs(SteamId(1), 110 * S), vec![ip(40)]);
        assert_eq!(m.link(SteamId(1)).map(|l| l.ip), Some(ip(40)));
    }

    #[test]
    fn direct_endpoints_age_out_and_return() {
        let mut m = Matcher::default();
        m.relay_credential(SteamId(1), cred(1));
        assert!(heard(&mut m, 40, 1000, 1, Heard::Direct, 100 * S));
        assert!(heard(&mut m, 40, 1002, 1, Heard::Direct, 101 * S));
        assert_eq!(direct(&m, 1, 102 * S), vec![ep(40, 1000), ep(40, 1002)]);
        // Only the second is still heard.
        heard(&mut m, 40, 1002, 1, Heard::Direct, 110 * S);
        assert_eq!(
            direct(&m, 1, 100 * S + OWN_EP_LIVE_NS),
            vec![ep(40, 1000), ep(40, 1002)]
        );
        assert_eq!(
            direct(&m, 1, 100 * S + OWN_EP_LIVE_NS + 1),
            vec![ep(40, 1002)]
        );
        // The first is heard again: back, and not new.
        assert!(!heard(&mut m, 40, 1000, 1, Heard::Direct, 120 * S));
        assert_eq!(direct(&m, 1, 120 * S), vec![ep(40, 1000), ep(40, 1002)]);
    }

    #[test]
    fn an_endpoint_heard_both_ways_is_one_direct_endpoint() {
        let mut m = Matcher::default();
        m.relay_credential(SteamId(1), cred(1));
        assert!(heard(&mut m, 40, 1000, 1, Heard::Wrapped, 100 * S));
        assert!(!heard(&mut m, 40, 1000, 1, Heard::Direct, 101 * S), "known");
        heard(&mut m, 40, 1000, 1, Heard::Wrapped, 102 * S);
        assert_eq!(direct(&m, 1, 103 * S), vec![ep(40, 1000)]);
        assert_eq!(m.proven_addrs(SteamId(1), 103 * S), vec![ip(40)]);
        // Its direct check ages out though the others keep coming.
        heard(&mut m, 40, 1000, 1, Heard::Wrapped, 120 * S);
        assert!(m.direct_endpoints(SteamId(1), 120 * S, true).is_empty());
    }

    #[test]
    fn the_cap_keeps_the_newest_direct_endpoints() {
        let mut m = Matcher::default();
        m.relay_credential(SteamId(1), cred(1));
        let n = OWN_EP_MAX as u16 + 3;
        for p in 0..n {
            heard(
                &mut m,
                40,
                1000 + p,
                1,
                Heard::Direct,
                100 * S + i128::from(p),
            );
        }
        let want: Vec<SocketAddrV4> = (3..n).map(|p| ep(40, 1000 + p)).collect();
        assert_eq!(direct(&m, 1, 101 * S), want);
    }

    /// The direct sighting on the linked address is a fallback: given only
    /// when no endpoint carried a credential and the caller asks for it,
    /// and marked as not by credential, so the caller can ask for an exact
    /// link before counting it.
    #[test]
    fn the_sighting_is_only_a_fallback() {
        let mut m = Matcher::default();
        m.relay_credential(SteamId(1), cred(1));
        heard(&mut m, 40, 1000, 1, Heard::Direct, 100 * S);
        see(&mut m, 40, 2000, 100, Source::Direct);
        m.resolve(100 * S);
        // A credential endpoint: the sighting is not added beside it.
        assert_eq!(
            m.direct_endpoints(SteamId(1), 101 * S, true),
            vec![OwnEp {
                ep: ep(40, 1000),
                by_cred: true
            }]
        );
        // Its credential's checks age out: the sighting stands in...
        assert_eq!(
            m.direct_endpoints(SteamId(1), 120 * S, true),
            vec![OwnEp {
                ep: ep(40, 2000),
                by_cred: false
            }]
        );
        // ...only when the caller asks for it (a relayed session).
        assert!(m.direct_endpoints(SteamId(1), 120 * S, false).is_empty());
        // A credential endpoint is given either way.
        heard(&mut m, 40, 1000, 1, Heard::Direct, 121 * S);
        assert_eq!(
            m.direct_endpoints(SteamId(1), 121 * S, false),
            vec![OwnEp {
                ep: ep(40, 1000),
                by_cred: true
            }]
        );
    }

    /// An address stays proven only while one of the player's credentials
    /// is heard from it within [`PROVEN_LIVE_NS`], either way.
    #[test]
    fn a_proven_address_goes_stale() {
        let mut m = Matcher::default();
        m.relay_credential(SteamId(1), cred(1));
        heard(&mut m, 40, 1000, 1, Heard::Direct, 100 * S);
        heard(&mut m, 41, 1000, 1, Heard::Wrapped, 130 * S);
        assert_eq!(
            m.proven_addrs(SteamId(1), 100 * S + PROVEN_LIVE_NS),
            vec![ip(40), ip(41)]
        );
        assert_eq!(
            m.proven_addrs(SteamId(1), 100 * S + PROVEN_LIVE_NS + 1),
            vec![ip(41)]
        );
        assert!(
            m.proven_addrs(SteamId(1), 130 * S + PROVEN_LIVE_NS + 1)
                .is_empty()
        );
        // Heard again (wrapped this time): proven again.
        heard(&mut m, 40, 1000, 1, Heard::Wrapped, 200 * S);
        assert_eq!(m.proven_addrs(SteamId(1), 200 * S), vec![ip(40)]);
    }

    /// The dual-address player: one credential's checks from two unrelated
    /// addresses at once. Both count; the link stays on the first.
    #[test]
    fn a_credential_on_two_addresses_proves_both() {
        let mut m = Matcher::default();
        m.relay_credential(SteamId(1), cred(1));
        heard(&mut m, 40, 1000, 1, Heard::Wrapped, 100 * S);
        heard(&mut m, 41, 2000, 1, Heard::Wrapped, 100 * S + S / 2);
        m.resolve(101 * S);
        assert_eq!(m.proven_addrs(SteamId(1), 101 * S), vec![ip(40), ip(41)]);
        assert_eq!(m.link(SteamId(1)).map(|l| l.ip), Some(ip(40)));
        assert!(m.direct_endpoints(SteamId(1), 101 * S, true).is_empty());
    }

    #[test]
    fn nothing_before_the_end_in_conflict_or_unowned() {
        let mut m = Matcher::default();
        m.relay_credential(SteamId(1), cred(1));
        heard(&mut m, 40, 1000, 1, Heard::Direct, 100 * S);
        m.session_ended(SteamId(1), 101 * S);
        // The next session's credential; the old check is from before the end.
        m.relay_credential(SteamId(1), cred(1));
        assert!(m.direct_endpoints(SteamId(1), 102 * S, true).is_empty());
        assert!(m.proven_addrs(SteamId(1), 102 * S).is_empty());
        heard(&mut m, 40, 1002, 1, Heard::Direct, 103 * S);
        assert_eq!(direct(&m, 1, 103 * S), vec![ep(40, 1002)]);
        // A credential named on two players' endpoints, and one with no owner.
        let mut m = Matcher::default();
        m.relay_credential(SteamId(1), cred(1));
        m.relay_credential(SteamId(2), cred(1));
        heard(&mut m, 40, 1000, 1, Heard::Direct, 100 * S);
        heard(&mut m, 41, 1000, 9, Heard::Direct, 100 * S);
        for id in [SteamId(1), SteamId(2)] {
            assert!(m.direct_endpoints(id, 100 * S, true).is_empty());
            assert!(m.proven_addrs(id, 100 * S).is_empty());
        }
    }

    /// An unowned credential's entries go after a minute (an ended
    /// session's too); an owned one's stay for the full history.
    #[test]
    fn unowned_credentials_age_out_after_a_minute() {
        let mut m = Matcher::default();
        m.relay_credential(SteamId(1), cred(1));
        heard(&mut m, 40, 1000, 1, Heard::Direct, 100 * S);
        heard(&mut m, 41, 1000, 9, Heard::Wrapped, 100 * S);
        let after = 100 * S + UNOWNED_CRED_KEEP_NS;
        m.resolve(after);
        assert_eq!(m.cred_eps.len(), 2);
        assert!(m.next_due.is_some_and(|d| d <= after + 1));
        m.resolve(after + 1);
        assert_eq!(m.cred_eps.len(), 1, "unowned gone");
        assert!(!m.cred_ep.contains_key(&cred(9)));
        assert_eq!(
            m.proven_addrs(SteamId(1), 100 * S + PROVEN_LIVE_NS),
            vec![ip(40)],
            "owned kept"
        );
        // Heard again, then its session ends: now unowned, it goes a
        // minute after it was last heard.
        heard(&mut m, 40, 1000, 1, Heard::Direct, 165 * S);
        m.session_ended(SteamId(1), 170 * S);
        m.resolve(170 * S);
        m.resolve(165 * S + UNOWNED_CRED_KEEP_NS);
        assert_eq!(m.cred_eps.len(), 1);
        m.resolve(165 * S + UNOWNED_CRED_KEEP_NS + 1);
        assert!(m.cred_eps.is_empty());
        assert!(m.cred_ep.is_empty());
    }
}
