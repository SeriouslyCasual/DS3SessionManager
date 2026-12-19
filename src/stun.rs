//! Turns observed UDP packets into round-trip-time (RTT) samples.
//!
//! # The networking idea
//!
//! Players behind home routers (NATs) can't simply connect to each other.
//! Steam's legacy P2P interface repeatedly sends small **STUN** "binding
//! request" packets and receives "binding response" packets, in the classic
//! RFC 3489 format (no magic cookie, a 128-bit transaction ID), one check
//! about every 487 ms (median; 464–515 ms). These connectivity checks keep
//! running for the whole session to keep the NAT's port mapping open. So the
//! game constantly produces request/response pairs for free: time from
//! request to response is one RTT sample.
//!
//! This module is the size-based fallback. Exact pairing by transaction ID,
//! from packet bytes, lives in `pktcap.rs`.
//!
//! The catch: kernel ETW reports a packet's **size, endpoints and time**,
//! but not its contents. The STUN header can't be read to confirm a packet
//! *is* STUN, or match a response to its request by transaction ID. Following
//! the technique documented by DS3ConnectionInfo (reimplemented here, no code
//! copied), Steam's checks are recognised **by payload size alone**: 56-byte
//! requests and 68-byte replies by default. The sizes are configurable,
//! because they're an empirical observation that can change. Packet captures,
//! where the STUN header can be read, are the way to check them.
//!
//! # Matching policy
//!
//! Requests to each peer are queued in time order. When a reply arrives:
//! 1. requests older than `timeout` are discarded and counted as **lost**;
//! 2. the reply is paired with the **newest** request sent before it, and
//!    any older outstanding requests are counted as **lost** (their replies
//!    never came).
//!
//! Step 1 also runs on every request sent, so an endpoint that never
//! answers still counts its requests as lost and keeps only the last few.
//!
//! Why newest and not oldest: without transaction IDs some ambiguity is
//! unavoidable, and the oldest-first rule (used until the relay tests) fails
//! badly after a single lost reply. The unanswered request
//! stays at the front of the queue, so every later reply is paired with the
//! request sent one check *earlier*: a relayed 22 ms RTT read as ~515 ms for
//! the rest of the session, because at one check per ~487 ms the stale
//! request never reached the 2 s timeout. Newest-first recovers on the very
//! next reply.
//!
//! # Start-up
//!
//! The first reply on an endpoint can belong to a request sent before
//! tracing began. Newest-first then pairs it with the first request it did
//! see, sent just before, and reads a few ms (live: 1.2, 3.4, 6.7 and 89 ms
//! on 186-273 ms paths). So each endpoint's first pair is counted but gives
//! no sample (`skip_first_pair`); from the second check on the queue holds
//! only requests ds3sm saw, and pairs are sound.
//!
//! Its limit: it assumes the RTT is shorter than the check interval (~487
//! ms). With longer RTTs two checks are in flight at once, a reply gets
//! paired with the later request (reading too low), and the next reply finds
//! nothing to pair with. RTTs that long are far outside playable DS3
//! conditions, and `unmatched_replies` makes them visible.
//!
//! # The Rust idea
//!
//! A small *state machine*: `StunMatcher` owns per-peer queues and counters,
//! and `observe()` updates them one packet at a time. It does no I/O, so the
//! tests can feed it made-up packets.

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddrV4;

/// Tunable parameters for packet matching.
#[derive(Clone, Copy, Debug)]
pub struct StunConfig {
    /// Payload size (bytes) treated as a STUN request.
    pub request_size: u32,
    /// Payload size (bytes) treated as a STUN reply.
    pub reply_size: u32,
    /// Requests older than this (nanoseconds) count as lost.
    pub timeout_ns: i128,
    /// Give no sample for each endpoint's first pair (see "Start-up").
    pub skip_first_pair: bool,
}

// `Default` lets callers write `StunConfig::default()` or use struct-update
// syntax: `StunConfig { request_size: 60, ..Default::default() }`.
impl Default for StunConfig {
    fn default() -> Self {
        Self {
            request_size: 56,
            reply_size: 68,
            // Underscores in number literals are just for readability: 2 s.
            timeout_ns: 2_000_000_000,
            skip_first_pair: true,
        }
    }
}

/// Whether the packet was sent or received.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Send,
    Recv,
}

/// One UDP packet observation, already filtered to the game's process.
#[derive(Clone, Copy, Debug)]
pub struct Datagram {
    /// When it was sent or received (Unix nanoseconds).
    pub t_ns: i128,
    pub dir: Direction,
    /// The *other* end of the conversation: destination for sends, source for
    /// receives. Using the remote side as the key groups both directions of
    /// one conversation together.
    pub remote: SocketAddrV4,
    /// UDP payload size in bytes.
    pub size: u32,
}

/// A completed request/reply pair: one RTT sample.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Matched {
    pub remote: SocketAddrV4,
    /// Time of the reply.
    pub t_ns: i128,
    pub rtt_ms: f64,
}

/// Per-peer bookkeeping, used for the loss estimate and for checking how well
/// the heuristic works.
///
/// `#[derive(Default)]` makes `EndpointCounters::default()` return all zeros.
#[derive(Default, Debug, Clone, Copy)]
pub struct EndpointCounters {
    pub requests: u64,
    pub replies: u64,
    pub matched: u64,
    /// Requests that were never answered within the timeout.
    pub lost_requests: u64,
    /// Replies with no outstanding request.
    pub unmatched_replies: u64,
}

/// The matcher itself.
#[derive(Debug)]
pub struct StunMatcher {
    cfg: StunConfig,
    /// For each peer endpoint, a queue of send times of unanswered requests.
    pending: HashMap<SocketAddrV4, VecDeque<i128>>,
    /// For each peer endpoint, running totals.
    counters: HashMap<SocketAddrV4, EndpointCounters>,
}

impl StunMatcher {
    pub fn new(cfg: StunConfig) -> Self {
        Self {
            cfg,
            pending: HashMap::new(),
            counters: HashMap::new(),
        }
    }

    /// The payload size treated as a check reply.
    pub fn reply_size(&self) -> u32 {
        self.cfg.reply_size
    }

    /// Counters for one peer (all zeros if it has never been seen).
    ///
    /// `.get()` returns `Option<&EndpointCounters>`, `.copied()` turns that
    /// into `Option<EndpointCounters>` (the struct is `Copy`), and
    /// `.unwrap_or_default()` substitutes zeros for `None`.
    pub fn counters(&self, remote: &SocketAddrV4) -> EndpointCounters {
        self.counters.get(remote).copied().unwrap_or_default()
    }

    /// Feed one packet; returns an RTT sample when a reply completes a pair.
    pub fn observe(&mut self, d: &Datagram) -> Option<Matched> {
        // `match` with *guards* (`if ...`): an arm only matches when both the
        // pattern and the condition hold. `_` catches everything else (other
        // sizes are ordinary game traffic and are ignored here).
        match d.dir {
            Direction::Send if d.size == self.cfg.request_size => {
                // The *entry API*: find this peer's value, insert a default if
                // missing, then modify it. One hash lookup, no
                // "check-then-insert" dance.
                let c = self.counters.entry(d.remote).or_default();
                c.requests += 1;
                let q = self.pending.entry(d.remote).or_default();
                // Expire here too, not only on a reply: an endpoint that never
                // answers would otherwise keep every request for the whole
                // run, and none of them would count as lost.
                expire(q, c, d.t_ns, self.cfg.timeout_ns);
                q.push_back(d.t_ns);
                None
            }
            Direction::Recv if d.size == self.cfg.reply_size => self.on_reply(d),
            _ => None,
        }
    }

    /// Handle a reply-sized packet. Private (no `pub`): an internal step.
    fn on_reply(&mut self, d: &Datagram) -> Option<Matched> {
        let c = self.counters.entry(d.remote).or_default();
        c.replies += 1;
        // No queue means no request was ever sent there: a reply with
        // nothing to pair (no empty queue is made for it).
        let Some(q) = self.pending.get_mut(&d.remote) else {
            c.unmatched_replies += 1;
            return None;
        };

        // Step 1: expire requests too old to be answered by this reply.
        expire(q, c, d.t_ns, self.cfg.timeout_ns);

        // Step 2: pair with the newest request sent at or before the reply.
        // `rposition` searches from the back and returns its index. Requests
        // timestamped after the reply (out-of-order events; shouldn't happen)
        // are left alone, so the RTT can never be negative.
        match q.iter().rposition(|&t| t <= d.t_ns) {
            Some(i) => {
                let t_req = q[i];
                // The `i` requests in front of it were never answered.
                c.lost_requests += i as u64;
                // `drain(..=i)` removes the paired request and everything
                // older in one step.
                q.drain(..=i);
                c.matched += 1;
                if self.cfg.skip_first_pair && c.matched == 1 {
                    return None;
                }
                Some(Matched {
                    remote: d.remote,
                    t_ns: d.t_ns,
                    // ns → ms: divide by one million.
                    rtt_ms: (d.t_ns - t_req) as f64 / 1e6,
                })
            }
            // A reply with no request waiting (or only later ones).
            None => {
                c.unmatched_replies += 1;
                None
            }
        }
    }

    /// Expire every endpoint's requests older than the timeout at `now_ns`
    /// (counted as lost), and drop queues left empty. For a caller that wants
    /// the loss counts current for endpoints that have gone quiet altogether.
    pub fn prune(&mut self, now_ns: i128) {
        let timeout = self.cfg.timeout_ns;
        let counters = &mut self.counters;
        self.pending.retain(|ep, q| {
            let c = counters.entry(*ep).or_default();
            expire(q, c, now_ns, timeout);
            !q.is_empty()
        });
    }
}

/// Drop requests at the front of `q` older than `timeout_ns` at `now_ns`,
/// counting each as lost. `while let` keeps looping as long as the pattern
/// matches: here, as long as the queue has a front element.
fn expire(q: &mut VecDeque<i128>, c: &mut EndpointCounters, now_ns: i128, timeout_ns: i128) {
    while let Some(&t) = q.front() {
        if now_ns - t > timeout_ns {
            q.pop_front();
            c.lost_requests += 1;
        } else {
            break;
        }
    }
}

// ---------------------------------------------------------------------------
// Unit tests: made-up packets with hand-computed expected RTTs.
// ---------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    const MS: i128 = 1_000_000;

    /// Most tests check pairing itself, so they keep every pair.
    fn no_skip() -> StunConfig {
        StunConfig {
            skip_first_pair: false,
            ..Default::default()
        }
    }

    #[test]
    fn first_pair_after_start_gives_no_sample() {
        // A request sent before tracing (unseen) is answered at 1003 ms, just
        // after the first request ds3sm saw (1000 ms): newest-first would read
        // 3 ms. With the default config that pair is counted but dropped; the
        // reply to the 1000 ms request then finds nothing to pair with, and
        // the next check pairs correctly.
        let mut m = StunMatcher::new(StunConfig::default());
        m.observe(&dg(1000, Direction::Send, 56));
        assert!(m.observe(&dg(1003, Direction::Recv, 68)).is_none());
        assert!(m.observe(&dg(1187, Direction::Recv, 68)).is_none());
        m.observe(&dg(1500, Direction::Send, 56));
        let r = m.observe(&dg(1687, Direction::Recv, 68)).unwrap();
        assert!((r.rtt_ms - 187.0).abs() < 1e-9);
        let c = m.counters(&peer());
        assert_eq!((c.matched, c.unmatched_replies), (2, 1));
    }

    fn peer() -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 7), 27015)
    }

    fn dg(t_ms: i128, dir: Direction, size: u32) -> Datagram {
        Datagram {
            t_ns: t_ms * MS,
            dir,
            remote: peer(),
            size,
        }
    }

    #[test]
    fn simple_pair() {
        let mut m = StunMatcher::new(no_skip());
        assert!(m.observe(&dg(1000, Direction::Send, 56)).is_none());
        let r = m.observe(&dg(1042, Direction::Recv, 68)).unwrap();
        assert!((r.rtt_ms - 42.0).abs() < 1e-9);
        assert_eq!(m.counters(&peer()).matched, 1);
    }

    #[test]
    fn other_sizes_ignored() {
        let mut m = StunMatcher::new(no_skip());
        m.observe(&dg(0, Direction::Send, 300));
        assert!(m.observe(&dg(10, Direction::Recv, 68)).is_none());
        assert_eq!(m.counters(&peer()).unmatched_replies, 1);
    }

    #[test]
    fn stale_requests_count_as_lost() {
        let mut m = StunMatcher::new(no_skip());
        m.observe(&dg(0, Direction::Send, 56));
        m.observe(&dg(5000, Direction::Send, 56));
        let r = m.observe(&dg(5030, Direction::Recv, 68)).unwrap();
        assert!((r.rtt_ms - 30.0).abs() < 1e-9);
        assert_eq!(m.counters(&peer()).lost_requests, 1);
    }

    /// The relay-test incident: checks every 500 ms, ~22 ms RTT, one reply
    /// lost. Every later sample must still read ~22 ms, and the loss counts.
    #[test]
    fn one_lost_reply_does_not_shift_later_pairs() {
        let mut m = StunMatcher::new(no_skip());
        let mut rtts = Vec::new();
        for k in 0..10 {
            let t = k * 500;
            m.observe(&dg(t, Direction::Send, 56));
            if k == 4 {
                continue; // this reply is lost
            }
            rtts.push(m.observe(&dg(t + 22, Direction::Recv, 68)).unwrap().rtt_ms);
        }
        assert_eq!(rtts.len(), 9);
        assert!(rtts.iter().all(|r| (r - 22.0).abs() < 1e-9), "{rtts:?}");
        let c = m.counters(&peer());
        assert_eq!((c.requests, c.matched, c.lost_requests), (10, 9, 1));
        assert_eq!(c.unmatched_replies, 0);
    }

    /// The documented limit: RTT longer than the check interval. Two checks
    /// are in flight; the first reply pairs with the later request.
    #[test]
    fn rtt_beyond_check_interval_reads_low_and_is_visible() {
        let mut m = StunMatcher::new(no_skip());
        m.observe(&dg(0, Direction::Send, 56));
        m.observe(&dg(500, Direction::Send, 56));
        let a = m.observe(&dg(600, Direction::Recv, 68)).unwrap(); // reply to t=0
        assert!((a.rtt_ms - 100.0).abs() < 1e-9);
        assert!(m.observe(&dg(1100, Direction::Recv, 68)).is_none()); // reply to t=500
        let c = m.counters(&peer());
        assert_eq!((c.lost_requests, c.unmatched_replies), (1, 1));
    }

    #[test]
    fn requests_after_the_reply_are_kept() {
        let mut m = StunMatcher::new(no_skip());
        m.observe(&dg(0, Direction::Send, 56));
        m.observe(&dg(40, Direction::Send, 56)); // sent after the reply below
        let a = m.observe(&dg(30, Direction::Recv, 68)).unwrap();
        assert!((a.rtt_ms - 30.0).abs() < 1e-9);
        let b = m.observe(&dg(60, Direction::Recv, 68)).unwrap();
        assert!((b.rtt_ms - 20.0).abs() < 1e-9);
        assert_eq!(m.counters(&peer()).lost_requests, 0);
    }

    /// An endpoint that never answers: requests expire as new ones are
    /// sent, count as lost, and the queue stays short.
    #[test]
    fn requests_to_a_silent_endpoint_expire_as_more_are_sent() {
        let mut m = StunMatcher::new(no_skip());
        for k in 0..100 {
            m.observe(&dg(k * 500, Direction::Send, 56));
        }
        // Sent at 0..49500 ms; at 49500 those older than 2 s (up to 47000)
        // have expired: 95 lost, 5 still waiting.
        let c = m.counters(&peer());
        assert_eq!((c.requests, c.lost_requests), (100, 95));
        assert_eq!(m.pending[&peer()].len(), 5);
        // Pruning later expires the rest and drops the empty queue.
        m.prune(60_000 * MS);
        assert_eq!(m.counters(&peer()).lost_requests, 100);
        assert!(m.pending.is_empty());
    }

    #[test]
    fn endpoints_are_independent() {
        let mut m = StunMatcher::new(no_skip());
        let other = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 1), 1);
        m.observe(&Datagram {
            t_ns: 0,
            dir: Direction::Send,
            remote: other,
            size: 56,
        });
        assert!(m.observe(&dg(10, Direction::Recv, 68)).is_none());
    }
}
