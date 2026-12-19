//! What the overlay shows, as plain data: the one thing its parts pass to
//! each other. `model.rs` makes a [`Block`] from a snapshot, `paint.rs`
//! lays one out, and two equal blocks draw the same picture, so the
//! overlay is redrawn only when the block changes.

use super::super::rows::{PingTone, Side};

/// Everything on the overlay at one moment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Block {
    /// One per player, in the order drawn.
    pub rows: Vec<Row>,
    /// The alert lines at the foot, oldest first.
    pub alerts: Vec<AlertLine>,
    /// The line shown while alone (the setting is on and there are no
    /// rows): the session's state and the own connection.
    pub status: Option<String>,
}

impl Block {
    /// Nothing to show: the overlay has no window at all.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.alerts.is_empty() && self.status.is_none()
    }
}

/// One player's line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    /// Tells the rows apart (the Session page's row key).
    pub key: u64,
    /// The side, when the game tells it.
    pub side: Option<Side>,
    /// The character's name, when the game gives one.
    pub character: Option<String>,
    /// The Steam name (the ID until Steam gives one). Empty for a player
    /// the game has without a Steam session.
    pub steam: String,
    /// The soul level, when the game gives it.
    pub level: Option<u32>,
    /// The ping figure as shown, ms (held still between real moves).
    pub ping: Option<u32>,
    pub ping_tone: PingTone,
    /// The marks after the name, in the order drawn.
    pub marks: Vec<Mark>,
    /// Still connecting: a muted line that says so.
    pub connecting: bool,
}

/// A small mark after a player's name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    /// Something is wrong with the player (invalid stats, an ID that does
    /// not match): the alert triangle.
    Alert,
    /// On a block list, or has probably blocked the user: the block sign.
    Blocked,
    /// The connection is unstable: the wave.
    Unstable,
}

/// One alert line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlertLine {
    /// Drawn in the bad colour instead of the warm one.
    pub bad: bool,
    pub text: String,
}
