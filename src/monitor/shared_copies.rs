//! Shared copies inside the monitor: who owns each
//! player's copy of the game, and the Family Sharing lender of a lent one
//! (`lender.rs`), from Steam's ticket validations on this program's own
//! Steam connection (`steam::Steam::validations`). In every build: it
//! needs Steam only, and "Find shared copies" (`owner_reader` in the
//! settings file, on by default).
//!
//! [`SharedCopies`] takes the validations each poll, gives the session
//! list to the run's [`Owners`], logs what they find (`lender::event`),
//! gives each row its owner state and the shared-copy note below the
//! table, and keeps the lenders in the player history both ways
//! ([`SharedCopies::note_lenders`]).
//!
//! In every build, with or without the game reader. The game reader
//! adds one word to a missed owner's event,
//! `slot_other_id` (`GameHook::owner_miss_note`).

use super::PeerView;
use crate::config::Settings;
use crate::history::{self, History};
use crate::lender::{self, Found, Owner, Owners};
use crate::model::SteamId;
use crate::steam::Validation;
use crate::store::Store;
use crate::view::{Alert, OwnerState, Snapshot, Who};
use anyhow::Result;
use std::collections::HashSet;

/// Said once at start, and when a reload switches it off, while
/// `owner_reader = false`.
const OWNER_READER_OFF_NOTE: &str = "note: owner_reader = false in ds3sm.toml: shared (lent) copies are not detected while it is off; lenders remembered from earlier runs are still shown";

/// The run's shared copies (`lender::Owners`), on unless `owner_reader =
/// false` in the settings file.
pub struct SharedCopies {
    owners: Owners,
}

impl SharedCopies {
    /// A ready-made state (for tests).
    #[cfg(test)]
    pub fn for_tests(owners: Owners) -> Self {
        Self { owners }
    }

    /// Take Steam's validations unless `owner_reader = false` in the
    /// settings file, and record the setting in the run (`owner_reader`,
    /// as at the start). Switched off, that is said once here (no alarm
    /// later: it is the user's choice).
    pub fn start(settings: &Settings, store: &Store) -> Result<Self> {
        let on = settings.owner_reader;
        store.set_meta("owner_reader", if on { "on" } else { "off" })?;
        if !on {
            println!("{OWNER_READER_OFF_NOTE}");
        }
        Ok(Self {
            owners: Owners::new(on),
        })
    }

    /// Steam's ticket validations that reached this program since the last
    /// poll, at `t`: each given to the run's shared copies, and an answer
    /// for a player already listed logged at once (`lender::event`).
    pub fn validations(&mut self, v: &[Validation], store: &Store, t: i128) -> Result<()> {
        for v in v {
            let found = self.owners.observe(v.player, v.result, v.owner, t);
            // A validation answers or waits: it never gives up on anyone.
            log(&found, |_| None, store, t)?;
        }
        Ok(())
    }

    /// "Find shared copies" (`owner_reader`) from the reloaded settings
    /// file: Steam's validations are taken, or not, from now on. Returns
    /// whether it changed.
    pub fn set_on(&mut self, on: bool) -> bool {
        let changed = self.owners.set_on(on);
        if changed && !on {
            // As at the start: said once, no alarm.
            println!("{OWNER_READER_OFF_NOTE}");
        }
        changed
    }

    /// The session list (`live`, the players with a live session) at `t`:
    /// answers that waited for their player's listing, give-ups, and
    /// `lender_changed <player> owns` for a player with a lender remembered
    /// from an earlier run who owns the game now (once per run).
    /// `miss_note`: a word the optional hook adds to a missed owner's event
    /// (`owner_unknown`).
    pub fn poll(
        &mut self,
        live: &HashSet<SteamId>,
        miss_note: impl Fn(SteamId) -> Option<&'static str>,
        store: &Store,
        t: i128,
    ) -> Result<()> {
        let players: Vec<SteamId> = live.iter().copied().collect();
        let found = self.owners.session(&players, t);
        log(&found, miss_note, store, t)?;
        for p in self.owners.lender_changes() {
            store.event(t, "lender_changed", &format!("{p} owns"))?;
        }
        Ok(())
    }

    /// Each row's owner state, for a front end.
    pub fn annotate(&self, snap: &mut Snapshot) {
        for row in &mut snap.peers {
            row.owner = owner_state(&self.owners, row.steam_id);
        }
    }

    /// The note below the table for each shown player on a lent copy of
    /// the game.
    pub fn alerts(&self, shown: &[(SteamId, &PeerView)]) -> Vec<Alert> {
        shown
            .iter()
            .filter_map(|(id, v)| match owner_state(&self.owners, *id) {
                OwnerState::SharedBy { lender, remembered } => Some(Alert::SharedCopy {
                    who: super::who(*id, v),
                    lender,
                    remembered,
                }),
                _ => None,
            })
            .collect()
    }

    /// Shared copies and the player history, both ways:
    /// - each new player of `current` (once per run) with a lender recorded
    ///   by an earlier run (the newest whose pair the user did not unlink or
    ///   dismiss) gets the remembered note
    ///   (`lender::Owners::remember_lender`; the link exists already, so
    ///   blocking works without a new answer);
    /// - the lenders Steam named are recorded and linked to every player on
    ///   the same lender (`History::note_lender`, which also feeds
    ///   `block_reason`), and the lender's last known Steam name is kept
    ///   for the display.
    pub fn note_lenders(&mut self, h: &mut History, current: &[SteamId], t: i128) -> Result<()> {
        let g = &mut self.owners;
        for id in g.lender_lookups(current) {
            for value in h.values(id, history::LENDER)? {
                let Ok(n) = value.parse::<u64>() else {
                    continue;
                };
                let lender = SteamId(n);
                if !h.dismissed(id, lender)? {
                    g.remember_lender(id, lender);
                    lender_name(g, h, lender)?;
                    break;
                }
            }
        }
        for (player, lender) in g.take_lenders() {
            h.note_lender(player, lender, t)?;
            lender_name(g, h, lender)?;
        }
        Ok(())
    }
}

/// Log the findings `found` (`lender::event`); a miss (`owner_unknown`)
/// ends in the word `miss_note` gives for its player, if any.
fn log(
    found: &[Found],
    miss_note: impl Fn(SteamId) -> Option<&'static str>,
    store: &Store,
    t: i128,
) -> Result<()> {
    for f in found {
        let (kind, mut detail) = lender::event(f);
        if let Found::GaveUp { player } | Found::LeftWaiting { player, .. } = *f
            && let Some(word) = miss_note(player)
        {
            detail.push(' ');
            detail.push_str(word);
        }
        store.event(t, kind, &detail)?;
    }
    Ok(())
}

/// Keep `lender`'s last known Steam name (from the player history) for the
/// display.
fn lender_name(g: &mut Owners, h: &History, lender: SteamId) -> Result<()> {
    if let Some(name) = h.values(lender, history::STEAM_NAME)?.into_iter().next() {
        g.set_lender_name(lender, name);
    }
    Ok(())
}

/// The snapshot's view of what is known about `id`'s copy: Steam's answer
/// this run, else the lender remembered from an earlier run.
fn owner_state(g: &Owners, id: SteamId) -> OwnerState {
    let shared = |l: SteamId, remembered| OwnerState::SharedBy {
        lender: Who {
            steam_id: l,
            name: g.lender_name(l).map(str::to_string),
        },
        remembered,
    };
    match g.owner(id) {
        Some(Owner::Own) => OwnerState::OwnsGame,
        Some(Owner::SharedBy(l)) => shared(l, false),
        Some(Owner::Failed(n)) => OwnerState::TicketFailed(n),
        Some(Owner::Unknown) | None => g
            .remembered_lender(id)
            .map_or(OwnerState::Unknown, |l| shared(l, true)),
    }
}

#[cfg(test)]
mod tests {
    use super::{OwnerState, Owners, SharedCopies, Who, owner_state};
    use crate::model::{P2PState, SteamId};
    use crate::view::Alert;

    /// A lent copy reaches the per-player owner state and the note below
    /// the table, with the lender's name once the history gave one; a
    /// lender remembered from an earlier run is marked until an answer
    /// this run confirms it, replaced by a different lender, or dropped
    /// when the player owns the game now (reported once).
    #[test]
    fn a_shared_copy_reaches_the_rows_and_the_notes() {
        // Individual accounts in the public universe (synthetic).
        let id = |n: u64| SteamId(0x0110_0001_0000_0000 | n);
        let (a, b, c, d, e, l, m) = (id(1), id(2), id(3), id(4), id(5), id(6), id(7));
        let mut owners = Owners::new(true);
        // Steam's answers before the listing: a borrows from l, b owns the
        // game, d owns it now, e borrows from m.
        for (p, o) in [(a, l), (b, b), (d, d), (e, m)] {
            assert!(owners.observe(p.0, 0, o.0, 0).is_empty());
        }
        assert_eq!(owners.session(&[a, b, c, d, e], 1).len(), 4);
        // Remembered from earlier runs: all from l; c not answered this run.
        for p in [a, c, d, e] {
            owners.remember_lender(p, l);
        }
        let who = |steam_id, name: Option<&str>| Who {
            steam_id,
            name: name.map(str::to_string),
        };
        let shared = |by, remembered| OwnerState::SharedBy {
            lender: who(by, None),
            remembered,
        };
        assert_eq!(owner_state(&owners, a), shared(l, false));
        assert_eq!(owner_state(&owners, b), OwnerState::OwnsGame);
        assert_eq!(owner_state(&owners, c), shared(l, true));
        assert_eq!(owner_state(&owners, d), OwnerState::OwnsGame);
        assert_eq!(owner_state(&owners, e), shared(m, false));
        assert_eq!(owner_state(&owners, l), OwnerState::Unknown);
        assert_eq!(owners.lender_changes(), [d]);
        assert!(owners.lender_changes().is_empty());
        owners.set_lender_name(l, "Lender".into());
        let copies = SharedCopies::for_tests(owners);
        let state = P2PState {
            active: true,
            connecting: false,
            error: 0,
            using_relay: false,
            bytes_queued: 0,
            packets_queued: 0,
            remote: None,
        };
        let views: Vec<(SteamId, super::PeerView)> = [a, b, c, d, e]
            .into_iter()
            .map(|p| (p, super::PeerView::new(state.clone(), 20)))
            .collect();
        let shown: Vec<(SteamId, &super::PeerView)> = views.iter().map(|(p, v)| (*p, v)).collect();
        let notes: Vec<(SteamId, Who, bool)> = copies
            .alerts(&shown)
            .into_iter()
            .map(|alert| match alert {
                Alert::SharedCopy {
                    who: w,
                    lender,
                    remembered,
                } => (w.steam_id, lender, remembered),
                other => panic!("unexpected alert {other:?}"),
            })
            .collect();
        assert_eq!(
            notes,
            [
                (a, who(l, Some("Lender")), false),
                (c, who(l, Some("Lender")), true),
                (e, who(m, None), false),
            ]
        );
    }

    /// The monitor's path: the setting recorded in the run, a validation
    /// taken after Steam's callbacks waits for its player's listing, then
    /// the answer is logged, an unknown owner after the give-up (with the
    /// optional hook's word), and result 6 adds nothing. With "Find shared
    /// copies" switched off by a reload nothing more is taken; switched off
    /// in the file, nothing is taken from the start.
    #[test]
    fn validations_are_logged_once_their_player_is_listed() {
        use crate::config::Settings;
        use crate::steam::Validation;
        use crate::store::Store;
        const S: i128 = 1_000_000_000;
        let (a, b, l) = (
            SteamId(76561198000000001),
            SteamId(76561198000000002),
            SteamId(0x0110_0001_0000_0006),
        );
        let dir = std::env::temp_dir().join(format!("ds3sm-shared-copies-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir.join("run.sqlite")).unwrap();
        let events = |store: &Store| -> Vec<(String, String)> {
            let conn = store.conn_for_tests();
            let mut q = conn
                .prepare("SELECT kind, detail FROM event ORDER BY rowid")
                .unwrap();
            q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .map(Result::unwrap)
                .filter(|(k, _): &(String, String)| {
                    ["lender", "owner_self", "ticket_result", "owner_unknown"].contains(&k.as_str())
                })
                .collect()
        };
        let meta = |store: &Store| -> String {
            store
                .conn_for_tests()
                .query_row(
                    "SELECT value FROM meta WHERE key = 'owner_reader'",
                    [],
                    |r| r.get(0),
                )
                .unwrap()
        };
        let mut copies = SharedCopies::start(&Settings::default(), &store).unwrap();
        assert_eq!(meta(&store), "on");
        let v = |p: SteamId, result, o: SteamId| Validation {
            player: p.0,
            result,
            owner: o.0,
        };
        let live = |ids: &[SteamId]| ids.iter().copied().collect();
        let note = |p: SteamId| (p == b).then_some("extra");
        copies.validations(&[v(a, 0, l)], &store, 0).unwrap();
        assert!(events(&store).is_empty());
        copies.poll(&live(&[a, b]), note, &store, 15 * S).unwrap();
        copies.validations(&[v(a, 6, a)], &store, 16 * S).unwrap();
        copies.poll(&live(&[a, b]), note, &store, 60 * S).unwrap();
        assert_eq!(
            events(&store),
            [
                ("lender".to_string(), format!("{} {} steam", a.0, l.0)),
                ("owner_unknown".to_string(), format!("{} extra", b.0)),
            ]
        );
        assert!(copies.set_on(false));
        assert!(!copies.set_on(false));
        copies.validations(&[v(b, 0, b)], &store, 61 * S).unwrap();
        copies.poll(&live(&[a, b]), note, &store, 62 * S).unwrap();
        assert_eq!(events(&store).len(), 2);
        drop(store);

        // Off in the settings file: recorded, and nothing is taken.
        let store = Store::open(&dir.join("off.sqlite")).unwrap();
        let off = Settings {
            owner_reader: false,
            ..Settings::default()
        };
        let mut copies = SharedCopies::start(&off, &store).unwrap();
        assert_eq!(meta(&store), "off");
        assert!(!copies.owners.on());
        copies.validations(&[v(a, 0, l)], &store, 0).unwrap();
        copies.poll(&live(&[a]), |_| None, &store, S).unwrap();
        assert!(events(&store).is_empty());
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
