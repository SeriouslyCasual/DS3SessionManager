//! End-of-run summary: one line per player, computed from the run file
//! (printed when the monitor stops, and by `ds3sm-cli summary <run>` for any
//! run). Nothing extra is stored.
//!
//! Per player: Steam name, character, time in a session and in your world,
//! ping (median, p95, max), spikes (samples 30+ ms above the median), the
//! longest stall (largest gap between RTT samples while the session was
//! active), stream jitter, relay site, rough place, and how it ended.
//! "Was that connection actually unstable?" (In one run a player who felt
//! inconsistent had 727 samples within 185–226 ms.)

use crate::store::Addresses;
use anyhow::Result;
use rusqlite::{Connection, OpenFlags};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// A sample this far above the player's median counts as a spike.
const SPIKE_MS: f64 = 30.0;
/// Steam checks a connection about once a second, so gaps up to this long
/// are the normal spacing and the stall column shows `-`.
const STALL_SHOWN_MS: f64 = 2_000.0;
/// A session back within this long after Steam dropped it is the same one
/// (for the stall and for which ping samples count).
const RECONNECT_NS: i64 = 5_000_000_000;
/// Checks start this long before Steam lists a session as active.
const LEAD_NS: i64 = 5_000_000_000;

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Row {
    pub steam_id: i64,
    pub name: String,
    #[cfg(feature = "game")]
    pub character: String,
    /// The character came from a slot paired with the player's session by
    /// timing (shown with a mark).
    #[cfg(feature = "game")]
    pub paired: bool,
    /// The character came from a slot that the game's connection list
    /// matched to the player while the slot reported another ID (shown
    /// with its own mark; takes precedence over `paired`).
    #[cfg(feature = "game")]
    pub altered: bool,
    /// Some stay of the player's was theirs through the game's connection
    /// list while the slot reported another ID (any stay, not only the one
    /// the character came from): an `ID mismatch` note.
    #[cfg(feature = "game")]
    pub id_mismatch: bool,
    pub first_ns: i64,
    pub session_s: f64,
    #[cfg(feature = "game")]
    pub world_s: f64,
    pub ping: Option<(f64, f64, f64)>,
    pub spikes: usize,
    pub stall_ms: Option<f64>,
    pub jitter_ms: Option<f64>,
    pub relay: String,
    pub place: String,
    pub ended: &'static str,
}

/// (median, p95, max) of `v`, sorted in place.
pub fn spread(v: &mut [f64]) -> Option<(f64, f64, f64)> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    let at = |q: f64| v[((v.len() - 1) as f64 * q).round() as usize];
    Some((at(0.5), at(0.95), v[v.len() - 1]))
}

/// The relay column with no relay geo row: the Valve site of a relay address
/// Steam reported for the session, `?` if Steam said relayed, else `direct`.
/// (In one run, rows deleted as a session wound down, and a session Steam called
/// relayed with no relay found, read `direct`.)
fn relay_from_state(db: &Connection, sid: i64) -> rusqlite::Result<String> {
    // The path the session spent most of its active time on decides (Middle
    // East session: a relay seen for 2 s while connecting labelled a 23-min
    // direct session `dxb`). Only sessions that never went active fall back
    // to everything Steam reported.
    let timeline: Vec<StateRow> = db
        .prepare(
            "SELECT t_ns, active, remote_ip, using_relay FROM p2p_state WHERE steam_id=?1 ORDER BY t_ns",
        )?
        .query_map([sid], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)? != 0,
                r.get::<_, Option<String>>(2)?
                    .and_then(|s| s.parse::<std::net::Ipv4Addr>().ok()),
                r.get::<_, i64>(3)? != 0,
            ))
        })?
        .collect::<std::result::Result<_, _>>()?;
    if let Some(label) = relay_by_active_time(&timeline) {
        return Ok(label);
    }
    let mut relayed = false;
    let mut stmt =
        db.prepare("SELECT DISTINCT remote_ip, using_relay FROM p2p_state WHERE steam_id=?1")?;
    let rows = stmt.query_map([sid], |r| {
        Ok((r.get::<_, Option<String>>(0)?, r.get::<_, i64>(1)?))
    })?;
    for row in rows {
        let (ip, using) = row?;
        relayed |= using != 0;
        if let Some(ip) = ip.and_then(|s| s.parse::<std::net::Ipv4Addr>().ok())
            && crate::valve::is_relay_address(ip)
        {
            return Ok(crate::valve::site(ip).map_or("?".into(), |p| p.code.to_string()));
        }
    }
    Ok(if relayed { "?" } else { "direct" }.into())
}

/// One `p2p_state` row: time ns, active, Steam's remote, relay flag.
type StateRow = (i64, bool, Option<std::net::Ipv4Addr>, bool);

/// The relay column from the path held longest while the session was active:
/// a Valve relay address gives its site, the relay flag with another address
/// gives `?`, anything else `direct`. Rows are logged on change, so each
/// lasts until the next; the last active row counts at least 1 ns. `None`
/// when the session never went active.
fn relay_by_active_time(rows: &[StateRow]) -> Option<String> {
    let label = |ip: Option<std::net::Ipv4Addr>, relayed: bool| match ip {
        Some(ip) if crate::valve::is_relay_address(ip) => {
            crate::valve::site(ip).map_or("?".into(), |p| p.code.to_string())
        }
        _ if relayed => "?".to_string(),
        _ => "direct".to_string(),
    };
    let mut time: Vec<(String, i64)> = Vec::new();
    for (i, &(t, active, ip, relayed)) in rows.iter().enumerate() {
        if !active {
            continue;
        }
        let dur = rows.get(i + 1).map_or(1, |n| (n.0 - t).max(1));
        let l = label(ip, relayed);
        match time.iter_mut().find(|e| e.0 == l) {
            Some(e) => e.1 += dur,
            None => time.push((l, dur)),
        }
    }
    time.into_iter().max_by_key(|e| e.1).map(|e| e.0)
}

/// Ping samples: (time ns, ms).
type Samples = Vec<(i64, f64)>;

/// An unnamed relay endpoint's check answers begin within this long of the
/// session's start (the monitor's `TIMED_WINDOW_NS`)...
const TIMED_WINDOW_NS: i64 = 1_500_000_000;
/// ...and end within this long of its end.
const TIMED_END_NS: i64 = 3_000_000_000;
/// Silence that ends one use of an endpoint.
const IDLE_NS: i64 = 5_000_000_000;

/// Spans of activity in sorted sample times, split at gaps over `IDLE_NS`.
fn activity_spans(ts: &[i64]) -> Vec<(i64, i64)> {
    let mut out: Vec<(i64, i64)> = Vec::new();
    for &t in ts {
        match out.last_mut() {
            Some(l) if t - l.1 <= IDLE_NS => l.1 = t,
            _ => out.push((t, t)),
        }
    }
    out
}

/// Pings for a player Steam called relayed without naming the relay, from
/// checks credited to nobody (runs before the monitor timed such relays).
/// Per session: exactly one relay endpoint whose answers began
/// within `TIMED_WINDOW_NS` of its start and ended within `TIMED_END_NS` of
/// its end, with no other player's session starting in that window.
fn timed_samples(
    db: &Connection,
    sid: i64,
    sessions: &[(i64, i64)],
    starts: &[(i64, i64)],
) -> Result<(Samples, Option<String>)> {
    let relayed: i64 = db.query_row(
        "SELECT coalesce(max(using_relay), 0) FROM p2p_state WHERE steam_id=?1",
        [sid],
        |r| r.get(0),
    )?;
    if relayed == 0 {
        return Ok((Vec::new(), None));
    }
    let mut by_ep: HashMap<(String, i64), Vec<(i64, f64)>> = HashMap::new();
    for row in db
        .prepare(
            "SELECT remote_ip, remote_port, t_ns, rtt_ms FROM rtt
             WHERE steam_id IS NULL AND source = 'check_id' ORDER BY t_ns",
        )?
        .query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
    {
        let (ip, port, t, ms) = row?;
        if ip
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(crate::valve::is_relay_address)
        {
            by_ep.entry((ip, port)).or_default().push((t, ms));
        }
    }
    let near = |a: i64, b: i64, w: i64| (a - b).abs() <= w;
    let mut out = Vec::new();
    let mut relay_ip = None;
    for &(a, b) in sessions {
        if starts
            .iter()
            .any(|&(o, s)| o != sid && near(s, a, TIMED_WINDOW_NS))
        {
            continue;
        }
        let mut found: Vec<(Vec<(i64, f64)>, &str)> = Vec::new();
        for ((ip, _), v) in &by_ep {
            let ts: Vec<i64> = v.iter().map(|x| x.0).collect();
            for (s0, s1) in activity_spans(&ts) {
                if near(s0, a, TIMED_WINDOW_NS) && near(s1, b, TIMED_END_NS) {
                    found.push((
                        v.iter()
                            .copied()
                            .filter(|x| (s0..=s1).contains(&x.0))
                            .collect(),
                        ip,
                    ));
                }
            }
        }
        if let [(one, ip)] = &found[..] {
            out.extend(one.iter().copied());
            relay_ip = Some(ip.to_string());
        }
    }
    out.sort_by_key(|x| x.0);
    Ok((out, relay_ip))
}

/// Event details of the given kinds, keyed by their first word (the player's
/// Steam ID), the rest of the detail as the value: one pass over `event`
/// instead of a `LIKE` scan per player.
fn events_by_player(db: &Connection, kinds: &str) -> Result<HashMap<String, Vec<String>>> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for d in db
        .prepare(&format!("SELECT detail FROM event WHERE kind IN ({kinds})"))?
        .query_map([], |r| r.get::<_, String>(0))?
    {
        if let Some((id, rest)) = d?.split_once(' ') {
            out.entry(id.to_string())
                .or_default()
                .push(rest.to_string());
        }
    }
    Ok(out)
}

/// A ping sample with the endpoint that answered: time ns, ms, address, port.
type EpSample = (i64, f64, String, i64);

/// A relay endpoint the monitor timed to this player (`relay_timed`, the
/// endpoint first in `timed`) that kept answering past the session's end
/// belonged to something else: its samples are dropped.
fn drop_outlasting(
    db: &Connection,
    timed: &[String],
    sessions: &[(i64, i64)],
    samples: Vec<EpSample>,
) -> Result<Vec<(i64, f64)>> {
    let mut drop: HashSet<(String, i64)> = HashSet::new();
    for ep in timed
        .iter()
        .map(|d| d.split_once(' ').map_or(d.as_str(), |x| x.0))
    {
        let Some((ip, port)) = ep.rsplit_once(':') else {
            continue;
        };
        let Ok(port) = port.parse::<i64>() else {
            continue;
        };
        for &(_, b) in sessions {
            let later: i64 = db.query_row(
                "SELECT count(*) FROM rtt WHERE remote_ip=?1 AND remote_port=?2
                 AND t_ns > ?3 AND t_ns <= ?4",
                rusqlite::params![ip, port, b + TIMED_END_NS, b + TIMED_END_NS + IDLE_NS],
                |r| r.get(0),
            )?;
            if later > 0 {
                drop.insert((ip.to_string(), port));
            }
        }
    }
    Ok(samples
        .into_iter()
        .filter(|(_, _, ip, port)| !drop.iter().any(|(i, p)| i == ip && p == port))
        .map(|(t, ms, _, _)| (t, ms))
        .collect())
}

/// Sum of the active intervals in a state sequence `(t_ns, active)`, ended
/// at `end_ns` if still active.
pub fn active_intervals(states: &[(i64, bool)], end_ns: i64) -> Vec<(i64, i64)> {
    let mut out = Vec::new();
    let mut start = None;
    for &(t, a) in states {
        match (a, start) {
            (true, None) => start = Some(t),
            (false, Some(s)) => {
                out.push((s, t));
                start = None;
            }
            _ => {}
        }
    }
    if let Some(s) = start {
        out.push((s, end_ns));
    }
    out
}

/// Intervals with gaps up to `gap_ns` between them joined into one: Steam
/// drops and reconnects a session in a stall (seen: 0.5 s off after 5.8 s
/// without an answer), and the stall spans the break.
pub fn merge_close(intervals: &[(i64, i64)], gap_ns: i64) -> Vec<(i64, i64)> {
    let mut out: Vec<(i64, i64)> = Vec::new();
    for &(a, b) in intervals {
        match out.last_mut() {
            Some(last) if a - last.1 < gap_ns => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

/// Largest gap between consecutive samples inside the intervals, ms.
pub fn longest_stall(samples: &[i64], intervals: &[(i64, i64)]) -> Option<f64> {
    merge_close(intervals, RECONNECT_NS)
        .iter()
        .filter_map(|&(a, b)| {
            let inside: Vec<i64> = samples
                .iter()
                .copied()
                .filter(|t| (a..=b).contains(t))
                .collect();
            inside.windows(2).map(|w| w[1] - w[0]).max()
        })
        .max()
        .map(|g| g as f64 / 1e6)
}

/// How a player's character was credited (`game` feature).
#[cfg(feature = "game")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Credit {
    /// The slot reported the player's own ID.
    Own,
    /// The slot was paired with the player's session by timing
    /// (`game_paired`).
    Paired,
    /// The game's connection list matched the slot to the player while the
    /// slot reported another ID (`game_id_altered` without `unproven`).
    Altered,
}

/// What the game reader logged (`game` feature): whether the run has game
/// data, in-world seconds and character per Steam ID (with how the
/// character was credited), the players the invisible alert fired for, and
/// the players credited with a stay whose slot reported another ID than
/// the account the connection list named (`ID mismatch` notes).
#[cfg(feature = "game")]
struct GameCols {
    on: bool,
    world: HashMap<i64, f64>,
    chars: HashMap<i64, (String, Credit)>,
    invisible: HashSet<i64>,
    mismatched: HashSet<i64>,
}

/// One slot's open stay in the summary (`game` feature): the slot and the
/// slot's own ID when it reads as one, the start, the Steam session paired
/// with it by timing (`game_paired`: its ID, when, the character name
/// logged), the session the connection list matched it to
/// (`game_id_altered`: its ID, when), which takes precedence, and the
/// latest `game_slot_id` (the identity and its source, when), which decides
/// alone in runs that have it.
#[cfg(feature = "game")]
struct OpenStay {
    slot: Option<i64>,
    sid: Option<i64>,
    t0: i64,
    name: String,
    paired: Option<(i64, i64, String)>,
    altered: Option<(i64, i64)>,
    resolved: Option<(Option<i64>, String, i64)>,
}

/// The legend line of the character column's mark for a player paired by
/// timing (`game` feature).
#[cfg(feature = "game")]
const PAIRED_NOTE: &str =
    "character ~ = paired by timing: the game listed this player under another ID\n";
/// The legend line of the mark for a player whose slot the game's
/// connection list matched while the slot reported another ID.
#[cfg(feature = "game")]
const ALTERED_NOTE: &str = "character ! = the game listed this player under another ID\n";

#[cfg(feature = "game")]
fn game_columns(db: &Connection, end_ns: i64) -> Result<GameCols> {
    let has = |t: &str| -> bool {
        db.query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name=?1",
            [t],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0)
            > 0
    };
    let game = has("game_player");
    // Players the invisible alert fired for (first word of the detail).
    let invisible: HashSet<i64> = db
        .prepare("SELECT detail FROM event WHERE kind='invisible'")?
        .query_map([], |r| r.get::<_, String>(0))?
        .flatten()
        .filter_map(|d| d.split(' ').next()?.parse().ok())
        .collect();

    // In-world time per Steam ID, from join/leave events (same slot). Runs
    // with `game_slot_id` (each slot's identity and its source, as the
    // monitor used it) credit each stay to that identity alone: the
    // connection list's account, the slot's own ID with a live session, or
    // the session paired by timing (marked); a stay in conflict or with no
    // identity is credited to nobody. Older runs: a stay paired by timing
    // (`game_paired`, not ended by `game_unpaired`) counts as the paired
    // Steam player's stay; a stay the connection list matched
    // (`game_id_altered` without `unproven`) counts as that player's stay
    // instead; any other stay counts for the ID the slot reported. Either
    // way the character is the one of the stay's own `game_player` row
    // (slot and time of the join), never looked up by the reported ID.
    let mut world: HashMap<i64, f64> = HashMap::new();
    // Steam ID -> (time, character, credit), the latest kept.
    let mut chars: HashMap<i64, (i64, String, Credit)> = HashMap::new();
    let mut mismatched: HashSet<i64> = HashSet::new();
    if game {
        let resolved_run: bool = db.query_row(
            "SELECT count(*) > 0 FROM event WHERE kind = 'game_slot_id'",
            [],
            |r| r.get(0),
        )?;
        // Each stay's own row: (slot, time of the join) -> character.
        let mut at_join: HashMap<(i64, i64), String> = HashMap::new();
        for (t, slot, sid, name, sl) in db
            .prepare(
                "SELECT t_ns, slot, steam_id, name, soul_level FROM game_player ORDER BY t_ns",
            )?
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            })?
            .flatten()
        {
            let label = format!("{name} SL{sl}");
            at_join.insert((slot, t), label.clone());
            // Older runs: each reported ID's latest character.
            if let (Some(sid), false) = (sid, resolved_run) {
                chars.insert(sid, (t, label, Credit::Own));
            }
        }
        // The slots' own characters, before any paired stay is credited
        // (older runs; the fallback when a stay has no row).
        let own: HashMap<i64, String> = chars.iter().map(|(k, v)| (*k, v.1.clone())).collect();
        let mut open: HashMap<String, OpenStay> = HashMap::new();
        // In the order written: a slot's join, leave and identity events
        // of one poll share its time.
        let ev: Vec<(i64, String, String)> = db
            .prepare("SELECT t_ns, kind, detail FROM event WHERE kind IN ('game_join','game_leave','game_paired','game_unpaired','game_id_altered','game_id_conflict','game_slot_id') ORDER BY t_ns, rowid")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<std::result::Result<_, _>>()?;
        let mut close = |s: OpenStay, t: i64| {
            let secs = (t - s.t0) as f64 / 1e9;
            let row = s.slot.and_then(|n| at_join.get(&(n, s.t0)).cloned());
            let label = |name: String| {
                row.clone()
                    .or_else(|| s.sid.and_then(|g| own.get(&g).cloned()))
                    .unwrap_or(name)
            };
            let credit = if resolved_run {
                match &s.resolved {
                    Some((Some(who), src, at))
                        if src == "conn" || src == "own" || src == "timing" =>
                    {
                        let how = match src.as_str() {
                            "timing" => Credit::Paired,
                            "conn" if s.sid != Some(*who) => Credit::Altered,
                            _ => Credit::Own,
                        };
                        Some((
                            *who,
                            *at,
                            row.clone().unwrap_or_else(|| s.name.clone()),
                            how,
                        ))
                    }
                    // In conflict, withdrawn, or never known: nobody.
                    _ => None,
                }
            } else {
                match (s.altered, s.paired) {
                    (Some((asid, ta)), _) => {
                        Some((asid, ta, label(s.name.clone()), Credit::Altered))
                    }
                    (None, Some((psid, tp, name))) => Some((psid, tp, label(name), Credit::Paired)),
                    (None, None) => {
                        // Credited to the reported ID (its character is the
                        // reported ID's latest, set above).
                        if let Some(sid) = s.sid {
                            *world.entry(sid).or_default() += secs;
                        }
                        None
                    }
                }
            };
            if let Some((who, at, label, how)) = credit {
                *world.entry(who).or_default() += secs;
                if how == Credit::Altered {
                    mismatched.insert(who);
                }
                if chars.get(&who).is_none_or(|c| c.0 <= at) {
                    chars.insert(who, (at, label, how));
                }
            }
        };
        for (t, kind, d) in ev {
            let p: Vec<&str> = d.split(' ').collect();
            // `slot <n>`: a conflict later in the stay ends the monitor's
            // exact match, so the stay is not credited through it.
            if kind == "game_id_conflict" {
                if let Some(s) = p.get(1).and_then(|n| open.get_mut(*n)) {
                    s.altered = None;
                }
                continue;
            }
            let (Some(slot), Some(id)) = (p.get(1), p.get(2)) else {
                continue;
            };
            match kind.as_str() {
                "game_join" => {
                    let stay = OpenStay {
                        slot: slot.parse::<i64>().ok(),
                        sid: id.parse::<i64>().ok(),
                        t0: t,
                        name: p.get(3..).unwrap_or_default().join(" "),
                        paired: None,
                        altered: None,
                        resolved: None,
                    };
                    // The monitor logs a slot's leave before its next join.
                    open.insert(slot.to_string(), stay);
                }
                "game_slot_id" => {
                    // `slot <n> <steam id|-> <source>`.
                    if let (Some(s), Some(src)) = (open.get_mut(*slot), p.get(3)) {
                        s.resolved = Some((id.parse::<i64>().ok(), src.to_string(), t));
                    }
                }
                "game_id_altered" => {
                    // `slot <n> <conn id> <own id> inst <hex>[ unproven]
                    // [<kind>]`: an unproven one re-labelled nothing.
                    if !p.contains(&"unproven")
                        && let (Some(s), Ok(asid)) = (open.get_mut(*slot), id.parse::<i64>())
                    {
                        s.altered = Some((asid, t));
                    }
                }
                "game_paired" => {
                    // `slot <n> <slot id> <steam id> <name>`.
                    if let (Some(s), Some(Ok(psid))) =
                        (open.get_mut(*slot), p.get(3).map(|x| x.parse::<i64>()))
                    {
                        s.paired = Some((psid, t, p.get(4..).unwrap_or_default().join(" ")));
                    }
                }
                "game_unpaired" => {
                    if let Some(s) = open.get_mut(*slot) {
                        s.paired = None;
                    }
                }
                _ => {
                    if let Some(s) = open.remove(*slot) {
                        close(s, t);
                    }
                }
            }
        }
        for s in open.into_values() {
            close(s, end_ns);
        }
    }
    Ok(GameCols {
        on: game,
        world,
        chars: chars
            .into_iter()
            .map(|(k, (_, c, how))| (k, (c, how)))
            .collect(),
        invisible,
        mismatched,
    })
}

pub fn rows(db: &Connection) -> Result<Vec<Row>> {
    // The run's last record of any kind: a run that ended without a final
    // event (a crash, a killed process) still has states and samples after
    // its last event, and a session open at the end must not end before it
    // began.
    let end_ns: i64 = db.query_row(
        "SELECT max(coalesce((SELECT max(t_ns) FROM event), 0),
                    coalesce((SELECT max(t_ns) FROM p2p_state), 0),
                    coalesce((SELECT max(t_ns) FROM rtt), 0))",
        [],
        |r| r.get(0),
    )?;
    let peers: Vec<(i64, Option<String>, i64)> = db
        .prepare("SELECT steam_id, persona, first_seen_ns FROM peer ORDER BY first_seen_ns")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<std::result::Result<_, _>>()?;
    let reply_size: i64 = db
        .query_row("SELECT value FROM meta WHERE key='reply_size'", [], |r| {
            r.get::<_, String>(0)
        })
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(68);
    // Game reader data (character, in-world time, invisible), `game` only.
    #[cfg(feature = "game")]
    let GameCols {
        on: game,
        world,
        mut chars,
        invisible,
        mismatched,
    } = game_columns(db, end_ns)?;

    // Stream jitter rows per player, read in one pass. Rows whose dominant
    // inbound size is the check reply measured Steam's once-a-second check
    // answers, not the game's stream (321 ms in one run). A period under
    // 1 ms was learned from back-to-back pairs and reads jitter as about 0
    // (older runs, before the estimator skipped them). A relay endpoint
    // attributed to the player whose dominant size isn't the check reply
    // carries the whole game wrapped (mode B; once the only stream, so the
    // column read `-`).
    let mut jitter: HashMap<i64, Vec<f64>> = HashMap::new();
    // Runs from before stream jitter have no such columns (the summary
    // opens the file read-only, so it cannot add them): no jitter then.
    let has_jitter: bool = db.query_row(
        "SELECT count(*) = 3 FROM pragma_table_info('traffic')
         WHERE name IN ('jit_in_ms','stream_in_size','period_in_ms')",
        [],
        |r| r.get(0),
    )?;
    for row in db
        .prepare(if has_jitter {
            "SELECT steam_id, jit_in_ms FROM traffic
             WHERE steam_id IS NOT NULL AND jit_in_ms IS NOT NULL
             AND role IN ('peer','player_direct','relay_wrapped','player_wrapped','relay_stun')
             AND coalesce(stream_in_size, 0) <> ?1
             AND coalesce(period_in_ms, 1.0) >= 1.0"
        } else {
            "SELECT 0, 0.0 WHERE 0 AND ?1"
        })?
        .query_map([reply_size], |r| Ok((r.get::<_, i64>(0)?, r.get(1)?)))?
    {
        let (sid, j) = row?;
        jitter.entry(sid).or_default().push(j);
    }
    // Relay endpoints timed to each player, and players blocked, by Steam ID.
    let timed_eps = events_by_player(db, "'relay_timed'")?;
    let blocks = events_by_player(db, "'enforce_block','blocked_by_me'")?;

    // Each player's session states, read once, and every session start
    // (for the unnamed-relay timing rule).
    let mut state_q =
        db.prepare("SELECT t_ns, active FROM p2p_state WHERE steam_id=?1 ORDER BY t_ns")?;
    let mut all_states: Vec<Vec<(i64, bool)>> = Vec::with_capacity(peers.len());
    let mut starts: Vec<(i64, i64)> = Vec::new();
    for (sid, _, _) in &peers {
        let st: Vec<(i64, bool)> = state_q
            .query_map([sid], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? != 0)))?
            .collect::<std::result::Result<_, _>>()?;
        for (a, _) in merge_close(&active_intervals(&st, end_ns), RECONNECT_NS) {
            starts.push((*sid, a));
        }
        all_states.push(st);
    }
    drop(state_q);
    let mut out = Vec::new();
    for ((sid, persona, first), states) in peers.into_iter().zip(all_states) {
        let iv = active_intervals(&states, end_ns);
        let session_s: f64 = iv.iter().map(|(a, b)| (b - a) as f64 / 1e9).sum();
        // Exact samples when there are enough of them, else all.
        let exact: i64 = db
            .prepare_cached("SELECT count(*) FROM rtt WHERE steam_id=?1 AND source='check_id'")?
            .query_row([sid], |r| r.get(0))?;
        let q = if exact >= 10 {
            "SELECT t_ns, rtt_ms, remote_ip, remote_port FROM rtt
             WHERE steam_id=?1 AND source='check_id' ORDER BY t_ns"
        } else {
            "SELECT t_ns, rtt_ms, remote_ip, remote_port FROM rtt
             WHERE steam_id=?1 AND source<>'tcp_estats' ORDER BY t_ns"
        };
        // Only samples during the player's sessions: an endpoint can outlast
        // its session (4 checks 8 min after one ended, older runs).
        let near = merge_close(&iv, RECONNECT_NS);
        let samples: Vec<EpSample> = db
            .prepare_cached(q)?
            .query_map([sid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?
            .into_iter()
            .filter(|(t, _, _, _)| {
                near.is_empty() || near.iter().any(|&(a, b)| (a - LEAD_NS..=b).contains(t))
            })
            .collect();
        let mut timed_relay_ip = None;
        let key = sid.to_string();
        let samples = if samples.is_empty() {
            let (v, ip) = timed_samples(db, sid, &near, &starts)?;
            timed_relay_ip = ip;
            v
        } else {
            let timed = timed_eps.get(&key).map_or(&[][..], Vec::as_slice);
            drop_outlasting(db, timed, &near, samples)?
        };
        let mut v: Vec<f64> = samples.iter().map(|s| s.1).collect();
        let ping = spread(&mut v);
        let spikes = ping.map_or(0, |(med, _, _)| {
            samples.iter().filter(|s| s.1 > med + SPIKE_MS).count()
        });
        let ts: Vec<i64> = samples.iter().map(|s| s.0).collect();
        let stall_ms = longest_stall(&ts, &iv);
        let jitter_ms = jitter.get_mut(&sid).and_then(|v| spread(v)).map(|s| s.0);
        // A relay row with no Valve site placed exactly where the player is
        // was the player's address briefly taken for a relay (runs
        // before the fix that drops such rows): the player was direct.
        let relay: String = db
            .prepare_cached(
                "SELECT CASE WHEN r.site IS NULL AND p.lat IS NOT NULL
                             AND r.lat = p.lat AND r.lon = p.lon THEN 'direct'
                        ELSE coalesce(r.site, '?') END
                 FROM geo r LEFT JOIN geo p ON p.steam_id = r.steam_id AND p.subject = 'peer'
                 WHERE r.steam_id=?1 AND r.subject='relay'",
            )
            .and_then(|mut q| q.query_row([sid], |r| r.get(0)))
            .or_else(|_| relay_from_state(db, sid))?;
        // The relay found by timing (older runs), where Steam named none.
        let relay = match timed_relay_ip.and_then(|ip| ip.parse().ok()) {
            Some(ip) if relay == "?" => {
                crate::valve::site(ip).map_or(relay, |p| p.code.to_string())
            }
            _ => relay,
        };
        let place: String = db
            .query_row(
                "SELECT coalesce(country,'?') FROM geo WHERE steam_id=?1 AND subject='peer'",
                [sid],
                |r| r.get(0),
            )
            .unwrap_or_else(|_| "-".into());
        let blocked = blocks.get(&key).map_or(0, Vec::len);
        let ended = if blocked > 0 {
            "blocked"
        } else if iv.last().is_some_and(|&(_, b)| b == end_ns) {
            "still on at stop"
        } else {
            "left"
        };
        // A blocked player is listed even if the session never went active
        // (in a live test every blocked join was cut while still connecting).
        let listed = session_s >= 1.0 || blocked > 0;
        // With the game reader: a player never in your world is `invisible`
        // if the alert fired (even if still on at stop), else `never joined`
        // instead of `left`; any time in your world lists the player.
        #[cfg(feature = "game")]
        let world_s = world.get(&sid).copied().unwrap_or(0.0);
        #[cfg(feature = "game")]
        let ended = match ended {
            "blocked" => ended,
            _ if game && world_s == 0.0 && invisible.contains(&sid) => "invisible",
            "left" if game && world_s == 0.0 => "never joined",
            _ => ended,
        };
        #[cfg(feature = "game")]
        let listed = listed || world_s != 0.0;
        if !listed {
            continue;
        }
        #[cfg(feature = "game")]
        let (character, how) = chars
            .remove(&sid)
            .unwrap_or_else(|| ("-".into(), Credit::Own));
        out.push(Row {
            steam_id: sid,
            name: persona.unwrap_or_else(|| "?".into()),
            #[cfg(feature = "game")]
            character,
            #[cfg(feature = "game")]
            paired: how == Credit::Paired,
            #[cfg(feature = "game")]
            altered: how == Credit::Altered,
            #[cfg(feature = "game")]
            id_mismatch: mismatched.contains(&sid),
            first_ns: first,
            session_s,
            #[cfg(feature = "game")]
            world_s,
            ping,
            spikes,
            stall_ms,
            jitter_ms,
            relay,
            place,
            ended,
        });
    }
    Ok(out)
}

/// Terminal columns a character takes: 2 for East Asian wide characters
/// (Chinese, Japanese, Korean, full-width forms, most emoji), 0 for
/// combining marks and zero-width characters, else 1. A small table instead
/// of a dependency; it covers the names seen online.
fn char_width(c: char) -> usize {
    match c as u32 {
        0x0300..=0x036F | 0x200B..=0x200F | 0x20D0..=0x20FF | 0xFE00..=0xFE0F => 0,
        0x1100..=0x115F
        | 0x2E80..=0x303E
        | 0x3041..=0x33FF
        | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xA000..=0xA4CF
        | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF
        | 0xFE30..=0xFE4F
        | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6
        | 0x1F300..=0x1F64F
        | 0x1F900..=0x1F9FF
        | 0x20000..=0x3FFFD => 2,
        _ => 1,
    }
}

fn str_width(s: &str) -> usize {
    s.chars().map(char_width).sum()
}

/// `s` cut to at most `w` terminal columns (a wide character that would
/// straddle the edge is left out).
fn trunc(s: &str, w: usize) -> String {
    let mut used = 0;
    s.chars()
        .take_while(|&c| {
            used += char_width(c);
            used <= w
        })
        .collect()
}

/// `s` cut to `w` columns and padded with spaces to exactly `w`, so wide
/// characters don't push the following columns out of line.
fn cell(s: &str, w: usize) -> String {
    let t = trunc(s, w);
    let pad = w - str_width(&t);
    format!("{t}{}", " ".repeat(pad))
}

/// The character column, `name SLnnn`, cut in the name so the soul level
/// always shows (e.g. a 16-character name).
#[cfg(feature = "game")]
fn char_cell(s: &str, w: usize) -> String {
    if str_width(s) <= w {
        return cell(s, w);
    }
    match s.rfind(" SL") {
        Some(i) if str_width(&s[i..]) < w => {
            let suffix = &s[i..];
            let name = trunc(&s[..i], w - str_width(suffix));
            cell(&format!("{}{suffix}", name.trim_end()), w)
        }
        _ => cell(s, w),
    }
}

fn dur(s: f64) -> String {
    // Round once, then split, so 359.6 s reads 6m00s, not 5m60s.
    let s = s.round() as i64;
    match s {
        ..=0 => "-".into(),
        1..=59 => format!("{s}s"),
        _ => format!("{}m{:02}s", s / 60, s % 60),
    }
}

pub fn render(rows: &[Row]) -> String {
    let mut s = format!("{:<16} ", "player");
    // The game reader's columns, `character` and `world`.
    #[cfg(feature = "game")]
    s.push_str(&format!("{:<20} ", "character"));
    s.push_str(&format!("{:>8} ", "session"));
    #[cfg(feature = "game")]
    s.push_str(&format!("{:>8} ", "world"));
    s.push_str(&format!(
        "{:>16} {:>6} {:>7} {:>5} {:<6} {:<18} {}\n",
        "ping med/p95/max", "spikes", "stall", "jit", "relay", "place", "ended"
    ));
    for r in rows {
        let ping = r
            .ping
            .map_or("-".into(), |(a, b, c)| format!("{a:.0}/{b:.0}/{c:.0}"));
        s.push_str(&format!("{} ", cell(&r.name, 16)));
        #[cfg(feature = "game")]
        {
            let mark = if r.altered {
                crate::gameview::ALTERED_MARK
            } else if r.paired {
                crate::gameview::PAIRED_MARK
            } else {
                ""
            };
            s.push_str(&format!(
                "{} ",
                char_cell(&format!("{mark}{}", r.character), 20)
            ));
        }
        s.push_str(&format!("{:>8} ", dur(r.session_s)));
        #[cfg(feature = "game")]
        s.push_str(&format!("{:>8} ", dur(r.world_s)));
        s.push_str(&format!(
            "{:>16} {:>6} {:>7} {:>5} {:<6} {} {}\n",
            ping,
            r.spikes,
            r.stall_ms
                .filter(|g| *g > STALL_SHOWN_MS)
                .map_or("-".into(), |g| format!("{:.1}s", g / 1e3)),
            r.jitter_ms.map_or("-".into(), |j| format!("{j:.1}")),
            trunc(&r.relay, 6),
            cell(&r.place, 18),
            r.ended
        ));
    }
    s.push_str(&format!(
        "ping in ms; spikes = samples {SPIKE_MS:.0}+ ms above the player's median; stall = longest gap between ping samples in session, when over 2 s; jit = stream jitter median (ms)\n"
    ));
    #[cfg(feature = "game")]
    if rows.iter().any(|r| r.altered) {
        s.push_str(ALTERED_NOTE);
    }
    #[cfg(feature = "game")]
    if rows.iter().any(|r| r.paired) {
        s.push_str(PAIRED_NOTE);
    }
    s
}

/// One note per listed player with an `ID mismatch` ([`Row::id_mismatch`]),
/// in the table's order (`game` feature). The ID the slot reported is
/// never printed.
#[cfg(feature = "game")]
fn mismatch_notes(rows: &[Row]) -> Vec<String> {
    rows.iter()
        .filter(|r| r.id_mismatch)
        .map(|r| {
            format!(
                "ID mismatch: {} (the game listed this player under another ID; possibly spoofed)",
                r.name
            )
        })
        .collect()
}
/// `ds3sm-cli summary <run>`, and the monitor's end-of-run print.
pub fn print(path: &Path) -> Result<()> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let rows = rows(&db)?;
    if rows.is_empty() {
        println!("summary: no players in this run");
    } else {
        print!("{}", render(&rows));
    }
    for (name, d) in one_sided(&db)? {
        println!("one-sided path: {name} ({d}): each side's own ping timed a different loop");
    }
    #[cfg(feature = "game")]
    for line in mismatch_notes(&rows) {
        println!("{line}");
    }
    let n = unmatched_wrapped(&db)?;
    if n > 0 {
        println!(
            "{n} wrapped game stream(s) arrived from an address never matched to a player (traffic role player_wrapped, no steam_id)"
        );
    }
    if let Some(note) = address_note(&db) {
        println!("{note}");
    }
    Ok(())
}

/// The line that says a run file stores tokens instead of network
/// addresses (`store::Addresses`); `None` for a run that stores them.
pub fn address_note(db: &Connection) -> Option<&'static str> {
    (Addresses::of(db) == Addresses::Hashed).then_some(
        "addresses: this run file stores no network addresses of other parties, only tokens",
    )
}

const THEIRS_DIRECT: &str = "their packets direct, yours relayed";
const YOURS_DIRECT: &str = "your packets direct, theirs relayed";

/// Players whose session ran one-sided (event `one_sided`) for at least
/// `ONE_SIDED_HOLD_NS` at a time: their packets direct and this PC's
/// relayed, or the reverse. One line per player; both directions held means
/// the path changed direction. Shorter stretches are Steam switching paths
/// (0.5–10 s each in one run), not a one-sided path, so earlier runs that logged
/// them are judged the same way.
pub fn one_sided(db: &Connection) -> Result<Vec<(String, String)>> {
    // (player, direction, start, end) for each stretch.
    let mut stretches: Vec<(String, &'static str, i128, i128)> = Vec::new();
    let run_end: i128 = db
        .query_row("SELECT max(t_ns) FROM event", [], |r| {
            r.get::<_, Option<i64>>(0)
        })?
        .map_or(0, i128::from);
    let mut q = db.prepare(
        "SELECT CAST(substr(e.detail, 1, instr(e.detail, ' ') - 1) AS INTEGER),
                coalesce(p.persona, '?'), p.last_seen_ns,
                substr(e.detail, instr(e.detail, ' ') + 1), e.t_ns
         FROM event e LEFT JOIN peer p ON p.steam_id = CAST(substr(e.detail, 1, instr(e.detail, ' ') - 1) AS INTEGER)
         WHERE e.kind = 'one_sided'
         ORDER BY 1, e.t_ns",
    )?;
    let rows = q.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<i64>>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, i64>(4)?,
        ))
    })?;
    // The open stretch: player ID, name, end if never closed, direction, start.
    let mut open: Option<(i64, String, i128, &'static str, i128)> = None;
    for row in rows {
        let (id, name, last_seen, what, t) = row?;
        let t = i128::from(t);
        if let Some((oid, oname, oend, d, start)) = open.take() {
            let end = if oid == id { t } else { oend };
            stretches.push((oname, d, start, end));
        }
        let d = match what.as_str() {
            "yours_direct" => YOURS_DIRECT,
            "theirs_direct" => THEIRS_DIRECT,
            _ => continue,
        };
        let end = last_seen.map_or(run_end, i128::from).max(t);
        open = Some((id, name, end, d, t));
    }
    if let Some((_, name, end, d, start)) = open {
        stretches.push((name, d, start, end));
    }
    stretches.retain(|(_, _, start, end)| end - start >= crate::monitor::ONE_SIDED_HOLD_NS);
    stretches.sort_by_key(|s| s.2);
    let mut held: Vec<(String, &'static str)> = stretches
        .into_iter()
        .map(|(name, d, _, _)| (name, d))
        .collect();
    if held.is_empty() {
        held = one_sided_from_traffic(db)?;
    }
    Ok(merge_directions(held))
}

/// Runs before the `one_sided` event: a player's direct stream in (game
/// rate, this PC sending it next to nothing) while this PC's game sends went
/// to a relay endpoint attributed to the same player, in traffic rows (one
/// per 5 s window) running back to back for the hold: the first row's window
/// starts 5 s before it, so a span of 15 s covers 20 s.
fn one_sided_from_traffic(db: &Connection) -> Result<Vec<(String, &'static str)>> {
    const ROW_NS: i128 = 5_000_000_000;
    const GAP_NS: i128 = 6_000_000_000;
    // A relay row this close to a direct row counts as at the same time.
    const NEAR_NS: i64 = 6_000_000_000;
    // Two plain passes matched in memory: a correlated subquery over
    // `traffic` by Steam ID took 4 s on a large run file without an index.
    let mut relay_ts: HashMap<i64, Vec<i64>> = HashMap::new();
    for row in db
        .prepare(
            "SELECT steam_id, t_ns FROM traffic
             WHERE role IN ('relay_stun', 'peer') AND pps_out >= 8 AND steam_id IS NOT NULL
             ORDER BY steam_id, t_ns",
        )?
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?
    {
        let (id, t) = row?;
        relay_ts.entry(id).or_default().push(t);
    }
    // A player can have several direct endpoints at once, one row each: the
    // stream in is judged on their sum per timestamp, so a stream spread
    // over two ports at 5 pps each reads as 10 pps; "next to nothing" out on
    // the busiest one, since each endpoint carries its own checks (about 2
    // pps), which summed over several would pass the bar alone.
    let mut q = db.prepare(
        "SELECT d.steam_id, coalesce(p.persona, '?'), d.t_ns FROM traffic d
         LEFT JOIN (SELECT steam_id, max(persona) AS persona FROM peer GROUP BY steam_id) p
           ON p.steam_id = d.steam_id
         WHERE d.role = 'player_direct' AND d.steam_id IS NOT NULL
         GROUP BY d.steam_id, d.t_ns
         HAVING sum(d.pps_in) >= 8 AND max(d.pps_out) < 5
         ORDER BY d.steam_id, d.t_ns",
    )?;
    let rows = q.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })?;
    let mut out = Vec::new();
    // Current run of rows: player ID, name, first row, last row.
    let mut run: Option<(i64, String, i128, i128)> = None;
    for row in rows {
        let (id, name, t) = row?;
        // Sorted relay times: the first at or after `t - NEAR_NS` decides.
        let relayed = relay_ts.get(&id).is_some_and(|ts| {
            let i = ts.partition_point(|&r| r < t - NEAR_NS);
            ts.get(i).is_some_and(|&r| r <= t + NEAR_NS)
        });
        if !relayed {
            continue;
        }
        let t = i128::from(t);
        run = match run.take() {
            Some((rid, rname, first, last)) if rid == id && t - last <= GAP_NS => {
                Some((rid, rname, first, t))
            }
            _ => Some((id, name, t, t)),
        };
        if let Some((_, rname, first, last)) = &run
            && last - first + ROW_NS >= crate::monitor::ONE_SIDED_HOLD_NS
            && !out.iter().any(|(n, _)| n == rname)
        {
            out.push((rname.clone(), THEIRS_DIRECT));
        }
    }
    Ok(out)
}

/// One line per player, in the order first held; a player held both ways
/// changed direction during the run.
fn merge_directions(held: Vec<(String, &'static str)>) -> Vec<(String, String)> {
    let mut out: Vec<(String, Vec<&'static str>)> = Vec::new();
    for (name, d) in held {
        match out.iter_mut().find(|(n, _)| *n == name) {
            Some((_, ds)) if !ds.contains(&d) => ds.push(d),
            Some(_) => {}
            None => out.push((name, vec![d])),
        }
    }
    out.into_iter()
        .map(|(name, ds)| {
            let text = match ds.as_slice() {
                [d] => (*d).to_string(),
                _ => format!("changed direction: first {}, later {}", ds[0], ds[1]),
            };
            (name, text)
        })
        .collect()
}

/// Packets/s above which an unmatched wrapped stream is game data, not a
/// player's stray checks (Steam checks about twice a second).
const WRAPPED_GAME_PPS: f64 = 5.0;

/// Wrapped streams logged without a player that carried game-rate traffic
/// and whose address never got a player in the run (on any port: a player
/// can move port before the link): game traffic no player was credited
/// with. Runs before the `player_wrapped` rows give 0.
pub fn unmatched_wrapped(db: &Connection) -> Result<usize> {
    let links: i64 = db.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='player_link'",
        [],
        |r| r.get(0),
    )?;
    let linked = if links > 0 {
        "OR EXISTS (SELECT 1 FROM player_link l WHERE l.ip = u.remote_ip)"
    } else {
        ""
    };
    Ok(db.query_row(
        &format!(
            "SELECT count(DISTINCT remote_ip || ':' || remote_port) FROM traffic u
             WHERE u.role = 'player_wrapped' AND u.steam_id IS NULL AND u.pps_in >= ?1
               AND NOT (EXISTS (SELECT 1 FROM traffic o WHERE o.role = 'player_wrapped'
                     AND o.steam_id IS NOT NULL AND o.remote_ip = u.remote_ip) {linked})"
        ),
        [WRAPPED_GAME_PPS],
        |r| r.get::<_, i64>(0),
    )? as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: i64 = 1_000_000_000;

    /// Seen in a session: 2 s on the Dubai relay while connecting, then 23
    /// minutes direct, read `dxb`. The active time decides.
    #[test]
    fn relay_column_follows_the_active_path() {
        let relay = Some("185.25.183.10".parse().unwrap());
        let player = Some("203.0.113.7".parse().unwrap());
        let rows = [
            (0, false, None, false),
            (S, false, relay, false),
            (3 * S, true, player, false),
            (1_400 * S, false, player, false),
        ];
        assert_eq!(relay_by_active_time(&rows).as_deref(), Some("direct"));
        // Active on the relay for most of the time: its site.
        let rows = [
            (0, true, player, false),
            (2 * S, true, relay, true),
            (600 * S, false, relay, true),
        ];
        assert_eq!(relay_by_active_time(&rows).as_deref(), Some("dxb"));
        // Never active: no answer, so the older rule applies.
        assert_eq!(relay_by_active_time(&[(0, false, relay, true)]), None);
    }

    /// A run that ended without a final event (a crash): a session that
    /// went active after the last event still counts up to the run's last
    /// record, never backwards.
    #[test]
    fn a_run_cut_short_keeps_its_open_session() {
        use crate::model::{P2PState, RttSample, RttSource, SteamId};
        use crate::store::Store;
        use std::net::{Ipv4Addr, SocketAddrV4};
        let dir = std::env::temp_dir().join(format!("ds3sm-summary-cut-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("run.sqlite");
        let st = Store::open(&path).unwrap();
        let id = SteamId(76561198000000001);
        let ep = SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 9), 50000);
        st.upsert_peer(id, Some("Solaire"), 0).unwrap();
        // The last event, then the session and its samples.
        st.event((10 * S) as i128, "note", "").unwrap();
        st.insert_state(
            (100 * S) as i128,
            id,
            &P2PState {
                active: true,
                connecting: false,
                error: 0,
                using_relay: false,
                bytes_queued: 0,
                packets_queued: 0,
                remote: Some(ep),
            },
        )
        .unwrap();
        st.insert_rtt(
            Some(id),
            ep,
            &RttSample {
                t_ns: (400 * S) as i128,
                rtt_ms: 80.0,
                source: RttSource::CheckId,
            },
        )
        .unwrap();
        drop(st);
        let db = Connection::open(&path).unwrap();
        let r = rows(&db).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].session_s, 300.0);
    }

    #[test]
    fn durations_round_before_splitting() {
        assert_eq!(dur(359.6), "6m00s");
        assert_eq!(dur(59.4), "59s");
        assert_eq!(dur(0.0), "-");
    }

    #[test]
    fn wide_names_keep_columns_aligned() {
        // Four CJK characters take 8 columns, padded to 16.
        assert_eq!(str_width(&cell("测试名字", 16)), 16);
        assert_eq!(str_width(&cell("테스트 이름", 16)), 16);
        // A wide character that would straddle the edge is left out.
        assert_eq!(trunc("测试用的名字很长啊", 5), "测试");
        // Combining marks take no column.
        assert_eq!(str_width("( \u{361}° \u{35c}ʖ \u{361}°)"), 8);
        assert_eq!(cell("Alice", 8), "Alice   ");
    }

    #[cfg(feature = "game")]
    #[test]
    fn character_cut_keeps_the_soul_level() {
        assert_eq!(
            char_cell("Knight of Astora SL125", 20),
            "Knight of Asto SL125"
        );
        assert_eq!(
            char_cell("Praise the sun! SL120", 20),
            "Praise the sun SL120"
        );
        assert_eq!(char_cell("Dusk SL142", 20), "Dusk SL142          ");
        assert_eq!(char_cell("-", 3), "-  ");
    }

    #[test]
    fn spread_and_stalls() {
        let mut v = vec![210.0, 200.0, 205.0, 300.0];
        let (m, p95, max) = spread(&mut v).unwrap();
        assert_eq!((m, max), (210.0, 300.0));
        assert!(p95 >= 210.0);
        let iv = active_intervals(&[(0, true), (10 * S, false), (20 * S, true)], 30 * S);
        assert_eq!(iv, vec![(0, 10 * S), (20 * S, 30 * S)]);
        // A 4 s hole inside a session; the gap between sessions doesn't count.
        let ts = [S, 2 * S, 6 * S, 7 * S, 21 * S, 22 * S];
        assert_eq!(longest_stall(&ts, &iv), Some(4000.0));
        // Seen in a run: Steam dropped the session for 0.5 s inside a 5.8 s
        // stall.
        let iv = active_intervals(
            &[(0, true), (10 * S, false), (10 * S + S / 2, true)],
            20 * S,
        );
        let ts = [6 * S, 7 * S, 12 * S + 800_000_000, 13 * S];
        assert_eq!(longest_stall(&ts, &iv), Some(5800.0));
    }

    #[test]
    fn a_run_file_summarises() {
        use crate::model::{P2PState, RttSample, RttSource, SteamId};
        use crate::store::Store;
        use std::net::{Ipv4Addr, SocketAddrV4};
        let dir = std::env::temp_dir().join(format!("ds3sm-summary-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("run.sqlite");
        let st = Store::open(&path).unwrap();
        let id = SteamId(76561198000000001);
        let ep = SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 9), 50000);
        st.upsert_peer(id, Some("Solaire"), 0).unwrap();
        let state = |active| P2PState {
            active,
            connecting: false,
            error: 0,
            using_relay: false,
            bytes_queued: 0,
            packets_queued: 0,
            remote: Some(ep),
        };
        st.insert_state(0, id, &state(true)).unwrap();
        for i in 0..20 {
            let rtt = if i == 10 { 260.0 } else { 200.0 };
            st.insert_rtt(
                Some(id),
                ep,
                &RttSample {
                    t_ns: (i * S / 2) as i128,
                    rtt_ms: rtt,
                    source: RttSource::CheckId,
                },
            )
            .unwrap();
        }
        st.insert_state((60 * S) as i128, id, &state(false))
            .unwrap();
        st.event(S as i128, "game_join", &format!("slot 1 {} Solaire", id.0))
            .unwrap();
        st.event((59 * S) as i128, "game_leave", "slot 1 ..0001 So..")
            .unwrap();
        // Two players with a session over 60 s and no game slot: one the
        // invisible alert fired for, one that simply never joined (both once
        // read "left").
        let ghost = SteamId(76561198000000002);
        let shy = SteamId(76561198000000003);
        for (p, name) in [(ghost, "Ghost"), (shy, "Shy")] {
            st.upsert_peer(p, Some(name), 0).unwrap();
            st.insert_state(0, p, &state(true)).unwrap();
            st.insert_state((80 * S) as i128, p, &state(false)).unwrap();
        }
        st.event((22 * S) as i128, "invisible", &format!("{} 2 29", ghost.0))
            .unwrap();
        st.event((90 * S) as i128, "stop", "").unwrap();
        drop(st);
        let db = Connection::open(&path).unwrap();
        let r = rows(&db).unwrap();
        let ended = |n: &str| r.iter().find(|x| x.name == n).map(|x| x.ended);
        // Without the game reader there is no world time to tell them apart.
        if cfg!(feature = "game") {
            assert_eq!(ended("Ghost"), Some("invisible"));
            assert_eq!(ended("Shy"), Some("never joined"));
        } else {
            assert_eq!(ended("Ghost"), Some("left"));
            assert_eq!(ended("Shy"), Some("left"));
        }
        let r: Vec<Row> = r.into_iter().filter(|x| x.name == "Solaire").collect();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].name, "Solaire");
        assert_eq!(r[0].ping.map(|p| p.0), Some(200.0));
        assert_eq!(r[0].spikes, 1);
        assert_eq!(r[0].ended, "left");
        assert!((r[0].session_s - 60.0).abs() < 0.01);
        assert!(render(&r).contains("200/"));
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A slot whose ID is not a Steam session, paired by timing with the
    /// player's session (`game_paired`): the stay is that player's, with the
    /// slot's character marked, world time and `left`; one legend line. A
    /// pairing proven wrong (`game_unpaired`) credits nothing to the session.
    #[cfg(feature = "game")]
    #[test]
    fn a_paired_stay_counts_for_the_paired_player() {
        use crate::game::{PlayerData, SessionPlayer};
        use crate::model::{P2PState, SteamId};
        use crate::store::Store;
        let dir = std::env::temp_dir().join(format!("ds3sm-summary-paired-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("run.sqlite");
        let st = Store::open(&path).unwrap();
        let a = SteamId(76561198000000101);
        let b = SteamId(76561198000000102);
        let (x, y) = (0x0111_4881_0000_0201_u64, 0x0111_4881_0000_0202_u64);
        let state = |active| P2PState {
            active,
            connecting: false,
            error: 0,
            using_relay: false,
            bytes_queued: 0,
            packets_queued: 0,
            remote: None,
        };
        for (p, name) in [(a, "Alpha"), (b, "Beta")] {
            st.upsert_peer(p, Some(name), 0).unwrap();
            st.insert_state(0, p, &state(true)).unwrap();
            st.insert_state((100 * S) as i128, p, &state(false))
                .unwrap();
        }
        let slot = |n, name: &str, id: u64| SessionPlayer {
            slot: n,
            character_type: 0,
            team_type: 1,
            data: PlayerData {
                name: name.into(),
                steam_id: Some(SteamId(id)),
                steam_id_text: format!("{id:016x}"),
                soul_level: 120,
                ..Default::default()
            },
            net_handle: None,
        };
        let ev = |t: i64, kind: &str, d: String| st.event((t * S) as i128, kind, &d).unwrap();
        st.insert_game_player((20 * S) as i128, &slot(1, "Modded", x), "no_session", None)
            .unwrap();
        ev(20, "game_join", format!("slot 1 {x} Modded"));
        ev(30, "game_paired", format!("slot 1 {x} {} Modded", a.0));
        ev(98, "game_leave", format!("slot 1 {x:016x} Modded"));
        st.insert_game_player((25 * S) as i128, &slot(2, "Wrong", y), "no_session", None)
            .unwrap();
        ev(25, "game_join", format!("slot 2 {y} Wrong"));
        ev(35, "game_paired", format!("slot 2 {y} {} Wrong", b.0));
        ev(40, "game_unpaired", format!("slot 2 {} id_confirmed", b.0));
        ev(90, "game_leave", format!("slot 2 {y:016x} Wrong"));
        ev(110, "stop", String::new());
        drop(st);
        let db = Connection::open(&path).unwrap();
        let r = rows(&db).unwrap();
        let row = |n: &str| r.iter().find(|x| x.name == n).unwrap();
        assert_eq!(row("Alpha").character, "Modded SL120");
        assert!(row("Alpha").paired);
        assert!((row("Alpha").world_s - 78.0).abs() < 0.01);
        assert_eq!(row("Alpha").ended, "left");
        assert_eq!(row("Beta").character, "-");
        assert!(!row("Beta").paired);
        assert_eq!(row("Beta").ended, "never joined");
        let text = render(&r);
        assert!(text.contains("~Modded SL120 "), "{text}");
        assert!(text.ends_with(PAIRED_NOTE));
        let plain: Vec<Row> = r.into_iter().filter(|x| x.name == "Beta").collect();
        assert!(!render(&plain).contains(PAIRED_NOTE));
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A slot the connection list matched while it reported another ID
    /// (`game_id_altered`): the stay is the connection's player's, with the
    /// slot's character marked `!`, world time and `left`, even where the
    /// same stay was also paired by timing with someone else; the ID the
    /// slot reported is never printed. An `unproven` one counts for nobody,
    /// nor does one a later `game_id_conflict` of the stay ended.
    #[cfg(feature = "game")]
    #[test]
    fn an_altered_stay_counts_for_the_connections_player() {
        use crate::game::{PlayerData, SessionPlayer};
        use crate::model::{P2PState, SteamId};
        use crate::store::Store;
        let dir =
            std::env::temp_dir().join(format!("ds3sm-summary-altered-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("run.sqlite");
        let st = Store::open(&path).unwrap();
        let (a, b, c) = (
            SteamId(76561198000000101),
            SteamId(76561198000000102),
            SteamId(76561198000000103),
        );
        let (x, y) = (0x0111_4881_0000_0201_u64, 0x0111_4881_0000_0202_u64);
        let state = |active| P2PState {
            active,
            connecting: false,
            error: 0,
            using_relay: false,
            bytes_queued: 0,
            packets_queued: 0,
            remote: None,
        };
        for (p, name) in [(a, "Alpha"), (b, "Beta"), (c, "Gamma")] {
            st.upsert_peer(p, Some(name), 0).unwrap();
            st.insert_state(0, p, &state(true)).unwrap();
            st.insert_state((100 * S) as i128, p, &state(false))
                .unwrap();
        }
        let slot = |n, name: &str, id: u64| SessionPlayer {
            slot: n,
            character_type: 0,
            team_type: 1,
            data: PlayerData {
                name: name.into(),
                steam_id: Some(SteamId(id)),
                steam_id_text: format!("{id:016x}"),
                soul_level: 120,
                ..Default::default()
            },
            net_handle: Some(10),
        };
        let ev = |t: i64, kind: &str, d: String| st.event((t * S) as i128, kind, &d).unwrap();
        st.insert_game_player(
            (20 * S) as i128,
            &slot(1, "Modded", x),
            "no_session",
            Some(a),
        )
        .unwrap();
        ev(20, "game_join", format!("slot 1 {x} Modded"));
        // Paired by timing with B first, then matched exactly to A.
        ev(30, "game_paired", format!("slot 1 {x} {} Modded", b.0));
        ev(31, "game_conn_ok", "2".into());
        // The connection list's own entries credit nobody with the world.
        for id in [a, b, c] {
            ev(31, "game_conn_entry", id.0.to_string());
        }
        ev(
            31,
            "game_id_altered",
            format!("slot 1 {} {x} inst 14881", a.0),
        );
        ev(95, "game_conn_gone", b.0.to_string());
        ev(98, "game_leave", format!("slot 1 {x:016x} Modded"));
        st.insert_game_player(
            (25 * S) as i128,
            &slot(2, "Other", y),
            "no_session",
            Some(c),
        )
        .unwrap();
        ev(25, "game_join", format!("slot 2 {y} Other"));
        ev(
            26,
            "game_id_altered",
            format!("slot 2 {} {y} inst 14881 unproven", c.0),
        );
        ev(90, "game_leave", format!("slot 2 {y:016x} Other"));
        // Matched, then a conflict ended the match: credited to nobody new.
        ev(40, "game_join", format!("slot 3 {y} Later"));
        ev(
            41,
            "game_id_altered",
            format!("slot 3 {} {y} inst 14881", c.0),
        );
        ev(50, "game_id_conflict", "slot 3".into());
        ev(60, "game_leave", format!("slot 3 {y:016x} Later"));
        ev(110, "stop", String::new());
        drop(st);
        let db = Connection::open(&path).unwrap();
        let r = rows(&db).unwrap();
        let row = |n: &str| r.iter().find(|x| x.name == n).unwrap();
        assert_eq!(row("Alpha").character, "Modded SL120");
        assert!(row("Alpha").altered && !row("Alpha").paired);
        assert!((row("Alpha").world_s - 78.0).abs() < 0.01);
        assert_eq!(row("Alpha").ended, "left");
        assert_eq!(row("Beta").character, "-");
        assert_eq!(row("Beta").ended, "never joined");
        assert_eq!(row("Gamma").character, "-");
        assert!(!row("Gamma").altered);
        assert_eq!(row("Gamma").ended, "never joined");
        assert_eq!((row("Beta").world_s, row("Gamma").world_s), (0.0, 0.0));
        let text = render(&r);
        assert!(text.contains("!Modded SL120 "), "{text}");
        assert!(text.ends_with(ALTERED_NOTE), "{text}");
        assert!(!text.contains(PAIRED_NOTE));
        for own in [x, y] {
            assert!(!text.contains(&own.to_string()), "{text}");
            assert!(!text.contains(&format!("{own:016x}")), "{text}");
        }
        assert!(ALTERED_NOTE.starts_with(&format!("character {} ", crate::gameview::ALTERED_MARK)));
        assert_eq!(
            mismatch_notes(&r),
            ["ID mismatch: Alpha (the game listed this player under another ID; possibly spoofed)"]
        );
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A run with `game_slot_id`, where a modified slot reports Beta's real
    /// ID while Beta is not in the session (a copied ID) and the connection
    /// list names Alpha: the stay is Alpha's, with the character of the
    /// stay's own row (not Beta's character), marked `!`, one note for
    /// Alpha; Beta keeps its own stay and character. A second modified
    /// slot reports Beta's ID while Beta is live, its connection naming
    /// Gamma (a conflict): credited to nobody, so neither Beta nor Gamma
    /// gets its time or character. The same run without `game_slot_id`
    /// (older runs) labels the altered stay from its own row too.
    #[cfg(feature = "game")]
    #[test]
    fn stays_follow_the_logged_identity_and_their_own_row() {
        use crate::game::{PlayerData, SessionPlayer};
        use crate::model::{P2PState, SteamId};
        use crate::store::Store;
        let (a, b, c) = (
            SteamId(76561198000000101),
            SteamId(76561198000000102),
            SteamId(76561198000000103),
        );
        let state = |active| P2PState {
            active,
            connecting: false,
            error: 0,
            using_relay: false,
            bytes_queued: 0,
            packets_queued: 0,
            remote: None,
        };
        let slot = |n, name: &str, id: SteamId, sl| SessionPlayer {
            slot: n,
            character_type: 0,
            team_type: 1,
            data: PlayerData {
                name: name.into(),
                steam_id: Some(id),
                steam_id_text: format!("{:016x}", id.0),
                soul_level: sl,
                ..Default::default()
            },
            net_handle: Some(10),
        };
        for with_ids in [true, false] {
            let dir = std::env::temp_dir().join(format!(
                "ds3sm-summary-resolved-{with_ids}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            let path = dir.join("run.sqlite");
            let st = Store::open(&path).unwrap();
            for (p, name) in [(a, "Alpha"), (b, "Beta"), (c, "Gamma")] {
                st.upsert_peer(p, Some(name), 0).unwrap();
            }
            for (p, on, off) in [(b, 0, 40), (a, 50, 100), (b, 60, 100), (c, 60, 100)] {
                st.insert_state((on * S) as i128, p, &state(true)).unwrap();
                st.insert_state((off * S) as i128, p, &state(false))
                    .unwrap();
            }
            let ev = |t: i64, kind: &str, d: String| st.event((t * S) as i128, kind, &d).unwrap();
            let row = |t: i64, s: &SessionPlayer| {
                st.insert_game_player((t * S) as i128, s, "ok", None)
                    .unwrap()
            };
            // Beta's own stay, then the copy of Beta's ID on Alpha's slot.
            row(5, &slot(1, "Real", b, 50));
            ev(5, "game_join", format!("slot 1 {b} Real"));
            if with_ids {
                ev(5, "game_slot_id", format!("slot 1 {b} own"));
            }
            ev(35, "game_leave", format!("slot 1 {:016x} Real", b.0));
            row(55, &slot(2, "Copy", b, 99));
            ev(55, "game_join", format!("slot 2 {b} Copy"));
            ev(55, "game_conn_ok", "1".into());
            ev(
                55,
                "game_id_altered",
                format!("slot 2 {a} {b} inst 1 standard"),
            );
            if with_ids {
                ev(55, "game_slot_id", format!("slot 2 {a} conn"));
            }
            ev(95, "game_leave", format!("slot 2 {:016x} Copy", b.0));
            // The copy while Beta is live: a conflict.
            row(65, &slot(3, "Clash", b, 77));
            ev(65, "game_join", format!("slot 3 {b} Clash"));
            ev(65, "game_id_conflict", "slot 3".into());
            if with_ids {
                ev(65, "game_slot_id", "slot 3 - conflict".into());
            }
            ev(90, "game_leave", format!("slot 3 {:016x} Clash", b.0));
            ev(110, "stop", String::new());
            drop(st);
            let db = Connection::open(&path).unwrap();
            let r = rows(&db).unwrap();
            let get = |n: &str| r.iter().find(|x| x.name == n).unwrap();
            assert_eq!(get("Alpha").character, "Copy SL99", "{with_ids}");
            assert!(get("Alpha").altered && get("Alpha").id_mismatch);
            assert!((get("Alpha").world_s - 40.0).abs() < 0.01);
            assert_eq!(
                mismatch_notes(&r),
                [
                    "ID mismatch: Alpha (the game listed this player under another ID; possibly spoofed)"
                ]
            );
            let text = render(&r);
            assert!(text.contains("!Copy SL99 "), "{text}");
            assert!(!text.contains(&b.to_string()), "{text}");
            if with_ids {
                // Beta: its own stay only; Gamma: nothing.
                assert_eq!(get("Beta").character, "Real SL50");
                assert!((get("Beta").world_s - 30.0).abs() < 0.01);
                assert_eq!(get("Gamma").character, "-");
                assert_eq!(get("Gamma").ended, "never joined");
                assert_eq!(get("Gamma").world_s, 0.0);
            } else {
                // Older runs: the reported ID's stays and latest character.
                assert!((get("Beta").world_s - 55.0).abs() < 0.01);
                assert_eq!(get("Beta").character, "Clash SL77");
            }
            drop(db);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// Seen in a run: path switches flagged a session one-sided for 0.5–10 s at a time,
    /// in both directions; only stretches of 20 s or more count, one line
    /// per player.
    #[test]
    fn one_sided_lists_only_held_stretches_once_per_player() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE peer (steam_id INTEGER, persona TEXT, first_seen_ns INTEGER, last_seen_ns INTEGER);
             CREATE TABLE event (t_ns INTEGER, kind TEXT, detail TEXT);
             CREATE TABLE traffic (t_ns INTEGER, steam_id INTEGER, role TEXT, pps_in REAL, pps_out REAL);
             INSERT INTO peer VALUES (1, 'flicker', 0, 900000000000), (2, 'held', 0, 900000000000),
                                     (3, 'both', 0, 900000000000), (4, 'to the end', 0, 300000000000);",
        )
        .unwrap();
        let ev = |t: i64, d: &str| {
            db.execute(
                "INSERT INTO event VALUES (?1, 'one_sided', ?2)",
                rusqlite::params![t, d],
            )
            .unwrap();
        };
        // Short flickers both ways: none listed.
        ev(10 * S, "1 theirs_direct");
        ev(18 * S, "1 0");
        ev(20 * S, "1 yours_direct");
        ev(22 * S, "1 0");
        // Held 60 s.
        ev(100 * S, "2 theirs_direct");
        ev(160 * S, "2 0");
        // Held both ways, direction switched without a clear (older runs).
        ev(200 * S, "3 yours_direct");
        ev(230 * S, "3 theirs_direct");
        ev(260 * S, "3 0");
        // Never cleared: runs to the player's last sighting (30 s).
        ev(270 * S, "4 theirs_direct");
        ev(900 * S, "9 stop");
        assert_eq!(
            one_sided(&db).unwrap(),
            vec![
                ("held".to_string(), THEIRS_DIRECT.to_string()),
                (
                    "both".to_string(),
                    format!("changed direction: first {YOURS_DIRECT}, later {THEIRS_DIRECT}")
                ),
                ("to the end".to_string(), THEIRS_DIRECT.to_string()),
            ]
        );
    }

    /// Runs before the event: back-to-back traffic rows for 20 s count, a
    /// single row does not.
    #[test]
    fn one_sided_from_traffic_needs_the_hold() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE peer (steam_id INTEGER, persona TEXT, first_seen_ns INTEGER, last_seen_ns INTEGER);
             CREATE TABLE event (t_ns INTEGER, kind TEXT, detail TEXT);
             CREATE TABLE traffic (t_ns INTEGER, steam_id INTEGER, role TEXT, pps_in REAL, pps_out REAL);
             INSERT INTO peer VALUES (1, 'blip', 0, 0), (2, 'steady', 0, 0);",
        )
        .unwrap();
        let row = |t: i64, id: i64| {
            db.execute(
                "INSERT INTO traffic VALUES (?1, ?2, 'player_direct', 12, 0), (?1, ?2, 'relay_stun', 2, 35)",
                rusqlite::params![t, id],
            )
            .unwrap();
        };
        row(10 * S, 1);
        for k in 0..4 {
            row(100 * S + k * 5 * S, 2);
        }
        assert_eq!(
            one_sided(&db).unwrap(),
            vec![("steady".to_string(), THEIRS_DIRECT.to_string())]
        );
    }

    /// A player's direct endpoints at one timestamp are judged on their sum
    /// in: two at 5 pps each read as 10 pps, one at 5 pps alone stays below
    /// the threshold. Out, on the busiest one: two endpoints carrying 3 pps
    /// of checks out each send no stream (6 pps summed would pass the bar on
    /// checks alone), one sending 6 pps out does.
    #[test]
    fn one_sided_from_traffic_sums_a_players_direct_endpoints() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE peer (steam_id INTEGER, persona TEXT, first_seen_ns INTEGER, last_seen_ns INTEGER);
             CREATE TABLE event (t_ns INTEGER, kind TEXT, detail TEXT);
             CREATE TABLE traffic (t_ns INTEGER, steam_id INTEGER, role TEXT, pps_in REAL, pps_out REAL);
             INSERT INTO peer VALUES (1, 'split', 0, 0), (2, 'half', 0, 0), (3, 'checks', 0, 0), (4, 'sending', 0, 0);",
        )
        .unwrap();
        let row = |t: i64, id: i64, pps_in: f64, pps_out: f64| {
            db.execute(
                "INSERT INTO traffic VALUES (?1, ?2, 'player_direct', ?3, ?4)",
                rusqlite::params![t, id, pps_in, pps_out],
            )
            .unwrap();
        };
        for k in 0..4 {
            let t = 100 * S + k * 5 * S;
            // Two endpoints at 5 pps each: 10 pps in all.
            row(t, 1, 5.0, 0.0);
            row(t, 1, 5.0, 0.0);
            // One endpoint at 5 pps: below 8 pps.
            row(t, 2, 5.0, 0.0);
            // Two endpoints at 12 pps in, 3 pps out each (checks): one-sided.
            row(t, 3, 12.0, 3.0);
            row(t, 3, 12.0, 3.0);
            // One endpoint sending 6 pps out: not.
            row(t, 4, 12.0, 6.0);
            row(t, 4, 2.0, 2.0);
            for id in 1..=4 {
                db.execute(
                    "INSERT INTO traffic VALUES (?1, ?2, 'relay_stun', 2, 35)",
                    rusqlite::params![t, id],
                )
                .unwrap();
            }
        }
        assert_eq!(
            one_sided(&db).unwrap(),
            vec![
                ("split".to_string(), THEIRS_DIRECT.to_string()),
                ("checks".to_string(), THEIRS_DIRECT.to_string())
            ]
        );
    }
}
