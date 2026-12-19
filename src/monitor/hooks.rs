//! The monitor's build-tier hooks: the parts of `monitor.rs` that only some
//! builds have, each behind one type with a do-nothing fallback here, so the
//! main loop keeps a single call site. The real implementations live in
//! their own files:
//!
//! - [`GameHook`] and [`GamePeer`] (`game` feature): `hooks_game.rs`, the
//!   game reader (`gameview.rs`) inside the monitor. Without the feature the
//!   monitor never attaches to the game.
//! - [`ActionsHook`] (`actions` feature): `hooks_actions.rs`, the game
//!   writes and calls of the monitor (automatic block-list refresh, in-game
//!   leave). Without the feature the monitor never writes to or calls into
//!   the game.

#[cfg(feature = "actions")]
pub use super::hooks_actions::ActionsHook;
#[cfg(feature = "game")]
pub use super::hooks_game::{GameHook, GamePeer};

/// Per-player state of the optional extension point: none.
#[cfg(not(feature = "game"))]
#[derive(Default)]
pub struct GamePeer {}

/// Optional extension point for per-player data and alerts: nothing is
/// behind it here, and every method does nothing.
#[cfg(not(feature = "game"))]
pub struct GameHook;

#[cfg(not(feature = "game"))]
impl GameHook {
    pub fn start(
        _args: &crate::MonitorArgs,
        _settings: &crate::config::Settings,
        _store: &crate::store::Store,
    ) -> anyhow::Result<Self> {
        Ok(Self)
    }
    /// Whether the extension point is in use: never here.
    pub fn reader_on(&self) -> bool {
        false
    }
    pub fn extend_watch(&self, _extra: &mut Vec<crate::model::SteamId>) {}
    pub fn poll(
        &mut self,
        _live: &std::collections::HashSet<crate::model::SteamId>,
        _is_blocked: impl Fn(crate::model::SteamId) -> bool,
        _store: &crate::store::Store,
        _t: i128,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    pub fn finish(&mut self, _store: &crate::store::Store, _t: i128) -> anyhow::Result<()> {
        Ok(())
    }
    pub fn annotate(&self, _snap: &mut crate::view::Snapshot) {}
    pub fn alerts(&self) -> Vec<crate::view::Alert> {
        Vec::new()
    }
    pub fn peer_alerts(
        &self,
        _shown: &[(crate::model::SteamId, &super::PeerView)],
        _t_now: i128,
    ) -> Vec<crate::view::Alert> {
        Vec::new()
    }
    /// Optional extra evidence for "probably blocked you": none here.
    pub fn held_game_slot(&self, _id: crate::model::SteamId) -> Option<bool> {
        None
    }
    /// An optional extra list of blocked accounts, for temporary blocks:
    /// none here (the time rule in `tempblock.rs` decides).
    pub fn game_blocked(&self) -> Option<&std::collections::HashSet<crate::model::SteamId>> {
        None
    }
    /// A word for a missed owner's event (`owner_unknown`,
    /// `monitor/shared_copies.rs`): none here.
    pub fn owner_miss_note(&self, _id: crate::model::SteamId) -> Option<&'static str> {
        None
    }
}

/// Optional extension point for the session: nothing is behind it here,
/// every method does nothing, and a leave is always the firewall's
/// (`leave.rs`).
#[cfg(not(feature = "actions"))]
pub struct ActionsHook;

#[cfg(not(feature = "actions"))]
impl ActionsHook {
    pub fn start(_store: &crate::store::Store, _reader_on: bool) -> anyhow::Result<Self> {
        Ok(Self)
    }
    pub fn poll(
        &mut self,
        _steam_blocked: &std::collections::HashSet<crate::model::SteamId>,
        _game: &GameHook,
        _hold: bool,
        _store: &crate::store::Store,
        _t: i128,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    /// Whether this extension point started a leave: never here.
    pub fn try_leave(
        &mut self,
        _game: &GameHook,
        _can_cut: bool,
        _store: &crate::store::Store,
        _t: i128,
        _tm: i128,
    ) -> anyhow::Result<bool> {
        Ok(false)
    }
    /// Appended to `leave_start`: nothing here.
    pub fn leave_tag(&self, _own: bool) -> &'static str {
        ""
    }
    pub fn poll_leave(
        &mut self,
        _any_session: bool,
        _tm: i128,
        _t: i128,
    ) -> Option<crate::leave::LeaveStep> {
        None
    }
    pub fn leaving(&self) -> Option<&crate::leave::Leave> {
        None
    }
    pub fn leave_status(&self, _l: &crate::view::LeaveView, _t: i128) -> Option<String> {
        None
    }
    pub fn annotate(
        &mut self,
        _game: &GameHook,
        _snap: &mut crate::view::Snapshot,
        _t: i128,
        _front: bool,
    ) {
    }
}

/// More actions-hook calls: do nothing.
#[cfg(not(feature = "actions"))]
impl ActionsHook {
    pub fn reload(&mut self, _store: &crate::store::Store, _t: i128) -> anyhow::Result<()> {
        Ok(())
    }
}

/// More game-reader calls: do nothing.
#[cfg(not(feature = "game"))]
impl GameHook {
    pub fn detach(&mut self, _store: &crate::store::Store, _t: i128) -> anyhow::Result<()> {
        Ok(())
    }
    pub fn invisible_step(
        &self,
        _current: &[crate::model::SteamId],
        _peers: &mut std::collections::HashMap<crate::model::SteamId, super::PeerView>,
        _traffic: &std::collections::HashMap<std::net::SocketAddrV4, super::Traffic>,
        _side: &super::SteamSide,
        _store: &crate::store::Store,
        _t: i128,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    pub fn char_name(&self, _id: crate::model::SteamId) -> Option<&str> {
        None
    }
    pub fn refresh_entries(
        &mut self,
        _live: &std::collections::HashSet<crate::model::SteamId>,
        _t: i128,
        _persona: impl FnMut(crate::model::SteamId) -> Option<String>,
    ) {
    }
    pub fn id_altered(&self, _id: crate::model::SteamId) -> Option<&'static str> {
        None
    }
    pub fn id_reported(&self, _id: crate::model::SteamId) -> Option<crate::model::SteamId> {
        None
    }
    pub fn invalid_stats(&self, _id: crate::model::SteamId) -> Option<String> {
        None
    }
}
