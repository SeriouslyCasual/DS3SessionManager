//! End-of-run summary: one line per player, computed from the run file
//! (printed when the monitor stops, and by `ds3sm summary <run>` for any
//! run). Nothing extra is stored.
//!
//! Per player: Steam name, time in a session,
//! ping (median, p95, max), spikes (samples 30+ ms above the median), the
//! longest stall (largest gap between RTT samples while the session was
//! active), stream jitter, relay site, rough place, and how it ended.
//! "Was that connection actually unstable?" (G1: a player who felt
//! inconsistent had 727 samples within 185–226 ms.)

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
    pub character: String,
    pub first_ns: i64,
    pub session_s: f64,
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
/// (G3: rows deleted as a session wound down, and a session Steam called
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
/// checks credited to nobody (runs before the monitor timed such relays;
/// G3). Per session: exactly one relay endpoint whose answers began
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

/// A relay endpoint the monitor timed to this player (`relay_timed`) that
/// kept answering past the session's end belonged to something else: its
/// samples are dropped.
fn drop_outlasting(
    db: &Connection,
    sid: i64,
    sessions: &[(i64, i64)],
    samples: Vec<(i64, f64)>,
) -> Result<Vec<(i64, f64)>> {
    let timed: Vec<String> = db
        .prepare("SELECT detail FROM event WHERE kind='relay_timed' AND detail LIKE ?1")?
        .query_map([format!("{sid} %")], |r| r.get::<_, String>(0))?
        .flatten()
        .filter_map(|d| d.split(' ').nth(1).map(str::to_string))
        .collect();
    let mut drop: HashSet<(String, i64)> = HashSet::new();
    for ep in timed {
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
    if drop.is_empty() {
        return Ok(samples);
    }
    let mut keep = Vec::new();
    for (t, ms) in samples {
        let (ip, port): (String, i64) = db.query_row(
            "SELECT remote_ip, remote_port FROM rtt WHERE steam_id=?1 AND t_ns=?2 LIMIT 1",
            rusqlite::params![sid, t],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if !drop.contains(&(ip, port)) {
            keep.push((t, ms));
        }
    }
    Ok(keep)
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
/// drops and reconnects a session in a stall (G3: 0.5 s off after 5.8 s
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

/// Optional per-player columns (empty here).
#[derive(Default)]
struct GameCols {
    on: bool,
    world: HashMap<i64, f64>,
    chars: HashMap<i64, String>,
    invisible: HashSet<i64>,
}

fn game_columns(_db: &Connection, _end_ns: i64) -> Result<GameCols> {
    Ok(GameCols::default())
}

pub fn rows(db: &Connection) -> Result<Vec<Row>> {
    let end_ns: i64 = db.query_row("SELECT coalesce(max(t_ns), 0) FROM event", [], |r| r.get(0))?;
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
    let GameCols {
        on: game,
        world,
        mut chars,
        invisible,
    } = game_columns(db, end_ns)?;

    // Every session start, per player (for the unnamed-relay timing rule).
    let mut starts: Vec<(i64, i64)> = Vec::new();
    for (sid, _, _) in &peers {
        let st: Vec<(i64, bool)> = db
            .prepare("SELECT t_ns, active FROM p2p_state WHERE steam_id=?1 ORDER BY t_ns")?
            .query_map([sid], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? != 0)))?
            .collect::<std::result::Result<_, _>>()?;
        for (a, _) in merge_close(&active_intervals(&st, end_ns), RECONNECT_NS) {
            starts.push((*sid, a));
        }
    }
    let mut out = Vec::new();
    for (sid, persona, first) in peers {
        let states: Vec<(i64, bool)> = db
            .prepare("SELECT t_ns, active FROM p2p_state WHERE steam_id=?1 ORDER BY t_ns")?
            .query_map([sid], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? != 0)))?
            .collect::<std::result::Result<_, _>>()?;
        let iv = active_intervals(&states, end_ns);
        let session_s: f64 = iv.iter().map(|(a, b)| (b - a) as f64 / 1e9).sum();
        // Exact samples when there are enough of them, else all.
        let exact: i64 = db.query_row(
            "SELECT count(*) FROM rtt WHERE steam_id=?1 AND source='check_id'",
            [sid],
            |r| r.get(0),
        )?;
        let q = if exact >= 10 {
            "SELECT t_ns, rtt_ms FROM rtt WHERE steam_id=?1 AND source='check_id' ORDER BY t_ns"
        } else {
            "SELECT t_ns, rtt_ms FROM rtt WHERE steam_id=?1 AND source<>'tcp_estats' ORDER BY t_ns"
        };
        // Only samples during the player's sessions: an endpoint can outlast
        // its session (G3: 4 checks 8 min after one ended, older runs).
        let near = merge_close(&iv, RECONNECT_NS);
        let samples: Vec<(i64, f64)> = db
            .prepare(q)?
            .query_map([sid], |r| Ok((r.get::<_, i64>(0)?, r.get(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?
            .into_iter()
            .filter(|(t, _)| {
                near.is_empty() || near.iter().any(|&(a, b)| (a - LEAD_NS..=b).contains(t))
            })
            .collect();
        let mut timed_relay_ip = None;
        let samples = if samples.is_empty() {
            let (v, ip) = timed_samples(db, sid, &near, &starts)?;
            timed_relay_ip = ip;
            v
        } else {
            drop_outlasting(db, sid, &near, samples)?
        };
        let mut v: Vec<f64> = samples.iter().map(|s| s.1).collect();
        let ping = spread(&mut v);
        let spikes = ping.map_or(0, |(med, _, _)| {
            samples.iter().filter(|s| s.1 > med + SPIKE_MS).count()
        });
        let ts: Vec<i64> = samples.iter().map(|s| s.0).collect();
        let stall_ms = longest_stall(&ts, &iv);
        // Rows whose dominant inbound size is the check reply measured Steam's
        // once-a-second check answers, not the game's stream (G2: 321 ms).
        // A period under 1 ms was learned from back-to-back pairs and reads
        // jitter as about 0 (G3, before the estimator skipped them). A relay
        // endpoint attributed to the player whose dominant size isn't the
        // check reply carries the whole game wrapped (mode B; Russia R2:
        // the only stream, so the column read `-`).
        let mut jit: Vec<f64> = db
            .prepare(
                "SELECT jit_in_ms FROM traffic WHERE steam_id=?1 AND jit_in_ms IS NOT NULL
                 AND role IN ('peer','player_direct','relay_wrapped','player_wrapped','relay_stun')
                 AND coalesce(stream_in_size, 0) <> ?2
                 AND coalesce(period_in_ms, 1.0) >= 1.0",
            )?
            .query_map(rusqlite::params![sid, reply_size], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        let jitter_ms = spread(&mut jit).map(|s| s.0);
        // A relay row with no Valve site placed exactly where the player is
        // was the player's address briefly taken for a relay (runs
        // before the fix that drops such rows): the player was direct.
        let relay: String = db
            .query_row(
                "SELECT CASE WHEN r.site IS NULL AND p.lat IS NOT NULL
                             AND r.lat = p.lat AND r.lon = p.lon THEN 'direct'
                        ELSE coalesce(r.site, '?') END
                 FROM geo r LEFT JOIN geo p ON p.steam_id = r.steam_id AND p.subject = 'peer'
                 WHERE r.steam_id=?1 AND r.subject='relay'",
                [sid],
                |r| r.get(0),
            )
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
        let blocked: i64 = db.query_row(
            "SELECT count(*) FROM event WHERE kind IN ('enforce_block','blocked_by_me') AND detail LIKE ?1",
            [format!("{sid} %")],
            |r| r.get(0),
        )?;
        let world_s = world.get(&sid).copied().unwrap_or(0.0);
        let ended = if blocked > 0 {
            "blocked"
        } else if game && world_s == 0.0 && invisible.contains(&sid) {
            "invisible"
        } else if iv.last().is_some_and(|&(_, b)| b == end_ns) {
            "still on at stop"
        } else if game && world_s == 0.0 {
            "never joined"
        } else {
            "left"
        };
        // A blocked player is listed even if the session never went active
        // (T7c: every blocked join was cut while still connecting).
        if session_s < 1.0 && world_s == 0.0 && blocked == 0 {
            continue;
        }
        out.push(Row {
            steam_id: sid,
            name: persona.unwrap_or_else(|| "?".into()),
            character: chars.remove(&sid).unwrap_or_else(|| "-".into()),
            first_ns: first,
            session_s,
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

/// Columns this table doesn't show: empty.
fn game_cells(_r: Option<&Row>) -> (String, String) {
    (String::new(), String::new())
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
    let (char_head, world_head) = game_cells(None);
    let mut s = format!(
        "{:<16} {char_head}{:>8} {world_head}{:>16} {:>6} {:>7} {:>5} {:<6} {:<18} {}\n",
        "player",
        "session",
        "ping med/p95/max",
        "spikes",
        "stall",
        "jit",
        "relay",
        "place",
        "ended"
    );
    for r in rows {
        let ping = r
            .ping
            .map_or("-".into(), |(a, b, c)| format!("{a:.0}/{b:.0}/{c:.0}"));
        let (char_col, world_col) = game_cells(Some(r));
        s.push_str(&format!(
            "{} {char_col}{:>8} {world_col}{:>16} {:>6} {:>7} {:>5} {:<6} {} {}\n",
            cell(&r.name, 16),
            dur(r.session_s),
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
    s
}

/// `ds3sm summary <run>`, and the monitor's end-of-run print.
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
    let n = unmatched_wrapped(&db)?;
    if n > 0 {
        println!(
            "{n} wrapped game stream(s) arrived from an address never matched to a player (traffic role player_wrapped, no steam_id)"
        );
    }
    Ok(())
}

const THEIRS_DIRECT: &str = "their packets direct, yours relayed";
const YOURS_DIRECT: &str = "your packets direct, theirs relayed";

/// Players whose session ran one-sided (event `one_sided`) for at least
/// `ONE_SIDED_HOLD_NS` at a time: their packets direct and this PC's
/// relayed, or the reverse. One line per player; both directions held means
/// the path changed direction. Shorter stretches are Steam switching paths
/// (G4: 0.5–10 s each), not a one-sided path, so earlier runs that logged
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
    let mut q = db.prepare(
        "SELECT d.steam_id, coalesce(p.persona, '?'), d.t_ns FROM traffic d
         LEFT JOIN peer p ON p.steam_id = d.steam_id
         WHERE d.role = 'player_direct' AND d.pps_in >= 8 AND d.pps_out < 5
           AND EXISTS (SELECT 1 FROM traffic r WHERE r.steam_id = d.steam_id
                 AND r.role IN ('relay_stun', 'peer') AND r.pps_out >= 8
                 AND abs(r.t_ns - d.t_ns) <= 6000000000)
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
/// can move port before the link, G3): game traffic no player was credited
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

    /// Middle East session: 2 s on the Dubai relay while connecting, then 23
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
        // G3: Steam dropped the session for 0.5 s inside a 5.8 s stall.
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
        // Two more players with a session over 60 s.
        let ghost = SteamId(76561198000000002);
        let shy = SteamId(76561198000000003);
        for (p, name) in [(ghost, "Ghost"), (shy, "Shy")] {
            st.upsert_peer(p, Some(name), 0).unwrap();
            st.insert_state(0, p, &state(true)).unwrap();
            st.insert_state((80 * S) as i128, p, &state(false)).unwrap();
        }
        st.event((90 * S) as i128, "stop", "").unwrap();
        drop(st);
        let db = Connection::open(&path).unwrap();
        let r = rows(&db).unwrap();
        let ended = |n: &str| r.iter().find(|x| x.name == n).map(|x| x.ended);
        assert_eq!(ended("Ghost"), Some("left"));
        assert_eq!(ended("Shy"), Some("left"));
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

    /// G4: path switches flagged a session one-sided for 0.5–10 s at a time,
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
}
