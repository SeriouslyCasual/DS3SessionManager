//! The monitor's game-reader hook (`game` feature): the
//! real [`GameHook`] and [`GamePeer`] behind the dispatch in `hooks.rs`.
//!
//! - [`GameHook`]: the game reader (`gameview.rs`): as data for the
//!   snapshot (`view.rs`), each row's character, game-only and leaving
//!   rows, rows for players in the game's connection list with no Steam
//!   session yet (and their Steam names), the spoofed-ID alert, the
//!   invisible-player alert and the
//!   game-wide facts (session role, Recently Played With, join method,
//!   invasion search, the size of the game's block list; not in the
//!   table) and the ID-mismatch alert; also character names and "game
//!   reported another ID" facts in the player history (each slot's exact
//!   identity, `gameview::SlotId`), and the game slots' reported Steam IDs
//!   added to the accounts Steam is asked about. `monitor::render` formats
//!   them. Shared copies are not here: they need no game memory and are
//!   in every build (`monitor/shared_copies.rs`); the
//!   reader adds the `slot_other_id` word to a missed owner
//!   ([`GameHook::owner_miss_note`]).
//! - [`GamePeer`]: per-player state the game reader keeps (`PeerView::game`).

use super::{PeerView, SteamSide, Traffic};
use crate::MonitorArgs;
use crate::config::Settings;
use crate::gameview::{GameView, Shown};
use crate::model::SteamId;
use crate::store::Store;
use crate::view::{Alert, CharState, GameRow, RecentPlayer, Snapshot, Who};
use anyhow::Result;
use std::collections::HashMap;
use std::net::SocketAddrV4;

/// An "invisible" player: a player in the world who never appears on
/// this screen. Their Steam session is active, the game never gives them
/// a slot, and while this PC sends them game data only a trickle comes
/// back: the relay's check answers, none of the player's game data. The
/// pattern, held for [`INVISIBLE_AFTER_NS`], raises the alert.
const INVISIBLE_AFTER_NS: i128 = 20_000_000_000;
/// Packets a second from the player below which almost none of their game
/// data arrives (the relay's check answers alone are about 1–2).
const INVISIBLE_MAX_IN: f64 = 5.0;
/// Packets a second this PC sends the player above which it is clearly
/// sending game data.
const INVISIBLE_MIN_OUT: f64 = 20.0;
/// How long the pattern may lapse (a burst of the player's data, a quiet
/// moment in this PC's sending) before the hold starts over. A game slot
/// ends it at once.
const INVISIBLE_LAPSE_NS: i128 = 2_000_000_000;

/// Whether a player looks invisible right now: active Steam session, no
/// game slot (and never one this session), almost nothing coming in while
/// this PC keeps sending.
pub fn looks_invisible(active: bool, in_world: bool, pps_in: f64, pps_out: f64) -> bool {
    active && !in_world && pps_in < INVISIBLE_MAX_IN && pps_out > INVISIBLE_MIN_OUT
}

/// Per-player state of the game reader, reset when the session ends.
#[derive(Default)]
pub struct GamePeer {
    /// Since when the player has looked invisible (`looks_invisible`), and
    /// whether the alert was logged for this session.
    invisible_since: Option<i128>,
    invisible_logged: bool,
    /// Since when the pattern has lapsed while `invisible_since` holds (see
    /// [`INVISIBLE_LAPSE_NS`]).
    invisible_lapse: Option<i128>,
}

#[cfg(test)]
impl GamePeer {
    /// A player whose invisible alert fired at `since` (for table tests).
    pub fn invisible_for_tests(since: i128) -> Self {
        Self {
            invisible_since: Some(since),
            invisible_logged: true,
            invisible_lapse: None,
        }
    }
}

/// What one poll of the invisible check logs.
#[derive(Debug, PartialEq)]
enum InvisibleChange {
    None,
    Alert,
    End,
}

/// One poll of the invisible check for a player: `pattern` is
/// [`looks_invisible`] now, `in_world` whether the game gave them a slot
/// (this session). The pattern must hold [`INVISIBLE_AFTER_NS`]; a lapse
/// of up to [`INVISIBLE_LAPSE_NS`] doesn't restart the hold (or end an
/// alert), a game slot does at once.
fn invisible_poll(gp: &mut GamePeer, pattern: bool, in_world: bool, t: i128) -> InvisibleChange {
    let end = |gp: &mut GamePeer| {
        gp.invisible_since = None;
        gp.invisible_lapse = None;
        if std::mem::take(&mut gp.invisible_logged) {
            InvisibleChange::End
        } else {
            InvisibleChange::None
        }
    };
    if in_world {
        return end(gp);
    }
    match gp.invisible_since {
        None if pattern => {
            gp.invisible_since = Some(t);
            InvisibleChange::None
        }
        None => InvisibleChange::None,
        Some(s) if pattern => {
            gp.invisible_lapse = None;
            if t - s >= INVISIBLE_AFTER_NS && !gp.invisible_logged {
                gp.invisible_logged = true;
                InvisibleChange::Alert
            } else {
                InvisibleChange::None
            }
        }
        Some(_) => {
            let lapse = *gp.invisible_lapse.get_or_insert(t);
            if t - lapse > INVISIBLE_LAPSE_NS {
                end(gp)
            } else {
                InvisibleChange::None
            }
        }
    }
}

/// The game reader inside the monitor, on unless `--no-game` or
/// `read_game = false` in the settings file (read-only).
pub struct GameHook {
    game: Option<GameView>,
}

impl GameHook {
    /// A hook around a ready-made reader state (for table tests).
    #[cfg(test)]
    pub fn for_tests(g: Option<GameView>) -> Self {
        Self { game: g }
    }

    /// Start the reader unless `--no-game` or `read_game = false` in the
    /// settings file, and record it in the run (`game_reader`).
    pub fn start(args: &MonitorArgs, settings: &Settings, store: &Store) -> Result<Self> {
        let on = !args.no_game && settings.read_game;
        let game = on.then(GameView::new);
        store.set_meta("game_reader", if game.is_some() { "on" } else { "off" })?;
        Ok(Self { game })
    }

    /// Whether the reader runs in this monitor (neither `--no-game` nor
    /// `read_game = false`); the actions act only through it.
    pub fn reader_on(&self) -> bool {
        self.game.is_some()
    }

    /// The word added to a missed owner's event (`owner_unknown`,
    /// `monitor/shared_copies.rs`): `slot_other_id` when the player is, at
    /// this poll, paired by timing with a slot or matched to one by the
    /// connection list (that slot carries another game-side ID).
    pub fn owner_miss_note(&self, id: SteamId) -> Option<&'static str> {
        let g = self.game.as_ref()?;
        matches!(g.shown_slot(id), Some((_, Shown::Paired | Shown::Altered)))
            .then_some("slot_other_id")
    }

    /// The local Steam account, for the game's connection list (an entry
    /// naming it is usable; a remote slot matched to it is a conflict).
    pub fn set_local(&mut self, id: SteamId) {
        if let Some(g) = self.game.as_mut() {
            g.set_local(id);
        }
    }

    /// The game restarted: drop the reader (it re-attaches on a later poll).
    pub fn detach(&mut self, store: &Store, t: i128) -> Result<()> {
        if let Some(g) = self.game.as_mut() {
            g.detach(store, t)?;
        }
        Ok(())
    }

    /// Add the IDs the game's slots report to the accounts Steam is asked
    /// about. The reported IDs on purpose, whatever each slot's identity
    /// (`gameview::SlotId`): asking about them is what tells a reported ID
    /// with a live session from one without (the identity check, the
    /// blocked-ID alert). A connection-list account is a live session
    /// already, and a pairing by timing adds nothing to ask.
    pub fn extend_watch(&self, extra: &mut Vec<SteamId>) {
        if let Some(g) = self.game.as_ref() {
            extra.extend(g.players.iter().filter_map(|p| p.data.steam_id));
        }
    }

    /// Game slots: who is in the world, matched to Steam's sessions (`live`,
    /// the players with a live session).
    pub fn poll(
        &mut self,
        live: &std::collections::HashSet<SteamId>,
        is_blocked: impl Fn(SteamId) -> bool,
        store: &Store,
        t: i128,
    ) -> Result<()> {
        if let Some(g) = self.game.as_mut() {
            g.poll(live, is_blocked, store, t)?;
        }
        Ok(())
    }

    /// Once a poll: the players in the game's connection list that have no
    /// live Steam session in `live` (the sessions the table shows), had
    /// none since their entry appeared, and have no slot, for the `N` rows,
    /// and their Steam persona names (`persona`:
    /// Steam's cache, which asks for a missing name without waiting; it
    /// shows on a later poll).
    pub fn refresh_entries(
        &mut self,
        live: &std::collections::HashSet<SteamId>,
        t: i128,
        persona: impl FnMut(SteamId) -> Option<String>,
    ) {
        if let Some(g) = self.game.as_mut() {
            g.refresh_entries(live, t, persona);
        }
    }

    /// Invisible players: connected, never loaded by the game, and almost
    /// none of their game data arriving (needs the game reader attached).
    pub fn invisible_step(
        &self,
        current: &[SteamId],
        peers: &mut HashMap<SteamId, PeerView>,
        traffic: &HashMap<SocketAddrV4, Traffic>,
        side: &SteamSide,
        store: &Store,
        t: i128,
    ) -> Result<()> {
        let Some(g) = self.game.as_ref().filter(|g| g.attached()) else {
            return Ok(());
        };
        for id in current {
            // A slot matched to the session by the connection list, or
            // paired with it by timing, counts: the game did load the
            // player (an alert only, nothing acts on it).
            let in_world = g.shown_slot(*id).is_some() || g.shown_in_world(*id);
            let Some(v) = peers.get_mut(id) else { continue };
            // Every endpoint counted for the player, its session's own relay
            // endpoints included (`PeerView::rate_endpoints`).
            let (pin, pout) = super::peer_pps(v, traffic, side, t);
            let (pin, pout) = (pin.unwrap_or(0.0), pout.unwrap_or(0.0));
            let pattern = looks_invisible(v.state.active, in_world, pin, pout);
            match invisible_poll(&mut v.game, pattern, in_world, t) {
                InvisibleChange::None => {}
                // The detail: the player and the rates in and out (pps).
                InvisibleChange::Alert => {
                    store.event(t, "invisible", &format!("{id} {pin:.0} {pout:.0}"))?;
                }
                InvisibleChange::End => store.event(t, "invisible_end", &id.to_string())?,
            }
        }
        Ok(())
    }

    /// Whether `id` holds a game slot now or has held one during its
    /// current Steam session, for "probably blocked you" (the monitor keeps
    /// the answer for the whole session). `None` while the reader isn't
    /// attached (off, or the game not readable yet). By exact identity
    /// only (`gameview::SlotId::exact`: the game's connection list once
    /// proven, else the slot's own ID): a player whose game reports another
    /// ID still held a slot. A pairing by timing never feeds blocking back.
    /// A slot in conflict counts for the ID it reports, as before the
    /// connection list was read (counting it can only withhold a
    /// block-back).
    pub fn held_game_slot(&self, id: SteamId) -> Option<bool> {
        let g = self.game.as_ref().filter(|g| g.attached())?;
        Some(g.held_slot(id))
    }

    /// The game's copy of this account's block list, for temporary blocks
    /// (`tempblock.rs`). `None` while the reader isn't attached or the list
    /// could not be read; the time rule decides then.
    pub fn game_blocked(&self) -> Option<&std::collections::HashSet<SteamId>> {
        self.game.as_ref().filter(|g| g.attached())?.game_blocked()
    }

    /// The attached game, for the actions hook (`hooks_actions.rs`); `None`
    /// while the reader is off or not attached.
    #[cfg(feature = "actions")]
    pub fn game(&self) -> Option<&crate::game::Game> {
        self.game.as_ref()?.game()
    }

    /// The player's character name, for the player history: the slot whose
    /// exact identity is `id` (`gameview::SlotId::exact`), never a pairing
    /// by timing or a slot in conflict. Borrowed: the history copies it
    /// only when it is new.
    pub fn char_name(&self, id: SteamId) -> Option<&str> {
        self.game
            .as_ref()
            .and_then(|g| g.exact_slot(id))
            .map(|p| p.data.name.as_str())
    }

    /// For the player history: when `id`'s slot is theirs through the
    /// game's connection list while it reports another ID, the kind of the
    /// reported ID (`gameview::id_class`).
    pub fn id_altered(&self, id: SteamId) -> Option<&'static str> {
        self.game.as_ref()?.altered_class(id)
    }

    /// For the player history: the ID `id`'s slot reports in that case,
    /// when it reads. It may be some other person's real account.
    pub fn id_reported(&self, id: SteamId) -> Option<SteamId> {
        self.game.as_ref()?.altered_reported(id)
    }

    /// For the player history: what the stat check found when the
    /// attributes of `id`'s character can't be real (`statcheck::mark`).
    /// Only for the slot whose exact identity is `id`, as for the name.
    /// Asked every poll until found: builds no text for allowed
    /// attributes.
    pub fn invalid_stats(&self, id: SteamId) -> Option<String> {
        let p = self.game.as_ref()?.exact_slot(id)?;
        crate::statcheck::mark(&crate::statcheck::Input::of(p))
    }

    /// End of run: log a leave for everyone still in a slot.
    pub fn finish(&mut self, store: &Store, t: i128) -> Result<()> {
        if let Some(g) = self.game.as_mut() {
            g.end_stays(store, t)?;
        }
        Ok(())
    }

    /// The game reader's parts of a snapshot: each row's character, matched
    /// by the game-side Steam ID, else by the game's connection list while
    /// the slot reports another ID (`gameview::ConnMatch`, marked), else
    /// paired with a slot by timing (`gameview::Pairing`, marked), and a row
    /// for each player the game has in a slot whose game-side ID has no
    /// Steam session and that is not matched or paired, then for each player
    /// whose Steam session just ended while their slot is still filled (the
    /// session ends ~0.5 s before the slot clears). Also the game-wide
    /// facts for front ends (the table doesn't show them): session role,
    /// Recently Played With, join method, invasion search and the game's
    /// block list (count and seconds to its next refresh).
    pub fn annotate(&self, snap: &mut Snapshot) {
        let Some(g) = self.game.as_ref() else { return };
        if g.attached() {
            for row in &mut snap.peers {
                row.character = match g.shown_slot(row.steam_id) {
                    Some((p, Shown::Own)) => CharState::InWorld(Box::new(p.clone())),
                    Some((p, Shown::Altered)) => CharState::Altered(Box::new(p.clone())),
                    Some((p, Shown::Paired)) => CharState::Paired(Box::new(p.clone())),
                    None => CharState::Unmatched {
                        was_in_world: g.shown_in_world(row.steam_id),
                    },
                };
            }
        }
        let rows = g.game_only().map(|(p, _)| (p, false));
        snap.game_rows = rows
            .chain(g.leaving().map(|p| (p, true)))
            .map(|(p, leaving)| GameRow {
                player: Box::new(p.clone()),
                leaving,
            })
            .collect();
        // Players the connection list has before Steam reports a session
        // (st `N`), as `refresh_entries` found them against the live
        // sessions this table shows: never a second row for one ID.
        snap.conn_rows = g
            .early_entries()
            .into_iter()
            .map(|(steam_id, name)| Who { steam_id, name })
            .collect();
        snap.session_role = g.session_role();
        snap.recent = g
            .recent_players()
            .iter()
            .map(|d| RecentPlayer {
                name: d.name.clone(),
                steam_id: d.steam_id,
                soul_level: d.soul_level,
                covenant: d.covenant,
            })
            .collect();
        snap.join_method = g.join_method();
        snap.searching_invasion = g.searching_invasion();
        snap.game_block_count = g.game_blocked().map(|s| s.len());
        snap.game_block_refresh_s = g.block_refresh_in_s();
    }

    /// Why each `G` row has no Steam session, and blocked IDs in the game
    /// that Steam has no session with (a spoofed or hidden identity).
    pub fn alerts(&self) -> Vec<Alert> {
        use crate::game::Identity;
        let Some(g) = self.game.as_ref() else {
            return Vec::new();
        };
        let only = g.game_only().map(|(p, i)| Alert::GameOnly {
            name: p.data.name.clone(),
            slot: p.slot,
            unreadable: *i == Identity::Unreadable,
        });
        let spoofed = g.spoofed_blocked.iter().map(|&i| Alert::BlockedIdInGame {
            name: g.players[i].data.name.clone(),
            slot: g.players[i].slot,
        });
        only.chain(spoofed).collect()
    }

    /// Players whose game reports another ID than the account the game's
    /// connection list names for their slot (`ConnMatch`, shown `!`), then
    /// invisible players (see `looks_invisible`).
    pub fn peer_alerts(&self, shown: &[(SteamId, &PeerView)], t_now: i128) -> Vec<Alert> {
        // A match exists only while attached (a detach clears them).
        let mismatch = shown.iter().filter_map(|(id, v)| {
            let g = self.game.as_ref()?;
            match g.shown_slot(*id) {
                Some((p, Shown::Altered)) => Some(Alert::IdMismatch {
                    who: super::who(*id, v),
                    reported: p.data.steam_id,
                }),
                _ => None,
            }
        });
        let invisible = shown
            .iter()
            .filter(|(_, v)| v.game.invisible_logged)
            .map(|(id, v)| Alert::Invisible {
                who: super::who(*id, v),
                secs: v
                    .game
                    .invisible_since
                    .map_or(0, |s| (t_now - s) / 1_000_000_000),
            });
        mismatch.chain(invisible).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        GameHook, GamePeer, INVISIBLE_AFTER_NS, INVISIBLE_LAPSE_NS, InvisibleChange,
        invisible_poll, looks_invisible,
    };
    use crate::game::{JoinMethod, PlayerData, SessionRole};
    use crate::model::SteamId;
    use crate::view::{RecentPlayer, Snapshot};

    #[test]
    fn game_facts_reach_the_snapshot() {
        let mut g = crate::gameview::GameView::new();
        let recent = PlayerData {
            name: "Wanderer".into(),
            steam_id: Some(SteamId(76561198000000001)),
            soul_level: 80,
            covenant: 2,
            ..Default::default()
        };
        g.set_facts_for_tests(
            Some(SessionRole::Host),
            vec![recent],
            Some(JoinMethod::RedEyeOrb),
            Some(true),
            Some([SteamId(76561198000000002), SteamId(76561198000000003)].into()),
            Some(249.0),
        );
        let mut snap = Snapshot::default();
        GameHook::for_tests(Some(g)).annotate(&mut snap);
        assert_eq!(snap.session_role, Some(SessionRole::Host));
        assert_eq!(
            snap.recent,
            vec![RecentPlayer {
                name: "Wanderer".into(),
                steam_id: Some(SteamId(76561198000000001)),
                soul_level: 80,
                covenant: 2,
            }]
        );
        assert_eq!(snap.join_method, Some(JoinMethod::RedEyeOrb));
        assert_eq!(snap.searching_invasion, Some(true));
        assert_eq!(snap.game_block_count, Some(2));
        assert_eq!(snap.game_block_refresh_s, Some(249.0));

        // Reader off: the facts stay unknown.
        let mut snap = Snapshot::default();
        GameHook::for_tests(None).annotate(&mut snap);
        assert_eq!(snap.session_role, None);
        assert!(snap.recent.is_empty());
        assert_eq!(snap.join_method, None);
        assert_eq!(snap.searching_invasion, None);
        assert_eq!(snap.game_block_count, None);
        assert_eq!(snap.game_block_refresh_s, None);
    }

    /// A player whose slot reports another ID, proven by the connection
    /// list: the history gets their character name and the kind of the
    /// reported ID under the real account, and the alert line names them.
    /// The same slot paired by timing (no list) gives neither, and no
    /// alert; the reported ID is never a history key.
    #[test]
    fn an_altered_id_is_the_connection_players_and_alerted() {
        use crate::game::{ConnEntry, SessionPlayer};
        use crate::model::P2PState;
        use crate::store::Store;
        use crate::view::Alert;
        let (a, b) = (SteamId(76561198000000101), SteamId(76561198000000102));
        let x = SteamId(0x0111_4881_0000_0201);
        let slot = |n: u64, name: &str, id: SteamId, h: u64| SessionPlayer {
            slot: n,
            character_type: 0,
            team_type: 1,
            data: PlayerData {
                name: name.into(),
                steam_id: Some(id),
                steam_id_text: format!("{:016x}", id.0),
                soul_level: 120,
                ..Default::default()
            },
            net_handle: Some(h),
        };
        let dir = std::env::temp_dir().join(format!("ds3sm-hook-altered-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir.join("run.sqlite")).unwrap();
        let live: std::collections::HashSet<SteamId> = [a, b].into();
        let both = vec![slot(1, "Modded", x, 10), slot(2, "Ordinary", b, 11)];
        let list = vec![
            ConnEntry {
                handle: 10,
                steam_id: a.0,
            },
            ConnEntry {
                handle: 11,
                steam_id: b.0,
            },
        ];
        let state = P2PState {
            active: true,
            connecting: false,
            error: 0,
            using_relay: false,
            bytes_queued: 0,
            packets_queued: 0,
            remote: None,
        };
        let views: Vec<(SteamId, super::PeerView)> = [a, b]
            .into_iter()
            .map(|p| (p, super::PeerView::new(state.clone(), 20)))
            .collect();
        let shown: Vec<(SteamId, &super::PeerView)> = views.iter().map(|(p, v)| (*p, v)).collect();
        let mismatches = |hook: &GameHook| -> Vec<SteamId> {
            hook.peer_alerts(&shown, 0)
                .into_iter()
                .filter_map(|al| match al {
                    Alert::IdMismatch { who, .. } => Some(who.steam_id),
                    _ => None,
                })
                .collect()
        };

        let mut g = crate::gameview::GameView::new();
        g.slots_read_with_conn_for_tests(both.clone(), Ok(list), &live, &store, 0)
            .unwrap();
        let hook = GameHook::for_tests(Some(g));
        assert_eq!(hook.char_name(a), Some("Modded"));
        assert_eq!(hook.id_altered(a), Some("nonstandard"));
        assert_eq!(hook.id_reported(a), Some(x));
        assert_eq!(hook.id_reported(b), None);
        assert_eq!(hook.char_name(x), None);
        assert_eq!(hook.char_name(b), Some("Ordinary"));
        assert_eq!(hook.id_altered(b), None);
        assert_eq!(mismatches(&hook), [a]);
        // A missed owner of a's session would say its slot carries another
        // ID; b's slot is b's own.
        assert_eq!(hook.owner_miss_note(a), Some("slot_other_id"));
        assert_eq!(hook.owner_miss_note(b), None);

        // Without the list: a pairing by timing at best, which feeds none.
        let mut g = crate::gameview::GameView::new();
        let only_a: std::collections::HashSet<SteamId> = [a].into();
        let modded = vec![slot(1, "Modded", x, 10)];
        for i in 0..80 {
            let t = i as i128 * 500_000_000;
            let players = if i < 40 { Vec::new() } else { modded.clone() };
            g.slots_read_for_tests(players, &only_a, &|_| false, &store, t)
                .unwrap();
        }
        assert!(matches!(
            g.shown_slot(a),
            Some((_, crate::gameview::Shown::Paired))
        ));
        assert!(!g.held_slot(a));
        let hook = GameHook::for_tests(Some(g));
        assert_eq!(hook.char_name(a), None);
        assert_eq!(hook.id_altered(a), None);
        assert!(mismatches(&hook).is_empty());
        // Paired by timing: still a slot under another ID.
        assert_eq!(hook.owner_miss_note(a), Some("slot_other_id"));
        assert_eq!(GameHook::for_tests(None).owner_miss_note(a), None);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A slot whose ID does not read (kept by the game reader after two
    /// same reads) is a `G` row whose alert says so, under its own slot:
    /// another `G` row of the same character name does not take it.
    #[test]
    fn an_unreadable_id_is_alerted_for_its_slot() {
        use crate::game::SessionPlayer;
        use crate::store::Store;
        use crate::view::Alert;
        let player = |n: u64, sid: Option<SteamId>, text: &str| SessionPlayer {
            slot: n,
            character_type: 0,
            team_type: 1,
            data: PlayerData {
                name: "Twin".into(),
                steam_id: sid,
                steam_id_text: text.into(),
                soul_level: 120,
                ..Default::default()
            },
            net_handle: None,
        };
        let other = SteamId(76561198000000103);
        let slots = vec![
            player(1, None, "01700001000056ba"),
            player(2, Some(other), &format!("{:016x}", other.0)),
        ];
        let dir = std::env::temp_dir().join(format!("ds3sm-hook-unread-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir.join("run.sqlite")).unwrap();
        let mut g = crate::gameview::GameView::new();
        g.slots_read_for_tests(slots, &Default::default(), &|_| false, &store, 0)
            .unwrap();
        let alerts = GameHook::for_tests(Some(g)).alerts();
        let only: Vec<(u64, bool)> = alerts
            .iter()
            .filter_map(|a| match a {
                Alert::GameOnly {
                    slot, unreadable, ..
                } => Some((*slot, *unreadable)),
                _ => None,
            })
            .collect();
        assert_eq!(only, [(1, true), (2, false)]);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The alert's text.
    #[test]
    fn the_mismatch_alert_says_possibly_spoofed() {
        let who = crate::view::Who {
            steam_id: SteamId(76561198000000101),
            name: Some("Alpha".into()),
        };
        let text = crate::monitor::alert_text(&crate::view::Alert::IdMismatch {
            who,
            reported: None,
        });
        assert!(text.starts_with("ID MISMATCH Alpha: "), "{text}");
        assert!(text.contains("possibly spoofed"), "{text}");
        assert!(text.ends_with('\n'));
    }

    /// `read_game = false` in the settings switches the game reader off,
    /// as `--no-game` does; the run's meta says so, and no alarm about it
    /// is raised. "Find shared copies" (`owner_reader`) has no part in it
    /// (`monitor/shared_copies.rs`).
    #[test]
    fn the_game_reader_follows_its_settings_and_is_recorded() {
        use crate::config::Settings;
        use crate::store::Store;
        use clap::Parser;
        #[derive(Parser)]
        struct Args {
            #[command(flatten)]
            monitor: crate::MonitorArgs,
        }
        let dir = std::env::temp_dir().join(format!("ds3sm-owner-switch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let meta = |store: &Store, key: &str| -> String {
            store
                .conn_for_tests()
                .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
                .unwrap()
        };
        let args = |extra: &[&str]| {
            let mut v = vec!["ds3sm"];
            v.extend_from_slice(extra);
            Args::try_parse_from(v).unwrap().monitor
        };
        for (i, (on, no_game, read_game, want)) in [
            (true, false, true, "on"),
            (false, false, true, "on"),
            (true, true, true, "off"),
            (true, false, false, "off"),
        ]
        .into_iter()
        .enumerate()
        {
            let store = Store::open(&dir.join(format!("run{i}.sqlite"))).unwrap();
            let settings = Settings {
                owner_reader: on,
                read_game,
                ..Settings::default()
            };
            let a = args(if no_game { &["--no-game"] } else { &[] });
            let hook = GameHook::start(&a, &settings, &store).unwrap();
            assert_eq!(meta(&store, "game_reader").as_str(), want);
            assert_eq!(hook.reader_on(), !no_game && read_game);
            assert!(hook.alerts().is_empty());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_invisible_pattern() {
        // 1-2 packets/s in, 41-68 out, no slot.
        assert!(looks_invisible(true, false, 2.0, 60.0));
        // In the world, or their data arriving, or nothing sent: not invisible.
        assert!(!looks_invisible(true, true, 2.0, 60.0));
        assert!(!looks_invisible(true, false, 30.0, 60.0));
        assert!(!looks_invisible(true, false, 0.0, 2.0));
        assert!(!looks_invisible(false, false, 0.0, 60.0));
    }

    /// A short lapse of the pattern (one poll of data, a pause in sending)
    /// doesn't restart the 20 s hold or end the alert; a longer one does,
    /// and a game slot ends it at once.
    #[test]
    fn the_invisible_hold_survives_a_short_lapse() {
        const S: i128 = 1_000_000_000;
        let half = S / 2;
        let mut gp = GamePeer::default();
        let mut t = 0;
        let poll = invisible_poll;
        // 12 s of the pattern, a 1.5 s lapse, then the pattern again: the
        // alert fires 20 s after the start.
        while t < 12 * S {
            assert_eq!(poll(&mut gp, true, false, t), InvisibleChange::None);
            t += half;
        }
        for _ in 0..3 {
            assert_eq!(poll(&mut gp, false, false, t), InvisibleChange::None);
            t += half;
        }
        while t < INVISIBLE_AFTER_NS {
            assert_eq!(poll(&mut gp, true, false, t), InvisibleChange::None);
            t += half;
        }
        assert_eq!(poll(&mut gp, true, false, t), InvisibleChange::Alert);
        assert_eq!(poll(&mut gp, true, false, t + half), InvisibleChange::None);
        // A lapse longer than the limit ends the alert.
        let lapse0 = t + S;
        assert_eq!(poll(&mut gp, false, false, lapse0), InvisibleChange::None);
        assert_eq!(
            poll(&mut gp, false, false, lapse0 + INVISIBLE_LAPSE_NS),
            InvisibleChange::None
        );
        assert_eq!(
            poll(&mut gp, false, false, lapse0 + INVISIBLE_LAPSE_NS + half),
            InvisibleChange::End
        );
        // The hold starts over; a game slot ends the alert at once.
        let t0 = lapse0 + 10 * S;
        assert_eq!(poll(&mut gp, true, false, t0), InvisibleChange::None);
        assert_eq!(
            poll(&mut gp, true, false, t0 + INVISIBLE_AFTER_NS - half),
            InvisibleChange::None
        );
        assert_eq!(
            poll(&mut gp, true, false, t0 + INVISIBLE_AFTER_NS),
            InvisibleChange::Alert
        );
        assert_eq!(
            poll(&mut gp, false, true, t0 + INVISIBLE_AFTER_NS + half),
            InvisibleChange::End
        );
        assert_eq!(
            poll(&mut gp, false, true, t0 + INVISIBLE_AFTER_NS + S),
            InvisibleChange::None
        );
    }
}
