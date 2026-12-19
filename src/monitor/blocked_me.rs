//! "Probably blocked you" inside the monitor: feeds `blockedme::Tracker`
//! from the sessions the monitor sees, logs every change, blocks a marked
//! player back for the rest of the run (`block_back` in `ds3sm.toml`) and,
//! only with `blocked_me_keep`, keeps marks in the player history.
//!
//! # When a session starts and ends
//!
//! For the tracker a session starts at the first poll where Steam calls it
//! active (`active` and not `connecting`), not while it is still
//! connecting. `Rules::short_ns` (5 s) is measured from that moment: the
//! host's game closes a blocked player's session 2–3 s after it forms
//! (E7), while connecting alone can last longer than 5 s on a healthy
//! join, or never end in an active session at all (15 s in a live test). The session
//! ends at the first poll where it is no longer active: the player left, or
//! Steam fell back to connecting. Every started session is ended, also when
//! the monitor stops.
//!
//! # Outcome
//!
//! - `CutByUs` when the player was blocked (any reason, block-back
//!   included) or was being cut by a leave when the session ended: that
//!   says nothing about the other side.
//! - Otherwise `Seen`, with two facts kept per session on `PeerView` (from
//!   the first poll of a session to its end, so a session that blinks back
//!   to connecting keeps them):
//!   - `saw_game_traffic`: inbound packets from the player at game rate
//!     (`relay::GAME_IN_PPS`) held for more than [`GAME_TRAFFIC_NS`] (2 s),
//!     from the rates the monitor already keeps (`monitor::
//!     game_traffic_step`). The rate window is 5 s wide and ends 1.5 s back,
//!     so game traffic shows about 4–6 s after it starts: a session shorter
//!     than `short_ns` is judged by its length and the slot check.
//!   - `held_game_slot`: the optional hook saw the player in the game at
//!     any point of the session (`GameHook::held_game_slot`); `None` when it
//!     has nothing to say.
//! - When the monitor stops, a session that would count as a failed attempt
//!   ends as `CutByUs` instead: the monitor stopping ended it, not the other
//!   side. A longer session still counts as a success.
//!
//! # Block-back and keeping marks
//!
//! On `Change::Marked` with `block_back` on, the player goes into a set the
//! monitor consults in `update_blocks` after every real block reason, so
//! enforcement proceeds through the normal path. With `block_back` off the
//! mark is display only. A restored (kept) mark is blocked back the same
//! way. `Command::ClearBlockedMe` empties the tracker and the set; the
//! enforcer then releases on its normal path.

use super::{PeerView, who};
use crate::blockedme::{Change, Mark, Outcome, Rules, Tracker};
use crate::history::History;
use crate::model::SteamId;
use crate::store::Store;
use crate::view::Alert;
#[cfg(feature = "gui")]
use crate::view::Who;
use anyhow::Result;
use std::collections::HashMap;

/// Game-rate inbound traffic must hold this long to count for a session.
pub const GAME_TRAFFIC_NS: i128 = 2_000_000_000;
/// A marked player's alert stays this long after their last session.
pub const RECENT_NS: i128 = 60_000_000_000;

pub struct BlockedMe {
    tracker: Tracker,
    rules: Rules,
    /// Players blocked back this run, with their failed-attempt count.
    back: HashMap<SteamId, u32>,
    block_back: bool,
    keep: bool,
}

impl BlockedMe {
    pub fn new(block_back: bool, keep: bool) -> Self {
        let rules = Rules::default();
        BlockedMe {
            tracker: Tracker::new(rules),
            rules,
            back: HashMap::new(),
            block_back,
            keep,
        }
    }

    /// Load the kept marks (`blocked_me_keep` and the player history on).
    /// Returns how many.
    pub fn restore(&mut self, hist: Option<&History>) -> Result<usize> {
        let Some(h) = hist.filter(|_| self.keep) else {
            return Ok(0);
        };
        let marks = h.blocked_me_marks()?;
        for (id, m) in &marks {
            self.tracker.restore(*id, *m);
            if self.block_back {
                self.back.insert(*id, m.attempts);
            }
        }
        Ok(marks.len())
    }

    /// Follow the settings file changed mid-run (`Command::ReloadSettings`).
    /// Block-back switched on blocks back every player marked now; switched
    /// off, it lets them all go (the enforcer releases on its normal path).
    /// Keeping switched on saves the marks of this run; switched off, the
    /// kept marks are deleted (off means nothing is stored). Returns whether
    /// anything changed.
    pub fn set_options(
        &mut self,
        block_back: bool,
        keep: bool,
        hist: Option<&History>,
    ) -> Result<bool> {
        let changed = (block_back, keep) != (self.block_back, self.keep);
        if block_back != self.block_back {
            self.block_back = block_back;
            self.back = if block_back {
                self.tracker
                    .marks()
                    .map(|(id, m)| (id, m.attempts))
                    .collect()
            } else {
                HashMap::new()
            };
        }
        if keep != self.keep {
            self.keep = keep;
            if let Some(h) = hist {
                if keep {
                    for (id, m) in self.tracker.marks() {
                        h.save_blocked_me(id, &m)?;
                    }
                } else {
                    h.clear_blocked_me()?;
                }
            }
        }
        Ok(changed)
    }

    /// The players blocked back, for `update_blocks` and the watch list.
    pub fn back(&self) -> &HashMap<SteamId, u32> {
        &self.back
    }

    /// One poll of a live player's session: start it when Steam first calls
    /// it active, end it when it no longer is. `cut`: the player is blocked
    /// or being cut by a leave.
    #[allow(clippy::too_many_arguments)]
    pub fn observe(
        &mut self,
        id: SteamId,
        v: &mut PeerView,
        active: bool,
        cut: bool,
        hist: Option<&History>,
        store: &Store,
        t: i128,
    ) -> Result<()> {
        match (v.bm_start, active) {
            (None, true) => {
                self.tracker.session_started(id, t);
                v.bm_start = Some(t);
            }
            (Some(_), false) => self.end(id, v, cut, false, hist, store, t)?,
            _ => {}
        }
        Ok(())
    }

    /// End the player's session, if one is open, and act on what changed.
    #[allow(clippy::too_many_arguments)]
    pub fn end(
        &mut self,
        id: SteamId,
        v: &mut PeerView,
        cut: bool,
        shutdown: bool,
        hist: Option<&History>,
        store: &Store,
        t: i128,
    ) -> Result<()> {
        let Some(start) = v.bm_start.take() else {
            return Ok(());
        };
        v.bm_last_end = Some(t);
        let would_fail =
            t - start <= self.rules.short_ns && !v.saw_game_traffic && v.slot_held != Some(true);
        let outcome = if cut || (shutdown && would_fail) {
            Outcome::CutByUs
        } else {
            Outcome::Seen {
                saw_game_traffic: v.saw_game_traffic,
                held_game_slot: v.slot_held,
            }
        };
        let Some(change) = self.tracker.session_ended(id, t, outcome) else {
            return Ok(());
        };
        store.event(t, change.kind(), &change.log_detail(id))?;
        match change {
            Change::Marked { attempts, .. } => {
                if self.block_back {
                    self.back.insert(id, attempts);
                }
                self.save(id, hist)?;
            }
            Change::Attempt { count } if self.tracker.marked(id) => {
                if let Some(a) = self.back.get_mut(&id) {
                    *a = count;
                }
                self.save(id, hist)?;
            }
            Change::Attempt { .. } => {}
            Change::Cleared => {
                self.back.remove(&id);
                if let Some(h) = hist.filter(|_| self.keep) {
                    h.delete_blocked_me(id)?;
                }
            }
        }
        Ok(())
    }

    /// Keep `id`'s mark in the history (`blocked_me_keep` only).
    fn save(&self, id: SteamId, hist: Option<&History>) -> Result<()> {
        if let Some(h) = hist.filter(|_| self.keep)
            && let Some((_, m)) = self.tracker.marks().find(|(i, _)| *i == id)
        {
            h.save_blocked_me(id, &m)?;
        }
        Ok(())
    }

    /// Forget every mark and every block-back (`Command::ClearBlockedMe`);
    /// kept marks are deleted. Returns how many marks there were.
    pub fn clear_all(&mut self, hist: Option<&History>) -> Result<usize> {
        let n = self.tracker.marks().count();
        self.tracker.clear_all();
        self.back.clear();
        if let Some(h) = hist.filter(|_| self.keep) {
            h.clear_blocked_me()?;
        }
        Ok(n)
    }

    /// One alert per marked player with a live session or one that ended
    /// within [`RECENT_NS`], by Steam ID.
    pub fn alerts(
        &self,
        peers: &HashMap<SteamId, PeerView>,
        current: &[SteamId],
        t: i128,
    ) -> Vec<Alert> {
        let mut marks: Vec<(SteamId, Mark)> = self.tracker.marks().collect();
        marks.sort_by_key(|(id, _)| *id);
        marks
            .into_iter()
            .filter_map(|(id, m)| {
                let v = peers.get(&id)?;
                let recent = v.bm_last_end.is_some_and(|e| t - e <= RECENT_NS);
                (current.contains(&id) || recent).then(|| Alert::ProbablyBlockedYou {
                    who: who(id, v),
                    attempts: m.attempts,
                    blocked_back: self.back.contains_key(&id),
                })
            })
            .collect()
    }
    /// This run's marks when the history does not keep them
    /// (`blocked_me_keep` off; empty otherwise, as the history lists the
    /// kept ones), by Steam ID: for the window's block page (`gui`
    /// feature).
    #[cfg(feature = "gui")]
    pub fn run_marks(&self, peers: &HashMap<SteamId, PeerView>) -> Vec<(Who, Mark)> {
        if self.keep {
            return Vec::new();
        }
        let mut marks: Vec<(Who, Mark)> = self
            .tracker
            .marks()
            .map(|(id, m)| {
                let named = peers.get(&id).map_or(
                    Who {
                        steam_id: id,
                        name: None,
                    },
                    |v| who(id, v),
                );
                (named, m)
            })
            .collect();
        marks.sort_by_key(|(w, _)| w.steam_id);
        marks
    }

    /// The status line while any player is marked.
    pub fn status_line(&self) -> Option<String> {
        let n = self.tracker.marks().count();
        (n > 0).then(|| {
            let then = if self.block_back {
                "blocked back until the run ends"
            } else {
                "display only (block_back is off)"
            };
            format!("probably blocked you: {n} player(s) this run; {then}")
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::P2PState;

    const S: i128 = 1_000_000_000;
    const A: SteamId = SteamId(76561190000000001);

    fn view() -> PeerView {
        let st = P2PState {
            active: true,
            connecting: false,
            error: 0,
            using_relay: false,
            bytes_queued: 0,
            packets_queued: 0,
            remote: None,
        };
        PeerView::new(st, 20)
    }

    struct Rig {
        dir: std::path::PathBuf,
        store: Store,
        hist: History,
    }

    impl Rig {
        fn new(tag: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("ds3sm-blockedme-{tag}-{}", std::process::id()));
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

    /// One session of `len` s from `at` s: active for its whole length.
    fn session(b: &mut BlockedMe, v: &mut PeerView, r: &Rig, at: i128, len: i128, cut: bool) {
        b.observe(A, v, true, cut, Some(&r.hist), &r.store, at * S)
            .unwrap();
        b.observe(A, v, false, cut, Some(&r.hist), &r.store, (at + len) * S)
            .unwrap();
    }

    #[test]
    fn two_short_quiet_sessions_mark_and_block_back() {
        let r = Rig::new("mark");
        let mut b = BlockedMe::new(true, false);
        let mut v = view();
        session(&mut b, &mut v, &r, 0, 3, false);
        assert!(b.back().is_empty());
        session(&mut b, &mut v, &r, 30, 2, false);
        assert_eq!(b.back().get(&A), Some(&2));
        // A blocked-back player's next session is cut by this account:
        // neither counted nor cleared.
        session(&mut b, &mut v, &r, 60, 1, true);
        assert_eq!(
            r.events(),
            vec![
                "blocked_me_attempt id 76561190000000001 attempts 1",
                "blocked_me_marked id 76561190000000001 attempts 2 marked",
            ]
        );
        // Shown while live or within a minute of the last session.
        let peers = HashMap::from([(A, view())]);
        assert!(b.alerts(&peers, &[], 0).is_empty(), "never ended here");
        let peers = HashMap::from([(A, v)]);
        let a = b.alerts(&peers, &[], 61 * S + RECENT_NS);
        assert!(matches!(
            a.as_slice(),
            [Alert::ProbablyBlockedYou {
                attempts: 2,
                blocked_back: true,
                ..
            }]
        ));
        assert!(b.alerts(&peers, &[], 62 * S + RECENT_NS).is_empty());
        assert!(b.alerts(&peers, &[A], 62 * S + RECENT_NS).len() == 1);
        assert_eq!(
            b.status_line().unwrap(),
            "probably blocked you: 1 player(s) this run; blocked back until the run ends"
        );
        // Nothing is kept without blocked_me_keep.
        assert!(r.hist.blocked_me_marks().unwrap().is_empty());
    }
    /// The window's block page lists this run's marks while the history
    /// keeps none, also after the player has gone; kept, the history
    /// lists them instead.
    #[cfg(feature = "gui")]
    #[test]
    fn the_run_marks_go_to_the_window_only_when_not_kept() {
        let r = Rig::new("run-marks");
        let mut b = BlockedMe::new(false, false);
        let mut v = view();
        session(&mut b, &mut v, &r, 0, 3, false);
        assert!(b.run_marks(&HashMap::new()).is_empty(), "not marked yet");
        session(&mut b, &mut v, &r, 30, 2, false);
        let marks = b.run_marks(&HashMap::new());
        assert_eq!(marks.len(), 1);
        assert_eq!((marks[0].0.steam_id, marks[0].1.attempts), (A, 2));
        assert_eq!(marks[0].0.name, None);
        b.set_options(false, true, Some(&r.hist)).unwrap();
        assert!(b.run_marks(&HashMap::new()).is_empty());
        b.set_options(false, false, Some(&r.hist)).unwrap();
        b.clear_all(Some(&r.hist)).unwrap();
        assert!(b.run_marks(&HashMap::new()).is_empty());
    }

    /// The settings changed mid-run: block-back takes the players marked
    /// now or lets them go; keeping saves this run's marks or deletes the
    /// kept ones.
    #[test]
    fn options_changed_mid_run_take_the_marks_along() {
        let r = Rig::new("options");
        let mut b = BlockedMe::new(false, false);
        let mut v = view();
        session(&mut b, &mut v, &r, 0, 3, false);
        session(&mut b, &mut v, &r, 30, 2, false);
        // Marked, shown only.
        assert!(b.back().is_empty());
        assert!(r.hist.blocked_me_marks().unwrap().is_empty());
        assert!(!b.set_options(false, false, Some(&r.hist)).unwrap());
        assert!(b.set_options(true, true, Some(&r.hist)).unwrap());
        assert_eq!(b.back().get(&A), Some(&2));
        assert_eq!(r.hist.blocked_me_marks().unwrap().len(), 1);
        assert!(b.set_options(false, false, Some(&r.hist)).unwrap());
        assert!(b.back().is_empty());
        assert!(r.hist.blocked_me_marks().unwrap().is_empty());
        // The mark itself stays for this run.
        assert!(b.status_line().is_some());
        // Without the player history only the run's own state changes.
        assert!(b.set_options(true, true, None).unwrap());
        assert_eq!(b.back().len(), 1);
    }

    #[test]
    fn traffic_or_a_slot_or_length_is_a_success() {
        let r = Rig::new("success");
        let mut b = BlockedMe::new(true, false);
        let mut v = view();
        session(&mut b, &mut v, &r, 0, 3, false);
        v.saw_game_traffic = true;
        session(&mut b, &mut v, &r, 10, 3, false);
        v.saw_game_traffic = false;
        v.slot_held = Some(true);
        session(&mut b, &mut v, &r, 20, 3, false);
        v.slot_held = Some(false);
        session(&mut b, &mut v, &r, 30, 6, false);
        assert!(b.back().is_empty());
        assert!(b.status_line().is_none());
        assert_eq!(
            r.events(),
            vec![
                "blocked_me_attempt id 76561190000000001 attempts 1",
                "blocked_me_cleared id 76561190000000001 cleared",
            ]
        );
    }

    #[test]
    fn block_back_off_is_display_only() {
        let r = Rig::new("display");
        let mut b = BlockedMe::new(false, false);
        let mut v = view();
        session(&mut b, &mut v, &r, 0, 2, false);
        session(&mut b, &mut v, &r, 10, 2, false);
        assert!(b.back().is_empty());
        assert!(
            b.status_line()
                .unwrap()
                .ends_with("display only (block_back is off)")
        );
    }

    /// At shutdown a short quiet session is not an attempt; a long one
    /// still clears.
    #[test]
    fn shutdown_never_adds_an_attempt() {
        let r = Rig::new("shutdown");
        let mut b = BlockedMe::new(true, false);
        let mut v = view();
        session(&mut b, &mut v, &r, 0, 2, false);
        b.observe(A, &mut v, true, false, Some(&r.hist), &r.store, 10 * S)
            .unwrap();
        b.end(A, &mut v, false, true, Some(&r.hist), &r.store, 11 * S)
            .unwrap();
        assert_eq!(r.events().len(), 1, "only the first attempt");
        b.observe(A, &mut v, true, false, Some(&r.hist), &r.store, 20 * S)
            .unwrap();
        b.end(A, &mut v, false, true, Some(&r.hist), &r.store, 40 * S)
            .unwrap();
        assert_eq!(
            r.events().last().unwrap(),
            "blocked_me_cleared id 76561190000000001 cleared"
        );
        // Ending twice does nothing.
        b.end(A, &mut v, false, true, Some(&r.hist), &r.store, 41 * S)
            .unwrap();
        assert_eq!(r.events().len(), 2);
    }

    /// With blocked_me_keep: marks are saved, restored (and blocked back)
    /// in the next run, and deleted when cleared.
    #[test]
    fn kept_marks_survive_the_run_until_cleared() {
        let r = Rig::new("keep");
        let mut b = BlockedMe::new(true, true);
        let mut v = view();
        session(&mut b, &mut v, &r, 0, 2, false);
        session(&mut b, &mut v, &r, 10, 2, false);
        let kept = r.hist.blocked_me_marks().unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].1.attempts, 2);

        let mut next = BlockedMe::new(true, true);
        assert_eq!(next.restore(Some(&r.hist)).unwrap(), 1);
        assert_eq!(next.back().get(&A), Some(&2));
        assert_eq!(next.clear_all(Some(&r.hist)).unwrap(), 1);
        assert!(next.back().is_empty());
        assert!(r.hist.blocked_me_marks().unwrap().is_empty());
        // Keeping off: nothing is restored even when rows exist.
        r.hist.save_blocked_me(A, &kept[0].1).unwrap();
        let mut off = BlockedMe::new(true, false);
        assert_eq!(off.restore(Some(&r.hist)).unwrap(), 0);
    }
}
