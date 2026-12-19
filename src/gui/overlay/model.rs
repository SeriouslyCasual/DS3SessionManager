//! A snapshot and the settings to what the overlay shows. Pure: no
//! drawing, no Windows calls.
//!
//! [`Tracker::step`] runs once per snapshot and its [`Block`] is compared
//! with the last one: an equal block is no redraw. So nothing in a block
//! follows the clock, and every figure is held still between real moves:
//!
//! - **Who is listed.** The Session page's rows (`rows::rows`): players in
//!   a session with the user, players still connecting (a muted line, after
//!   the others) and players the game has without a session. A session
//!   that has ended is not listed.
//! - **Ping, on a real move only** (design brief, round 4). A player's
//!   figure changes when the typical ping moves 5 ms or more from it, or
//!   into another colour band, and not more often than once a second. The
//!   first figure shows at once, and so does a ping that becomes unknown.
//!   The bands are the overlay's own limits (`OverlayLook::ping_limits`).
//! - **Fields the settings hide** are blanked in the block, so their
//!   changes draw nothing.
//! - **Alert lines** (round 6). One appears when its condition appears,
//!   stays [`OverlayLook::alert_secs`] seconds, and leaves then, or at once
//!   when the condition clears; a condition that clears and comes back is
//!   raised again. The newest [`ALERTS_MAX`] are kept. A class switched off
//!   shows nothing, but its alerts still count as seen. Since nothing runs
//!   between snapshots, a line leaves with the first snapshot after its
//!   time is up.
//! - **Marks** after a name stay while their condition holds.
//! - **The status line** while alone: the session's state and the own
//!   connection, in the title bar's and the footer's words.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use super::block::{AlertLine, Block, Mark, Row};
use crate::config::{LeadName, OverlayLook, OverlayOrder};
use crate::gui::rows::{self, PingTone, RowView, Side};
use crate::view::{Alert, OwnConnection, Phase, SessionState, Snapshot};

/// A shown figure moves only when the measured one is this far from it,
/// ms (or in another colour band).
const MOVE_MS: u32 = 5;
/// The shortest time between two moves of one figure.
const MOVE_EVERY: Duration = Duration::from_secs(1);
/// The most alert lines at once.
const ALERTS_MAX: usize = 3;
/// Between the status line's parts.
const DOT: &str = " \u{b7} ";

/// A figure as shown, and when it last moved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Held {
    ms: u32,
    at: Instant,
}

/// The figure to show for the typical value `typical` (ms), given the one
/// shown (`held`): it follows only a real move (see the module's notes).
/// `band` gives a figure's colour band.
fn hold(
    held: Option<Held>,
    typical: Option<f64>,
    now: Instant,
    band: impl Fn(u32) -> PingTone,
) -> Option<Held> {
    let ms = typical.filter(|v| v.is_finite() && *v >= 0.0)?.round() as u32;
    match held {
        Some(h) if h.ms == ms => Some(h),
        Some(h) if now.saturating_duration_since(h.at) < MOVE_EVERY => Some(h),
        Some(h) if h.ms.abs_diff(ms) < MOVE_MS && band(h.ms) == band(ms) => Some(h),
        _ => Some(Held { ms, at: now }),
    }
}

/// A figure's colour by the overlay's limits `(warm, bad)`.
pub(super) fn tone(ms: u32, (warm, bad): (f64, f64)) -> PingTone {
    let ms = f64::from(ms);
    if ms >= bad {
        PingTone::Bad
    } else if ms >= warm {
        PingTone::Warm
    } else {
        PingTone::Neutral
    }
}

/// What an alert line is about: its kind, with the player's row key (0
/// for the session's own). The figures that change while it stands are
/// not part of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Kind {
    Blocked,
    /// A block that waits for the session's end: shown with the safety
    /// alerts, but it rings nothing.
    BlockWaits,
    BlockedYou,
    InvalidStats,
    #[cfg(feature = "game")]
    IdMismatch,
    #[cfg(feature = "game")]
    Invisible,
    #[cfg(feature = "game")]
    BlockedInGame,
    Stall,
    Unsteady,
    HighPing,
}

impl Kind {
    /// A safety alert, as against a lag one.
    fn safety(self) -> bool {
        !matches!(self, Kind::Stall | Kind::Unsteady | Kind::HighPing)
    }

    /// Its text keeps the figure it was raised with.
    fn frozen(self) -> bool {
        matches!(self, Kind::Stall | Kind::HighPing)
    }
}

type Id = (Kind, u64);

/// A condition for an alert line, as this snapshot has it.
struct Found {
    id: Id,
    bad: bool,
    text: String,
}

/// An alert line on the overlay.
#[derive(Debug)]
struct Raised {
    id: Id,
    since: Instant,
    line: AlertLine,
}

/// A listed player.
struct Player {
    view: RowView,
    connecting: bool,
    /// In the game without a Steam session: the row's name is the
    /// character's, its key the game's slot.
    game_only: bool,
}

/// Keeps what must outlast one snapshot: the ping figures held still and
/// how long each alert has been shown.
#[derive(Debug, Default)]
pub struct Tracker {
    /// The ping figure shown, by row key.
    held: HashMap<u64, Held>,
    /// The relay figure of the status line.
    relay: Option<Held>,
    /// The alert conditions of the last snapshot, raised or not.
    seen: HashSet<Id>,
    /// The alert lines shown, oldest first.
    raised: Vec<Raised>,
    /// The classes of alert that appeared since [`Tracker::take_news`].
    news: News,
}

/// Which classes of alert appeared, whatever the overlay shows of them:
/// what the alert sounds go by.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct News {
    pub safety: bool,
    pub lag: bool,
}

impl Tracker {
    /// What the overlay shows for this snapshot (`None`: nothing is
    /// monitored).
    pub fn step(&mut self, snapshot: Option<&Snapshot>, look: &OverlayLook, now: Instant) -> Block {
        let Some(s) = snapshot.filter(|s| s.phase == Phase::Running) else {
            *self = Tracker::default();
            return Block::default();
        };
        let limits = look.ping_limits();
        let mut players = listed(s);

        self.held
            .retain(|key, _| players.iter().any(|p| p.view.key == *key));
        for p in &players {
            let key = p.view.key;
            let band = |ms| tone(ms, limits);
            match hold(self.held.get(&key).copied(), p.view.ping, now, band) {
                Some(h) => self.held.insert(key, h),
                None => self.held.remove(&key),
            };
        }

        let found = self.found(s, &players, limits);
        self.note(found, look, now);

        // Ordered before the side may be blanked.
        match look.order {
            OverlayOrder::Session => players.sort_by_key(|p| p.connecting),
            OverlayOrder::Side => players.sort_by_key(side_group),
        }
        let rows: Vec<Row> = players
            .iter()
            .map(|p| row(p, s, self.held.get(&p.view.key), look, limits))
            .collect();
        let status = if rows.is_empty() && look.status_line {
            Some(self.status(s, now))
        } else {
            self.relay = None;
            None
        };
        Block {
            rows,
            alerts: self.raised.iter().map(|r| r.line.clone()).collect(),
            status,
        }
    }

    /// The classes of alert that appeared since the last call.
    pub fn take_news(&mut self) -> News {
        std::mem::take(&mut self.news)
    }

    /// Every condition for an alert line in this snapshot.
    fn found(&self, s: &Snapshot, players: &[Player], limits: (f64, f64)) -> Vec<Found> {
        let mut out = Vec::new();
        let mut put = |kind: Kind, key: u64, bad: bool, text: String| {
            out.push(Found {
                id: (kind, key),
                bad,
                text,
            })
        };
        for a in &s.alerts {
            match a {
                // A block made while the player is connected is the user's
                // own doing: a quiet line, and no sound.
                Alert::Blocked { who, waiting, .. } => put(
                    if *waiting {
                        Kind::BlockWaits
                    } else {
                        Kind::Blocked
                    },
                    who.steam_id.0,
                    !*waiting,
                    if *waiting {
                        format!(
                            "Block applies when they leave: {}",
                            rows::who_called(s, who)
                        )
                    } else {
                        format!("Blocked player connected: {}", rows::who_called(s, who))
                    },
                ),
                Alert::ProbablyBlockedYou { who, .. } => put(
                    Kind::BlockedYou,
                    who.steam_id.0,
                    false,
                    format!("{} has probably blocked you", rows::who_called(s, who)),
                ),
                #[cfg(feature = "game")]
                Alert::IdMismatch { who, .. } => put(
                    Kind::IdMismatch,
                    who.steam_id.0,
                    true,
                    format!("Steam ID does not match: {}", rows::who_called(s, who)),
                ),
                #[cfg(feature = "game")]
                Alert::Invisible { who, .. } => put(
                    Kind::Invisible,
                    who.steam_id.0,
                    true,
                    format!("Invisible player: {}", rows::who_called(s, who)),
                ),
                #[cfg(feature = "game")]
                Alert::BlockedIdInGame { name, slot } => put(
                    Kind::BlockedInGame,
                    *slot,
                    true,
                    format!(
                        "Blocked player in your world: {}",
                        crate::gui::people::shown_name(name)
                    ),
                ),
                _ => {}
            }
        }
        // The stat check's verdict, as the row has it (`rows::invalid_stats`
        // gives the same players).
        for p in players {
            let wrong = p
                .view
                .character
                .as_ref()
                .is_some_and(|c| c.level_wrong.is_some());
            if wrong {
                put(
                    Kind::InvalidStats,
                    p.view.key,
                    true,
                    format!("Invalid stats: {}", p.view.called()),
                );
            }
        }
        if let Some(st) = s.own.stall.filter(|st| st.active) {
            put(
                Kind::Stall,
                0,
                false,
                format!("{} players stalled together", st.players),
            );
        }
        if losing(&s.own) {
            put(
                Kind::Unsteady,
                0,
                false,
                "Your connection is unsteady".into(),
            );
        }
        for p in players {
            if let Some(h) = self.held.get(&p.view.key)
                && tone(h.ms, limits) == PingTone::Bad
            {
                put(
                    Kind::HighPing,
                    p.view.key,
                    false,
                    format!("High ping: {}, {} ms", p.view.called(), h.ms),
                );
            }
        }
        out
    }

    /// Take in this snapshot's conditions: raise the new ones, drop the
    /// lines whose condition cleared or whose time is up.
    fn note(&mut self, found: Vec<Found>, look: &OverlayLook, now: Instant) {
        let life = Duration::from_secs(look.alert_secs().into());
        let on = |kind: Kind| {
            if kind.safety() {
                look.alerts_safety
            } else {
                look.alerts_lag
            }
        };
        let mut present = HashSet::with_capacity(found.len());
        for f in found {
            if !present.insert(f.id) {
                continue;
            }
            if !self.seen.contains(&f.id) && f.id.0 != Kind::BlockWaits {
                if f.id.0.safety() {
                    self.news.safety = true;
                } else {
                    self.news.lag = true;
                }
            }
            if let Some(r) = self.raised.iter_mut().find(|r| r.id == f.id) {
                // A name that arrives later is taken in; a figure is not.
                if !f.id.0.frozen() {
                    r.line.text = f.text;
                }
            } else if !self.seen.contains(&f.id) && on(f.id.0) {
                self.raised.push(Raised {
                    id: f.id,
                    since: now,
                    line: AlertLine {
                        bad: f.bad,
                        text: f.text,
                    },
                });
            }
        }
        self.raised.retain(|r| {
            present.contains(&r.id) && on(r.id.0) && now.saturating_duration_since(r.since) < life
        });
        let over = self.raised.len().saturating_sub(ALERTS_MAX);
        self.raised.drain(..over);
        self.seen = present;
    }

    /// The status line: the session's state, then the own connection.
    fn status(&mut self, s: &Snapshot, now: Instant) -> String {
        let state = if crate::gui::searching(s) {
            "Searching for an invasion".to_owned()
        } else {
            crate::gui::role_shown(crate::gui::role_word(s), 0)
                .unwrap_or_else(|| "No session".to_owned())
        };
        let relay_ms = s.own.relay.and_then(|p| p.median_ms);
        self.relay = hold(self.relay, relay_ms, now, |_| PingTone::Neutral);
        let connection = match rows::foot_items(&s.own).first() {
            None => return state,
            Some(item) if item.warn => "connection unsteady".to_owned(),
            Some(_) => match self.relay {
                Some(h) => format!("relay {} ms", h.ms),
                None => "connection steady".to_owned(),
            },
        };
        format!("{state}{DOT}{connection}")
    }
}

/// The players the overlay lists, in the Session page's order. A peer's
/// row is told by its key (the Steam ID) at its place among the first
/// rows; the rows after the peers are the game's (`game` feature): still
/// connecting when the game gives no character, else in the game without
/// a session.
fn listed(s: &Snapshot) -> Vec<Player> {
    rows::rows(s, LeadName::Character, &|_| false)
        .into_iter()
        .enumerate()
        .filter_map(|(i, view)| {
            let peer = s.peers.get(i).filter(|p| p.steam_id.0 == view.key);
            let (connecting, game_only) = match peer.map(|p| p.state) {
                Some(SessionState::Ended) => return None,
                Some(SessionState::Connecting) => (true, false),
                Some(SessionState::Active | SessionState::Unseen) => (false, false),
                None => (view.character.is_none(), view.character.is_some()),
            };
            Some(Player {
                view,
                connecting,
                game_only,
            })
        })
        .collect()
}

/// The own probes lose too many answers: the footer's "unsteady" without
/// its stall part (a stall has its own line).
fn losing(own: &OwnConnection) -> bool {
    let calm = OwnConnection {
        stall: None,
        ..own.clone()
    };
    rows::foot_items(&calm)
        .first()
        .is_some_and(|item| item.warn)
}

/// The group a player is in when ordered by side: host, friendly phantoms,
/// invaders, side not known, still connecting.
fn side_group(p: &Player) -> u8 {
    side_rank(p.view.character.as_ref().map(|c| c.side), p.connecting)
}

/// The group of a player on `side` when ordered by side (also the Settings
/// page's preview): host, friendly phantoms, invaders, side not known,
/// still connecting.
pub(super) fn side_rank(side: Option<Side>, connecting: bool) -> u8 {
    if connecting {
        return 4;
    }
    match side {
        Some(Side::Host) => 0,
        Some(Side::White | Side::Sunlight | Side::Blue | Side::Other) => 1,
        Some(Side::Invader | Side::Guard | Side::Mad) => 2,
        None => 3,
    }
}

/// Which of a player's two names stay, `(character, steam)`, given which
/// the player has: never both away. A name that is alone stays, and with
/// both switched off the one that leads stays.
pub(super) fn kept_names(look: &OverlayLook, has_character: bool, has_steam: bool) -> (bool, bool) {
    let keep_character =
        look.show_character || !has_steam || (!look.show_steam && !look.steam_first);
    let keep_steam =
        look.show_steam || !has_character || (!look.show_character && look.steam_first);
    (keep_character, keep_steam)
}

/// The marks after a player's name: something wrong, blocked, unstable.
fn marks(p: &Player, s: &Snapshot) -> Vec<Mark> {
    let v = &p.view;
    #[allow(unused_mut)]
    let mut wrong = v
        .character
        .as_ref()
        .is_some_and(|c| c.level_wrong.is_some());
    let mut blocked = false;
    // A game-only row's key is the game's slot, not a Steam ID.
    let id = (!p.game_only).then_some(v.key);
    for a in &s.alerts {
        match a {
            Alert::Blocked { who, .. } | Alert::ProbablyBlockedYou { who, .. }
                if Some(who.steam_id.0) == id =>
            {
                blocked = true;
            }
            #[cfg(feature = "game")]
            Alert::IdMismatch { who, .. } if Some(who.steam_id.0) == id => wrong = true,
            #[cfg(feature = "game")]
            Alert::BlockedIdInGame { slot, .. } if p.game_only && *slot == v.key => {
                blocked = true;
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    if wrong {
        out.push(Mark::Alert);
    }
    if blocked {
        out.push(Mark::Blocked);
    }
    if v.unstable {
        out.push(Mark::Unstable);
    }
    out
}

/// A player's line, with what the settings hide left blank.
fn row(
    p: &Player,
    s: &Snapshot,
    held: Option<&Held>,
    look: &OverlayLook,
    limits: (f64, f64),
) -> Row {
    let v = &p.view;
    let (character, steam) = if p.game_only {
        (Some(v.steam_name.clone()), String::new())
    } else {
        (v.character_name.clone(), v.steam_name.clone())
    };
    let (keep_character, keep_steam) = kept_names(look, character.is_some(), !steam.is_empty());
    let ping = held.filter(|_| look.show_ping).map(|h| h.ms);
    Row {
        key: v.key,
        side: v
            .character
            .as_ref()
            .map(|c| c.side)
            .filter(|_| look.show_icon),
        character: character.filter(|_| keep_character),
        steam: if keep_steam { steam } else { String::new() },
        level: v
            .character
            .as_ref()
            .map(|c| c.level)
            .filter(|_| look.show_level),
        ping,
        ping_tone: ping.map_or(PingTone::Neutral, |ms| tone(ms, limits)),
        marks: if look.show_marks {
            marks(p, s)
        } else {
            Vec::new()
        },
        connecting: p.connecting,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::rows::tests_support::{peer, summary};
    use crate::model::SteamId;
    use crate::view::{BlockedBy, PeerRow, ProbeView, StallView, Who};

    fn running(peers: Vec<PeerRow>) -> Snapshot {
        Snapshot {
            phase: Phase::Running,
            peers,
            ..Snapshot::default()
        }
    }

    /// A steady session with this typical ping.
    fn pinged(id: u64, name: &str, ms: f64) -> PeerRow {
        let mut p = peer(id, name);
        p.rtt = Some(summary(ms, 10, ms));
        p
    }

    fn later(t0: Instant, ms: u64) -> Instant {
        t0 + Duration::from_millis(ms)
    }

    fn who(id: u64, name: &str) -> Who {
        Who {
            steam_id: SteamId(id),
            name: Some(name.to_owned()),
        }
    }

    fn blocked(id: u64, name: &str) -> Alert {
        Alert::Blocked {
            who: who(id, name),
            by: BlockedBy::Steam,
            rules: 0,
            waiting: false,
        }
    }

    fn texts(b: &Block) -> Vec<&str> {
        b.alerts.iter().map(|a| a.text.as_str()).collect()
    }

    fn probe(median: Option<f64>, lost: usize) -> Option<ProbeView> {
        Some(ProbeView {
            median_ms: median,
            lost,
            sent: 30,
            newest: [None; ProbeView::NEWEST],
        })
    }

    fn stall(players: usize, active: bool) -> Option<StallView> {
        Some(StallView {
            players,
            secs_ago: 1,
            active,
            verdict: crate::baseline::Verdict::LocalNetwork,
        })
    }

    #[test]
    fn nothing_is_shown_unless_running() {
        let look = OverlayLook::default();
        let mut t = Tracker::default();
        let now = Instant::now();
        assert!(t.step(None, &look, now).is_empty());
        let mut s = running(vec![peer(1, "A")]);
        for phase in [Phase::WaitingForGame, Phase::GameExited] {
            s.phase = phase;
            assert_eq!(t.step(Some(&s), &look, now), Block::default());
        }
        s.phase = Phase::Running;
        assert_eq!(t.step(Some(&s), &look, now).rows.len(), 1);
    }

    #[test]
    fn a_plain_session_is_a_row_with_the_steam_name_and_the_ping() {
        let look = OverlayLook::default();
        let s = running(vec![peer(7, "Ashen Kestrel")]);
        let b = Tracker::default().step(Some(&s), &look, Instant::now());
        assert_eq!(
            b.rows,
            [Row {
                key: 7,
                side: None,
                character: None,
                steam: "Ashen Kestrel".into(),
                level: None,
                ping: Some(42),
                ping_tone: PingTone::Neutral,
                marks: Vec::new(),
                connecting: false,
            }]
        );
        assert!(b.alerts.is_empty() && b.status.is_none());
    }

    #[test]
    fn connecting_players_are_muted_and_last_and_ended_ones_are_gone() {
        let mut connecting = peer(1, "Hollow Tide");
        connecting.state = SessionState::Connecting;
        connecting.rtt = None;
        let mut ended = peer(2, "Gone");
        ended.state = SessionState::Ended;
        let mut unseen = peer(4, "Quiet");
        unseen.state = SessionState::Unseen;
        let s = running(vec![connecting, ended, peer(3, "Here"), unseen]);
        for order in [OverlayOrder::Session, OverlayOrder::Side] {
            let look = OverlayLook {
                order,
                ..OverlayLook::default()
            };
            let b = Tracker::default().step(Some(&s), &look, Instant::now());
            let seen: Vec<(u64, bool)> = b.rows.iter().map(|r| (r.key, r.connecting)).collect();
            assert_eq!(seen, [(3, false), (4, false), (1, true)], "{order:?}");
            assert_eq!(b.rows[2].ping, None);
        }
    }

    #[test]
    fn a_ping_moves_by_five_ms_at_most_once_a_second() {
        let look = OverlayLook::default();
        let mut t = Tracker::default();
        let t0 = Instant::now();
        let shown = |t: &mut Tracker, ms: f64, at: Instant| {
            let s = running(vec![pinged(1, "A", ms)]);
            t.step(Some(&s), &look, at).rows[0].ping
        };
        // The first figure at once, rounded.
        assert_eq!(shown(&mut t, 41.6, t0), Some(42));
        // 4 ms is no move, however long it lasts.
        assert_eq!(shown(&mut t, 46.0, later(t0, 2000)), Some(42));
        assert_eq!(shown(&mut t, 38.0, later(t0, 4000)), Some(42));
        // 5 ms is one.
        assert_eq!(shown(&mut t, 47.0, later(t0, 5000)), Some(47));
        // But not within a second of the last.
        assert_eq!(shown(&mut t, 60.0, later(t0, 5500)), Some(47));
        assert_eq!(shown(&mut t, 60.0, later(t0, 6000)), Some(60));
        // Unknown at once, and the next figure at once again.
        let mut s = running(vec![pinged(1, "A", 60.0)]);
        s.peers[0].rtt = None;
        assert_eq!(t.step(Some(&s), &look, later(t0, 6100)).rows[0].ping, None);
        assert_eq!(shown(&mut t, 90.0, later(t0, 6200)), Some(90));
    }

    #[test]
    fn a_ping_crossing_a_colour_limit_moves_even_by_less_than_five_ms() {
        let look = OverlayLook {
            ping_warm_ms: 100,
            ping_bad_ms: 200,
            ..OverlayLook::default()
        };
        let mut t = Tracker::default();
        let t0 = Instant::now();
        let shown = |t: &mut Tracker, ms: f64, at: Instant| {
            let s = running(vec![pinged(1, "A", ms)]);
            let r = t.step(Some(&s), &look, at).rows.remove(0);
            (r.ping, r.ping_tone)
        };
        assert_eq!(shown(&mut t, 98.0, t0), (Some(98), PingTone::Neutral));
        // Across the warm limit, but within the second: it waits.
        assert_eq!(
            shown(&mut t, 100.0, later(t0, 500)),
            (Some(98), PingTone::Neutral)
        );
        assert_eq!(
            shown(&mut t, 100.0, later(t0, 1000)),
            (Some(100), PingTone::Warm)
        );
        assert_eq!(
            shown(&mut t, 199.0, later(t0, 2000)),
            (Some(199), PingTone::Warm)
        );
        assert_eq!(
            shown(&mut t, 201.0, later(t0, 3000)),
            (Some(201), PingTone::Bad)
        );
        // The overlay's limits, not the window's (150 and 283).
        assert_eq!(
            shown(&mut t, 199.0, later(t0, 4000)),
            (Some(199), PingTone::Warm)
        );
    }

    #[test]
    fn a_player_who_leaves_is_forgotten() {
        let look = OverlayLook::default();
        let mut t = Tracker::default();
        let t0 = Instant::now();
        let s = running(vec![pinged(1, "A", 40.0)]);
        t.step(Some(&s), &look, t0);
        t.step(Some(&running(vec![])), &look, later(t0, 100));
        // Back within the second, close to the old figure: the new one
        // shows at once.
        let s = running(vec![pinged(1, "A", 43.0)]);
        assert_eq!(
            t.step(Some(&s), &look, later(t0, 200)).rows[0].ping,
            Some(43)
        );
    }

    #[test]
    fn an_unchanged_snapshot_gives_an_equal_block_as_time_goes_on() {
        let look = OverlayLook {
            status_line: true,
            ..OverlayLook::default()
        };
        let mut t = Tracker::default();
        let t0 = Instant::now();
        let mut s = running(vec![pinged(1, "A", 120.0), pinged(2, "B", 300.0)]);
        s.alerts.push(blocked(1, "A"));
        let first = t.step(Some(&s), &look, t0);
        assert_eq!(first.alerts.len(), 2);
        for i in 1..12 {
            assert_eq!(t.step(Some(&s), &look, later(t0, i * 500)), first);
        }
        // Then the alerts' time is up, and the rest stays as it was.
        let after = t.step(Some(&s), &look, later(t0, 6000));
        assert!(after.alerts.is_empty());
        assert_eq!(after.rows, first.rows);
        assert_eq!(t.step(Some(&s), &look, later(t0, 60_000)), after);
        // Alone, with the status line.
        let mut alone = running(vec![]);
        alone.own.router = probe(Some(1.0), 0);
        alone.own.relay = probe(Some(24.0), 0);
        let b = t.step(Some(&alone), &look, later(t0, 60_500));
        assert!(b.status.is_some());
        for i in 1..12 {
            assert_eq!(t.step(Some(&alone), &look, later(t0, 60_500 + i * 500)), b);
        }
    }

    #[test]
    fn hidden_fields_are_blank() {
        let mut p = pinged(1, "A", 300.0);
        p.jitter_ms = Some(40.0);
        let mut s = running(vec![p]);
        s.alerts.push(blocked(1, "A"));
        let full = Tracker::default().step(Some(&s), &OverlayLook::default(), Instant::now());
        assert_eq!(full.rows[0].ping, Some(300));
        assert_eq!(full.rows[0].ping_tone, PingTone::Bad);
        assert_eq!(full.rows[0].marks, [Mark::Blocked, Mark::Unstable]);
        let look = OverlayLook {
            show_ping: false,
            show_marks: false,
            show_level: false,
            show_icon: false,
            ..OverlayLook::default()
        };
        let b = Tracker::default().step(Some(&s), &look, Instant::now());
        let r = &b.rows[0];
        assert_eq!((r.ping, r.ping_tone), (None, PingTone::Neutral));
        assert!(r.marks.is_empty() && r.side.is_none() && r.level.is_none());
        // A hidden ping still raises its alert.
        assert!(texts(&b).contains(&"High ping: A, 300 ms"));
    }

    #[test]
    fn a_lone_name_stays_whatever_the_switches() {
        let s = running(vec![peer(1, "Ashen")]);
        for (c, st) in [(false, true), (true, false), (false, false)] {
            let look = OverlayLook {
                show_character: c,
                show_steam: st,
                ..OverlayLook::default()
            };
            let b = Tracker::default().step(Some(&s), &look, Instant::now());
            let r = &b.rows[0];
            assert_eq!((r.character.as_deref(), r.steam.as_str()), (None, "Ashen"));
        }
    }

    #[test]
    fn the_blocks_have_their_lines_and_their_mark() {
        let mut s = running(vec![peer(1, "Pale Lantern"), peer(2, "Low Tide")]);
        s.alerts = vec![
            blocked(1, "Pale Lantern"),
            Alert::ProbablyBlockedYou {
                who: who(2, "Low Tide"),
                attempts: 3,
                blocked_back: false,
            },
            // Not an overlay alert.
            Alert::TcpNote,
        ];
        let b = Tracker::default().step(Some(&s), &OverlayLook::default(), Instant::now());
        assert_eq!(
            texts(&b),
            [
                "Blocked player connected: Pale Lantern",
                "Low Tide has probably blocked you"
            ]
        );
        let bad: Vec<bool> = b.alerts.iter().map(|a| a.bad).collect();
        assert_eq!(bad, [true, false]);
        assert_eq!(b.rows[0].marks, [Mark::Blocked]);
        assert_eq!(b.rows[1].marks, [Mark::Blocked]);
    }

    #[test]
    fn a_block_that_waits_for_them_to_leave_says_so() {
        let mut s = running(vec![peer(1, "Pale Lantern")]);
        s.alerts = vec![Alert::Blocked {
            who: who(1, "Pale Lantern"),
            by: BlockedBy::Steam,
            rules: 0,
            waiting: true,
        }];
        let mut t = Tracker::default();
        let b = t.step(Some(&s), &OverlayLook::default(), Instant::now());
        assert_eq!(texts(&b), ["Block applies when they leave: Pale Lantern"]);
        // The user's own doing: a quiet line and no sound.
        assert!(!b.alerts[0].bad);
        assert_eq!(t.take_news(), News::default());
        assert_eq!(b.rows[0].marks, [Mark::Blocked]);
        // Enforced: the usual line.
        s.alerts = vec![blocked(1, "Pale Lantern")];
        let b = Tracker::default().step(Some(&s), &OverlayLook::default(), Instant::now());
        assert_eq!(texts(&b), ["Blocked player connected: Pale Lantern"]);
    }

    #[test]
    fn the_lag_alerts() {
        let mut s = running(vec![peer(1, "A")]);
        s.own.router = probe(Some(1.0), 0);
        s.own.relay = probe(Some(20.0), 12);
        s.own.stall = stall(3, true);
        let step = |s: &Snapshot| {
            Tracker::default().step(Some(s), &OverlayLook::default(), Instant::now())
        };
        let b = step(&s);
        assert_eq!(
            texts(&b),
            ["3 players stalled together", "Your connection is unsteady"]
        );
        assert!(b.alerts.iter().all(|a| !a.bad));
        // A stall alone is not called the own connection's fault.
        s.own.relay = probe(Some(20.0), 0);
        assert_eq!(texts(&step(&s)), ["3 players stalled together"]);
        // One that has ended raises nothing.
        s.own.stall = stall(3, false);
        assert!(step(&s).alerts.is_empty());
    }

    #[test]
    fn a_line_keeps_the_figure_it_was_raised_with() {
        let look = OverlayLook::default();
        let mut t = Tracker::default();
        let t0 = Instant::now();
        let mut s = running(vec![pinged(1, "A", 312.0)]);
        s.own.stall = stall(3, true);
        assert_eq!(
            texts(&t.step(Some(&s), &look, t0)),
            ["3 players stalled together", "High ping: A, 312 ms"]
        );
        s.peers[0].rtt = Some(summary(340.0, 10, 340.0));
        s.own.stall = stall(4, true);
        let b = t.step(Some(&s), &look, later(t0, 1500));
        assert_eq!(b.rows[0].ping, Some(340));
        assert_eq!(
            texts(&b),
            ["3 players stalled together", "High ping: A, 312 ms"]
        );
        // Out of the bad band: the line leaves at once.
        s.peers[0].rtt = Some(summary(200.0, 10, 200.0));
        let b = t.step(Some(&s), &look, later(t0, 2500));
        assert_eq!(texts(&b), ["3 players stalled together"]);
    }

    #[test]
    fn an_alert_stays_its_time_and_comes_back_only_after_clearing() {
        let look = OverlayLook {
            alert_seconds: 4,
            ..OverlayLook::default()
        };
        let mut t = Tracker::default();
        let t0 = Instant::now();
        let quiet = running(vec![peer(1, "A")]);
        let mut loud = quiet.clone();
        loud.alerts.push(blocked(1, "A"));
        assert_eq!(t.step(Some(&loud), &look, t0).alerts.len(), 1);
        assert_eq!(t.step(Some(&loud), &look, later(t0, 3900)).alerts.len(), 1);
        // Time up: gone, though the player is still blocked; the mark stays.
        let b = t.step(Some(&loud), &look, later(t0, 4000));
        assert!(b.alerts.is_empty());
        assert_eq!(b.rows[0].marks, [Mark::Blocked]);
        assert!(
            t.step(Some(&loud), &look, later(t0, 9000))
                .alerts
                .is_empty()
        );
        // Cleared, then back: raised again.
        assert!(
            t.step(Some(&quiet), &look, later(t0, 9500))
                .alerts
                .is_empty()
        );
        assert_eq!(
            t.step(Some(&loud), &look, later(t0, 10_000)).alerts.len(),
            1
        );
        // Cleared before its time: gone at once.
        assert!(
            t.step(Some(&quiet), &look, later(t0, 10_500))
                .alerts
                .is_empty()
        );
    }

    #[test]
    fn alerts_present_when_running_begins_are_raised() {
        let look = OverlayLook::default();
        let mut t = Tracker::default();
        let t0 = Instant::now();
        let mut s = running(vec![peer(1, "A")]);
        s.alerts.push(blocked(1, "A"));
        assert_eq!(t.step(Some(&s), &look, t0).alerts.len(), 1);
        assert!(t.step(None, &look, later(t0, 500)).is_empty());
        assert_eq!(t.step(Some(&s), &look, later(t0, 1000)).alerts.len(), 1);
    }

    #[test]
    fn a_class_switched_off_shows_nothing_but_still_counts_as_seen() {
        let off = OverlayLook {
            alerts_safety: false,
            ..OverlayLook::default()
        };
        let on = OverlayLook::default();
        let mut t = Tracker::default();
        let t0 = Instant::now();
        let mut s = running(vec![peer(1, "A")]);
        s.alerts.push(blocked(1, "A"));
        s.own.stall = stall(2, true);
        assert_eq!(
            texts(&t.step(Some(&s), &off, t0)),
            ["2 players stalled together"]
        );
        assert_eq!(
            texts(&t.step(Some(&s), &on, later(t0, 500))),
            ["2 players stalled together"]
        );
        // Switching a class off takes its lines away at once.
        let no_lag = OverlayLook {
            alerts_lag: false,
            ..OverlayLook::default()
        };
        assert!(t.step(Some(&s), &no_lag, later(t0, 1000)).alerts.is_empty());
    }

    #[test]
    fn the_news_names_each_class_once_whatever_the_overlay_shows() {
        // Both classes hidden on the overlay: the sounds still hear them.
        let look = OverlayLook {
            alerts_safety: false,
            alerts_lag: false,
            ..OverlayLook::default()
        };
        let mut t = Tracker::default();
        let t0 = Instant::now();
        let mut s = running(vec![peer(1, "A")]);
        t.step(Some(&s), &look, t0);
        assert_eq!(t.take_news(), News::default());
        s.alerts.push(blocked(1, "A"));
        t.step(Some(&s), &look, later(t0, 500));
        let safety = News {
            safety: true,
            lag: false,
        };
        assert_eq!(t.take_news(), safety);
        // Standing: no news; taken: gone.
        t.step(Some(&s), &look, later(t0, 1000));
        assert_eq!(t.take_news(), News::default());
        s.own.stall = stall(2, true);
        t.step(Some(&s), &look, later(t0, 1500));
        let lag = News {
            safety: false,
            lag: true,
        };
        assert_eq!(t.take_news(), lag);
        // Cleared and back: news again.
        s.alerts.clear();
        t.step(Some(&s), &look, later(t0, 2000));
        s.alerts.push(blocked(1, "A"));
        t.step(Some(&s), &look, later(t0, 2500));
        assert_eq!(t.take_news(), safety);
    }

    #[test]
    fn at_most_three_lines_the_newest() {
        let look = OverlayLook::default();
        let mut t = Tracker::default();
        let t0 = Instant::now();
        let mut s = running((1..=4).map(|i| peer(i, &format!("P{i}"))).collect());
        s.alerts = (1..=3).map(|i| blocked(i, &format!("P{i}"))).collect();
        assert_eq!(t.step(Some(&s), &look, t0).alerts.len(), 3);
        s.alerts.push(blocked(4, "P4"));
        let b = t.step(Some(&s), &look, later(t0, 500));
        assert_eq!(
            texts(&b),
            [
                "Blocked player connected: P2",
                "Blocked player connected: P3",
                "Blocked player connected: P4"
            ]
        );
    }

    #[test]
    fn the_status_line_says_the_state_and_the_connection() {
        let look = OverlayLook {
            status_line: true,
            ..OverlayLook::default()
        };
        let mut t = Tracker::default();
        let t0 = Instant::now();
        let mut status =
            |s: &Snapshot, look: &OverlayLook, ms: u64| t.step(Some(s), look, later(t0, ms)).status;
        let mut s = running(vec![]);
        assert_eq!(status(&s, &look, 0).as_deref(), Some("No session"));
        s.own.router = probe(Some(1.0), 0);
        assert_eq!(
            status(&s, &look, 0).as_deref(),
            Some("No session \u{b7} connection steady")
        );
        s.own.relay = probe(Some(24.4), 0);
        assert_eq!(
            status(&s, &look, 0).as_deref(),
            Some("No session \u{b7} relay 24 ms")
        );
        // The relay figure is held as a ping is.
        s.own.relay = probe(Some(27.0), 0);
        assert_eq!(
            status(&s, &look, 2000).as_deref(),
            Some("No session \u{b7} relay 24 ms")
        );
        s.own.relay = probe(Some(27.0), 20);
        assert_eq!(
            status(&s, &look, 2500).as_deref(),
            Some("No session \u{b7} connection unsteady")
        );
        // Off, or with players: none.
        assert_eq!(status(&s, &OverlayLook::default(), 3000), None);
        s.peers.push(peer(1, "A"));
        assert_eq!(status(&s, &look, 3500), None);
    }

    #[test]
    #[ignore = "prints the cost of a step: cargo test --release overlay::model -- --ignored --nocapture"]
    fn the_cost_of_a_step() {
        let look = OverlayLook::default();
        let mut s = running(
            (1..=6)
                .map(|i| pinged(i, &format!("Player {i}"), 30.0 * i as f64))
                .collect(),
        );
        s.alerts.push(blocked(2, "Player 2"));
        let mut t = Tracker::default();
        let n = 20_000u32;
        let t0 = Instant::now();
        let mut last = Block::default();
        for i in 0..n {
            let now = t0 + Duration::from_millis(u64::from(i) * 500);
            last = t.step(Some(&s), &look, now);
        }
        let each = t0.elapsed() / n;
        println!("{} rows: {each:?} a step", last.rows.len());
    }

    // ---- With the game reader ----------------------------------------

    #[cfg(feature = "game")]
    mod game {
        use super::*;
        use crate::game::{Attributes, PlayerData, SessionPlayer};
        use crate::view::{CharState, GameRow};

        /// A Knight as it starts, so the stat check passes (level 9);
        /// `wrong`: one level more shown.
        fn player(slot: u64, name: &str, team: u32, wrong: bool) -> SessionPlayer {
            SessionPlayer {
                slot,
                character_type: 1,
                team_type: team,
                data: PlayerData {
                    name: name.to_owned(),
                    soul_level: if wrong { 10 } else { 9 },
                    attributes: Attributes {
                        vigor: 12,
                        attunement: 10,
                        endurance: 11,
                        vitality: 15,
                        strength: 13,
                        dexterity: 12,
                        intelligence: 9,
                        faith: 9,
                        luck: 7,
                    },
                    ..PlayerData::default()
                },
                net_handle: None,
            }
        }

        fn in_world(id: u64, steam: &str, character: &str, team: u32) -> PeerRow {
            let mut p = peer(id, steam);
            p.character = CharState::InWorld(Box::new(player(2, character, team, false)));
            p
        }

        fn game_row(slot: u64, name: &str) -> GameRow {
            GameRow {
                player: Box::new(player(slot, name, 16, false)),
                leaving: false,
            }
        }

        #[test]
        fn each_kind_of_row_has_its_names() {
            let mut s = running(vec![in_world(7, "Ashen Kestrel", "Sir Aldric", 1)]);
            s.conn_rows = vec![who(8, "Newcomer")];
            s.game_rows = vec![game_row(3, "Ysolde")];
            let b = Tracker::default().step(Some(&s), &OverlayLook::default(), Instant::now());
            let seen: Vec<_> = b
                .rows
                .iter()
                .map(|r| {
                    (
                        r.key,
                        r.side,
                        r.character.as_deref(),
                        r.steam.as_str(),
                        r.level,
                        r.connecting,
                    )
                })
                .collect();
            assert_eq!(
                seen,
                [
                    (
                        7,
                        Some(Side::Host),
                        Some("Sir Aldric"),
                        "Ashen Kestrel",
                        Some(9),
                        false
                    ),
                    (3, Some(Side::Invader), Some("Ysolde"), "", Some(9), false),
                    (8, None, None, "Newcomer", None, true),
                ]
            );
            assert!(b.rows.iter().all(|r| r.marks.is_empty()));
            assert!(b.alerts.is_empty());
        }

        #[test]
        fn the_switches_blank_one_name_and_keep_a_lone_one() {
            let mut s = running(vec![in_world(7, "Ashen Kestrel", "Sir Aldric", 1)]);
            s.game_rows = vec![game_row(3, "Ysolde")];
            let names = |look: &OverlayLook| {
                let b = Tracker::default().step(Some(&s), look, Instant::now());
                b.rows
                    .iter()
                    .map(|r| (r.character.clone(), r.steam.clone()))
                    .collect::<Vec<_>>()
            };
            let some = |n: &str| Some(n.to_owned());
            let look = OverlayLook {
                show_character: false,
                ..OverlayLook::default()
            };
            assert_eq!(
                names(&look),
                [
                    (None, "Ashen Kestrel".into()),
                    (some("Ysolde"), String::new())
                ]
            );
            let look = OverlayLook {
                show_steam: false,
                ..OverlayLook::default()
            };
            assert_eq!(
                names(&look),
                [
                    (some("Sir Aldric"), String::new()),
                    (some("Ysolde"), String::new())
                ]
            );
            // Both off: the name that leads stays.
            let look = OverlayLook {
                show_steam: false,
                show_character: false,
                ..OverlayLook::default()
            };
            assert_eq!(names(&look)[0], (some("Sir Aldric"), String::new()));
            let look = OverlayLook {
                steam_first: true,
                ..look
            };
            assert_eq!(names(&look)[0], (None, "Ashen Kestrel".into()));
        }

        #[test]
        fn by_side_host_then_phantoms_then_invaders() {
            let mut connecting = peer(1, "Late");
            connecting.state = SessionState::Connecting;
            let s = running(vec![
                in_world(2, "a", "Invader", 16),
                connecting,
                peer(3, "No character"),
                in_world(4, "b", "Phantom", 2),
                in_world(5, "c", "Mad", 31),
                in_world(6, "d", "Host", 1),
                in_world(7, "e", "Arena", 29),
            ]);
            let keys = |order| {
                let look = OverlayLook {
                    order,
                    // The order holds without the icons.
                    show_icon: false,
                    ..OverlayLook::default()
                };
                let b = Tracker::default().step(Some(&s), &look, Instant::now());
                b.rows.iter().map(|r| r.key).collect::<Vec<_>>()
            };
            assert_eq!(keys(OverlayOrder::Session), [2, 3, 4, 5, 6, 7, 1]);
            assert_eq!(keys(OverlayOrder::Side), [6, 4, 7, 2, 5, 3, 1]);
        }

        #[test]
        fn the_game_readers_alerts_and_marks() {
            let mut wrong = peer(4, "Corvin");
            wrong.character = CharState::InWorld(Box::new(player(4, "Lesser", 16, true)));
            let mut s = running(vec![
                in_world(2, "Ysolde", "Ysolde", 2),
                in_world(3, "Wren", "Wren", 2),
                wrong,
            ]);
            s.game_rows = vec![game_row(5, "Emmerich")];
            s.alerts = vec![
                Alert::IdMismatch {
                    who: who(2, "Ysolde"),
                    reported: None,
                },
                Alert::Invisible {
                    who: who(3, "Wren"),
                    secs: 40,
                },
                Alert::BlockedIdInGame {
                    name: "Emmerich".into(),
                    slot: 5,
                },
            ];
            let look = OverlayLook::default();
            let b = Tracker::default().step(Some(&s), &look, Instant::now());
            // The newest three of four, oldest first.
            assert_eq!(
                texts(&b),
                [
                    "Invisible player: Wren",
                    "Blocked player in your world: Emmerich",
                    "Invalid stats: Lesser (Corvin)",
                ]
            );
            assert!(b.alerts.iter().all(|a| a.bad));
            let marks: Vec<_> = b.rows.iter().map(|r| (r.key, r.marks.clone())).collect();
            assert_eq!(
                marks,
                [
                    (2, vec![Mark::Alert]),
                    (3, vec![]),
                    (4, vec![Mark::Alert]),
                    (5, vec![Mark::Blocked]),
                ]
            );
            // The first, alone.
            s.alerts.truncate(1);
            s.peers.truncate(1);
            s.game_rows.clear();
            let b = Tracker::default().step(Some(&s), &look, Instant::now());
            assert_eq!(texts(&b), ["Steam ID does not match: Ysolde"]);
            assert!(b.alerts[0].bad);
        }
    }
}
