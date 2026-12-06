//! Optional parts of the monitor's main loop, each behind one type whose
//! methods do nothing here, so the main loop keeps a single call site.

/// Per-player state of the optional hook: none.
#[derive(Default)]
pub struct GamePeer {}

/// Optional per-player columns, rows and alerts: every method does nothing.
pub struct GameHook;

impl GameHook {
    pub fn start(_args: &crate::MonitorArgs, _store: &crate::store::Store) -> anyhow::Result<Self> {
        Ok(Self)
    }
    pub fn extend_watch(&self, _extra: &mut Vec<crate::model::SteamId>) {}
    pub fn poll(
        &mut self,
        _current: &[crate::model::SteamId],
        _is_blocked: impl Fn(crate::model::SteamId) -> bool,
        _store: &crate::store::Store,
        _t: i128,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    pub fn finish(&mut self, _store: &crate::store::Store, _t: i128) -> anyhow::Result<()> {
        Ok(())
    }
    pub fn legend(&self) -> &'static str {
        ""
    }
    pub fn char_head(&self) -> String {
        String::new()
    }
    pub fn char_cell(&self, _id: crate::model::SteamId) -> String {
        String::new()
    }
    pub fn extra_rows(&self, _out: &mut String) -> bool {
        false
    }
    pub fn alerts(&self, _out: &mut String) {}
    pub fn peer_alerts(
        &self,
        _shown: &[(crate::model::SteamId, &super::PeerView)],
        _out: &mut String,
        _t_now: i128,
    ) {
    }
}
