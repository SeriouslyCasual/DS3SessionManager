//! Temporary Steam blocks inside the monitor: feeds `tempblock::Tracker`,
//! logs every change, keeps the blocks in the player history, counts them
//! in the status line and reminds the user of those still on Steam when the
//! run stops.
//!
//! # Inputs
//!
//! - Steam's block list: the value the monitor already reads for its watch
//!   list (`Steam::blocked_list`, every 5 s while any block here is
//!   tracked, 30 s otherwise: `monitor::blocked_refresh_every`), never a
//!   call of its own. A new or removed Steam block is therefore noticed up
//!   to 5 s late; the time rule then counts from the later moment, which
//!   only makes it more cautious.
//! - The game's own block list: through the optional hook
//!   (`GameHook::game_blocked`); `None` when unknown, and the time rule in
//!   `tempblock.rs` decides.
//!
//! [`TempBlocks::step`] runs at most once a second ([`STEP_NS`]).
//!
//! # The player history
//!
//! The history is the shared record: `ds3sm-cli block temp`, `review` and
//! `keep` change it from another process. [`TempBlocks::sync`] reloads the
//! blocks whenever the history reloaded its caches (`History::generation`:
//! at start, and within 2 s of another process's change); every change made
//! here is written at once. Without the history (`--no-history`) the blocks
//! live for the run only.

use super::PeerView;
use crate::history::History;
use crate::model::SteamId;
use crate::store::Store;
use crate::tempblock::{EMPTY_CONFIRM_NS, Stage, Tracker};
use crate::view::{TempBlockView, Who};
use anyhow::Result;
use std::collections::{HashMap, HashSet};

/// The tracker is stepped at most this often.
pub const STEP_NS: i128 = 1_000_000_000;

/// Whether a step is due at `t` after the last one at `last`: once per
/// [`STEP_NS`], and also when the wall clock was set back, so the blocks
/// keep advancing.
fn step_due(last: Option<i128>, t: i128) -> bool {
    last.is_none_or(|l| t - l >= STEP_NS || t < l)
}

#[derive(Default)]
pub struct TempBlocks {
    tracker: Tracker,
    /// `History::generation` at the last load (`None`: never loaded).
    loaded: Option<u64>,
    last_step: Option<i128>,
    /// Since when Steam's block list has read empty while blocks were on
    /// it ([`EMPTY_CONFIRM_NS`]).
    empty_since: Option<i128>,
    /// Names known for the accounts tracked (Steam's, else the history's).
    names: HashMap<SteamId, String>,
}

impl TempBlocks {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reload the blocks from the history if it changed since the last load.
    /// Returns how many were loaded, when it reloaded.
    pub fn sync(&mut self, hist: Option<&History>) -> Result<Option<usize>> {
        let Some(h) = hist else { return Ok(None) };
        if self.loaded == Some(h.generation()) {
            return Ok(None);
        }
        self.loaded = Some(h.generation());
        self.tracker = h.temp_tracker()?;
        for (id, _) in self.tracker.iter() {
            if !self.names.contains_key(&id)
                && let Some(n) = h.values(id, crate::history::STEAM_NAME)?.into_iter().next()
            {
                self.names.insert(id, n);
            }
        }
        Ok(Some(self.tracker.iter().count()))
    }

    /// Ask Steam for the names still missing (`persona`: Steam's cached
    /// name, `None` until it has it).
    pub fn learn_names(&mut self, mut persona: impl FnMut(SteamId) -> Option<String>) {
        let missing: Vec<SteamId> = self
            .tracker
            .iter()
            .map(|(id, _)| id)
            .filter(|id| !self.names.contains_key(id))
            .collect();
        for id in missing {
            if let Some(n) = persona(id) {
                self.names.insert(id, n);
            }
        }
    }

    /// `Command::TempBlock`: as `ds3sm-cli block temp`. Opens the player's
    /// Steam profile unless Steam's block list already has them. Returns
    /// false (nothing recorded) when the profile could not be opened.
    pub fn request(
        &mut self,
        id: SteamId,
        steam_blocked: &HashSet<SteamId>,
        hist: Option<&History>,
        store: &Store,
        t: i128,
    ) -> Result<bool> {
        let on_steam = steam_blocked.contains(&id);
        let fresh = self
            .tracker
            .get(id)
            .is_none_or(|e| e.state.stage() == Stage::Requested);
        if !on_steam && fresh && crate::win::open_steam_profile(id.0).is_err() {
            return Ok(false);
        }
        if let Some(c) = self.tracker.request(id, t, on_steam, "") {
            store.event(t, c.kind(), &c.log_detail(id))?;
            if let (Some(h), Some(e)) = (hist, self.tracker.get(id)) {
                h.save_temp_block(id, &e.state, &e.reason)?;
            }
        }
        Ok(true)
    }

    /// Advance the blocks (at most once per [`STEP_NS`]): log each change
    /// and write it to the history.
    pub fn step(
        &mut self,
        steam_blocked: &HashSet<SteamId>,
        game_blocked: Option<&HashSet<SteamId>>,
        hist: Option<&History>,
        store: &Store,
        t: i128,
    ) -> Result<()> {
        if !step_due(self.last_step, t) {
            return Ok(());
        }
        self.last_step = Some(t);
        // An empty Steam list with blocks on it is believed only once it
        // has stayed empty: Steam starting or offline reads the same, and
        // would end every block and lose its reminder.
        if steam_blocked.is_empty() && self.tracker.on_steam() > 0 {
            // A clock set back starts the wait again from now.
            let since = *self
                .empty_since
                .insert(self.empty_since.filter(|s| *s <= t).unwrap_or(t));
            if t - since < EMPTY_CONFIRM_NS {
                return Ok(());
            }
        } else {
            self.empty_since = None;
        }
        let changes = self.tracker.step(t, steam_blocked, game_blocked);
        for (id, c) in &changes {
            store.event(t, c.kind(), &c.log_detail(*id))?;
            if c.removes() {
                self.names.remove(id);
            }
        }
        if let Some(h) = hist {
            // A block whose record went meanwhile (`ds3sm-cli block keep` from
            // another process) is dropped here, not written back.
            for id in h.save_temp_changes(&mut self.tracker, &changes)? {
                self.names.remove(&id);
            }
        }
        Ok(())
    }

    fn who(&self, id: SteamId, peers: &HashMap<SteamId, PeerView>) -> Who {
        Who {
            steam_id: id,
            name: peers
                .get(&id)
                .and_then(|v| v.persona.clone())
                .or_else(|| self.names.get(&id).cloned()),
        }
    }

    /// Every block, for the snapshot.
    pub fn views(&self, peers: &HashMap<SteamId, PeerView>) -> Vec<TempBlockView> {
        self.tracker
            .iter()
            .map(|(id, e)| TempBlockView {
                who: self.who(id, peers),
                state: e.state.stage(),
                since_ns: e.state.since_ns(),
            })
            .collect()
    }

    /// Whether any block is tracked: the user is about to block or unblock
    /// on Steam, so the monitor reads Steam's list more often
    /// (`monitor::blocked_refresh_every`).
    pub fn tracking(&self) -> bool {
        self.tracker.iter().next().is_some()
    }

    /// The status line while any block is tracked.
    pub fn status_line(&self) -> Option<String> {
        let count = |s: Stage| {
            self.tracker
                .iter()
                .filter(|(_, e)| e.state.stage() == s)
                .count()
        };
        let parts: Vec<String> = [
            (Stage::Requested, "waiting for your Steam block"),
            (Stage::OnSteam, "waiting for the game"),
            (Stage::Active, "active"),
        ]
        .into_iter()
        .map(|(s, what)| (count(s), what))
        .filter(|(n, _)| *n > 0)
        .map(|(n, what)| format!("{n} {what}"))
        .collect();
        (!parts.is_empty()).then(|| format!("temporary blocks: {}", parts.join(", ")))
    }

    /// The line printed when the monitor stops, while blocks are still on
    /// Steam.
    pub fn stop_line(&self) -> Option<String> {
        crate::tempblock::still_on_steam_line(self.tracker.on_steam())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tempblock::{GAME_PICKUP_NS, State};

    const S: i128 = 1_000_000_000;
    const A: SteamId = SteamId(76561190000000001);

    struct Rig {
        dir: std::path::PathBuf,
        store: Store,
        hist: History,
    }

    impl Rig {
        fn new(tag: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("ds3sm-tempblock-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            Rig {
                store: Store::open(&dir.join("run.sqlite")).unwrap(),
                hist: History::open(&dir.join("players.sqlite")).unwrap(),
                dir,
            }
        }

        fn events(&self) -> Vec<String> {
            let mut q = self
                .store
                .conn_for_tests()
                .prepare("SELECT kind || ' ' || detail FROM event ORDER BY rowid")
                .unwrap();
            q.query_map([], |r| r.get(0))
                .unwrap()
                .collect::<std::result::Result<_, _>>()
                .unwrap()
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn set(ids: &[SteamId]) -> HashSet<SteamId> {
        ids.iter().copied().collect()
    }

    #[test]
    fn a_step_is_due_once_a_second_and_after_the_clock_went_back() {
        assert!(step_due(None, 0));
        assert!(!step_due(Some(10 * STEP_NS), 10 * STEP_NS));
        assert!(!step_due(Some(10 * STEP_NS), 11 * STEP_NS - 1));
        assert!(step_due(Some(10 * STEP_NS), 11 * STEP_NS));
        // The clock set back: due at once, not only after it has passed
        // the last step again.
        assert!(step_due(Some(10 * STEP_NS), 3 * STEP_NS));
    }

    /// A block recorded by `ds3sm-cli block temp` (another handle) is picked
    /// up, followed through the timer path, logged, kept and finished.
    #[test]
    fn a_cli_request_is_followed_to_the_end() {
        let mut r = Rig::new("flow");
        let mut tb = TempBlocks::new();
        assert_eq!(tb.sync(Some(&r.hist)).unwrap(), Some(0));
        assert_eq!(tb.sync(Some(&r.hist)).unwrap(), None, "nothing changed");
        // The CLI's write, then the monitor's 2 s refresh.
        let cli = History::open(&r.dir.join("players.sqlite")).unwrap();
        cli.save_temp_block(A, &State::Requested { since: 0 }, "griefer")
            .unwrap();
        cli.record(A, crate::history::STEAM_NAME, "Patches", 0)
            .unwrap();
        drop(cli);
        assert!(r.hist.refresh().unwrap());
        assert_eq!(tb.sync(Some(&r.hist)).unwrap(), Some(1));
        assert!(
            tb.status_line()
                .unwrap()
                .contains("1 waiting for your Steam block")
        );
        let peers = HashMap::new();

        tb.step(&set(&[A]), None, Some(&r.hist), &r.store, 10 * S)
            .unwrap();
        // Stepped again within a second: nothing happens.
        tb.step(&set(&[]), None, Some(&r.hist), &r.store, 10 * S + 1)
            .unwrap();
        assert_eq!(
            tb.status_line().unwrap(),
            "temporary blocks: 1 waiting for the game"
        );
        assert_eq!(
            tb.stop_line().unwrap(),
            "1 temporary block(s) still on Steam: Steam blocks you marked as temporary. \
             Remove them on Steam when you no longer want them \
             (`ds3sm-cli block review --open` opens Steam's blocked list; \
             `ds3sm-cli block keep <who>` makes one permanent)"
        );
        let at = 10 * S + GAME_PICKUP_NS;
        tb.step(&set(&[A]), None, Some(&r.hist), &r.store, at)
            .unwrap();
        assert_eq!(
            r.hist.temp_blocks().unwrap(),
            vec![(A, State::Active { since: at }, "griefer".to_string())]
        );
        let views = tb.views(&peers);
        assert_eq!(views[0].state, Stage::Active);
        assert_eq!(views[0].who.name.as_deref(), Some("Patches"));
        assert_eq!(tb.status_line().unwrap(), "temporary blocks: 1 active");
        assert!(tb.stop_line().is_some());

        // Steam's list reads empty: believed only once it has stayed so.
        tb.step(&set(&[]), None, Some(&r.hist), &r.store, at + S)
            .unwrap();
        assert_eq!(r.hist.temp_blocks().unwrap().len(), 1);
        tb.step(
            &set(&[]),
            None,
            Some(&r.hist),
            &r.store,
            at + S + EMPTY_CONFIRM_NS,
        )
        .unwrap();
        assert!(r.hist.temp_blocks().unwrap().is_empty());
        assert!(tb.stop_line().is_none());
        assert!(tb.status_line().is_none());
        assert_eq!(
            r.events(),
            vec![
                "temp_block_on_steam 76561190000000001".to_string(),
                "temp_block_active 76561190000000001 timer".into(),
                "temp_block_done 76561190000000001".into(),
            ]
        );
    }

    /// The game's list, when known, decides; a block already on Steam
    /// needs no profile and starts there.
    #[test]
    fn game_list_and_already_on_steam() {
        let r = Rig::new("game");
        let mut tb = TempBlocks::new();
        assert!(
            tb.request(A, &set(&[A]), Some(&r.hist), &r.store, S)
                .unwrap()
        );
        assert_eq!(
            r.hist.temp_blocks().unwrap()[0].1,
            State::OnSteam { seen: S }
        );
        tb.step(&set(&[A]), Some(&set(&[])), Some(&r.hist), &r.store, 2 * S)
            .unwrap();
        tb.step(&set(&[A]), Some(&set(&[A])), Some(&r.hist), &r.store, 3 * S)
            .unwrap();
        assert_eq!(
            r.events(),
            vec![
                "temp_block_on_steam 76561190000000001".to_string(),
                "temp_block_active 76561190000000001 game".into(),
            ]
        );
    }

    /// Without the history the blocks live in memory only.
    #[test]
    fn without_history_nothing_is_kept() {
        let r = Rig::new("nohist");
        let mut tb = TempBlocks::new();
        assert_eq!(tb.sync(None).unwrap(), None);
        tb.request(A, &set(&[A]), None, &r.store, S).unwrap();
        assert_eq!(tb.views(&HashMap::new()).len(), 1);
        assert!(r.hist.temp_blocks().unwrap().is_empty());
    }
}
