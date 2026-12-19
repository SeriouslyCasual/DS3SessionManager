//! A block made while the player is connected waits for the session's end.
//!
//! # Why
//!
//! Enforcement cuts a blocked player's connection at once (`enforce.rs`).
//! Applied to a block made during a session, that would be a kick: block
//! the player, and the firewall removes them from the session. So a block
//! made after the player connected is recorded and shown, but no rule is
//! added until Steam's session with them has ended; from their next
//! connection on it is enforced as any other block.
//!
//! # Rule
//!
//! A block that existed before the player connected is enforced at once,
//! even when it is only recognised some seconds into the session (a blocked
//! address hash, a link found through a shared lender): that is the case
//! enforcement exists for. What decides is when the block was made, not
//! when it was recognised:
//!
//! - ds3sm's list, a blocked address hash, a blocked linked account: the
//!   time stored with the entry (`added_ns`) against the session's start;
//! - Steam's block, which carries no time: whether it was already there at
//!   the session's first block decision;
//! - a link the user made (`LinkSource::Confirmed`), which carries no time
//!   either: the same. A link found through a shared lender is evidence,
//!   not the user's act, and never makes a block wait on its own;
//! - block-back is the monitor's own and never waits.
//!
//! One reason older than the session is enough to enforce, and a player
//! enforced once in a session stays enforced for the rest of it (taking
//! the old reason away must not leave half the paths cut). The state lasts
//! for one session: at its end everything is forgotten, so the next
//! session starts with every block counting as made before it.
//!
//! A session already there when the monitor starts has no known start:
//! the player may have been blocked a minute ago, in this same session,
//! and stopping and starting the monitor must not turn that block into a
//! kick. Every block on such a player waits ([`BlockWait::begin_unknown`]),
//! block-back excepted.

/// What one block decision knows about one connected player (times in ns).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reasons {
    /// Steam's block is on.
    pub steam: bool,
    /// On ds3sm's list: when the entry was added.
    pub list_ns: Option<i128>,
    /// Linked to a blocked account: when that account was blocked, and
    /// whether the user made the link (false: found through a lender).
    pub link: Option<(i128, bool)>,
    /// Plays from a blocked address hash: when the earliest of them was
    /// blocked.
    pub address_ns: Option<i128>,
    /// Blocked back for this run.
    pub back: bool,
}

impl Reasons {
    fn any(&self) -> bool {
        self.steam
            || self.list_ns.is_some()
            || self.link.is_some()
            || self.address_ns.is_some()
            || self.back
    }
}

/// One session's memory of which blocks were made during it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BlockWait {
    /// A block decision was made for this session already.
    decided: bool,
    /// Steam's block and a link the user made, at the last decision.
    steam_was: bool,
    link_was: bool,
    /// Each came on after the session's first decision.
    steam_new: bool,
    link_new: bool,
    /// The session was already there when the monitor started.
    unknown: bool,
    /// A decision of this session found the player blocked and not
    /// waiting: rules are in force, and stay.
    enforced: bool,
    /// The player is blocked and every reason was made during the session.
    waiting: bool,
}

impl BlockWait {
    /// One block decision for a connected player whose session started at
    /// `start`. Returns whether the block waits for the session's end.
    pub fn step(&mut self, r: &Reasons, start: i128) -> bool {
        let later = self.decided || self.unknown;
        self.decided = true;
        let user_link = matches!(r.link, Some((_, true)));
        self.steam_new = r.steam && (self.steam_new || later && !self.steam_was);
        self.link_new = user_link && (self.link_new || later && !self.link_was);
        self.steam_was = r.steam;
        self.link_was = user_link;
        let before = |t: i128| !self.unknown && t <= start;
        let old = r.steam && !self.steam_new
            || r.list_ns.is_some_and(before)
            || r.link.is_some_and(|(t, _)| before(t)) && !self.link_new
            || r.address_ns.is_some_and(before)
            || r.back;
        self.enforced = r.any() && (self.enforced || old);
        self.waiting = r.any() && !self.enforced;
        self.waiting
    }

    /// The session was already there at the monitor's first poll: its
    /// start is not known, so no block counts as made before it. Called
    /// before the session's first [`BlockWait::step`].
    pub fn begin_unknown(&mut self) {
        self.unknown = true;
    }

    /// The session ended: nothing carries over to the next.
    pub fn end(&mut self) {
        *self = Self::default();
    }

    /// The block waits for the session's end.
    pub fn waiting(&self) -> bool {
        self.waiting
    }

    /// The player was blocked on Steam during this session and the block
    /// waits: the game's own list is not to be refreshed meanwhile.
    ///
    /// Also for a Steam block on a session found at the monitor's start
    /// ([`BlockWait::begin_unknown`]), on purpose. The game drops a connected
    /// player once its list holds them, so while they are still connected
    /// its list does not, and any refresh (it rebuilds the whole list from
    /// Steam's, the unrelated changes included) would add them and make the
    /// game drop them: the kick the wait prevents. The hold costs at most
    /// the game's own 5-minute refresh, which drops them anyway.
    pub fn holds_game_refresh(&self) -> bool {
        self.waiting && self.steam_new
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: i128 = 1_000;

    fn steam() -> Reasons {
        Reasons {
            steam: true,
            ..Reasons::default()
        }
    }

    fn list(at: i128) -> Reasons {
        Reasons {
            list_ns: Some(at),
            ..Reasons::default()
        }
    }

    #[test]
    fn a_block_that_was_there_at_the_connect_never_waits() {
        for r in [
            steam(),
            list(START - 1),
            list(START),
            Reasons {
                link: Some((START - 1, true)),
                ..Reasons::default()
            },
            Reasons {
                address_ns: Some(START - 1),
                ..Reasons::default()
            },
            Reasons {
                back: true,
                ..Reasons::default()
            },
        ] {
            let mut w = BlockWait::default();
            assert!(!w.step(&r, START), "{r:?}");
            assert!(!w.step(&r, START), "{r:?}");
            assert!(!w.holds_game_refresh());
        }
    }

    #[test]
    fn a_steam_block_made_during_the_session_waits_until_it_ends() {
        let mut w = BlockWait::default();
        assert!(!w.step(&Reasons::default(), START));
        assert!(w.step(&steam(), START));
        assert!(w.step(&steam(), START), "it stays new for the session");
        assert!(w.waiting() && w.holds_game_refresh());
        w.end();
        assert!(!w.waiting() && !w.holds_game_refresh());
        // The next session: the block was there at the connect.
        assert!(!w.step(&steam(), START + 500));
    }

    #[test]
    fn a_steam_block_taken_back_and_made_again_still_waits() {
        let mut w = BlockWait::default();
        w.step(&Reasons::default(), START);
        assert!(w.step(&steam(), START));
        assert!(!w.step(&Reasons::default(), START));
        assert!(w.step(&steam(), START));
    }

    #[test]
    fn a_list_or_address_block_waits_by_its_own_time() {
        let mut w = BlockWait::default();
        // Added during the session, even when seen at the first decision
        // (another process wrote it between the connect and the poll).
        assert!(w.step(&list(START + 1), START));
        let address = |at| Reasons {
            address_ns: Some(at),
            ..Reasons::default()
        };
        let mut w = BlockWait::default();
        w.step(&Reasons::default(), START);
        // Recognised late, blocked long ago: enforced at once.
        assert!(!w.step(&address(START - 50), START));
        let mut w = BlockWait::default();
        w.step(&Reasons::default(), START);
        assert!(w.step(&address(START + 50), START));
        assert!(!w.holds_game_refresh(), "only a Steam block holds it");
    }

    #[test]
    fn a_lender_link_found_late_is_enforced_and_a_link_by_hand_waits() {
        let found = Reasons {
            link: Some((START - 9, false)),
            ..Reasons::default()
        };
        let by_hand = Reasons {
            link: Some((START - 9, true)),
            ..Reasons::default()
        };
        let mut w = BlockWait::default();
        w.step(&Reasons::default(), START);
        assert!(!w.step(&found, START));
        let mut w = BlockWait::default();
        w.step(&Reasons::default(), START);
        assert!(w.step(&by_hand, START));
        assert!(w.step(&by_hand, START));
        // The linked account itself blocked during the session: waits
        // whatever the link's kind.
        let mut w = BlockWait::default();
        let late = Reasons {
            link: Some((START + 9, false)),
            ..Reasons::default()
        };
        assert!(w.step(&late, START));
    }

    #[test]
    fn one_reason_older_than_the_session_is_enough_to_enforce() {
        let mut w = BlockWait::default();
        w.step(&Reasons::default(), START);
        let both = Reasons {
            steam: true,
            address_ns: Some(START - 1),
            ..Reasons::default()
        };
        assert!(!w.step(&both, START));
        assert!(!w.holds_game_refresh());
    }

    #[test]
    fn a_player_enforced_once_stays_enforced_for_the_session() {
        let mut w = BlockWait::default();
        w.step(&Reasons::default(), START);
        let both = Reasons {
            steam: true,
            address_ns: Some(START - 1),
            ..Reasons::default()
        };
        assert!(!w.step(&both, START));
        // The old reason is taken away: the rules in force stay complete.
        assert!(!w.step(&steam(), START));
        assert!(!w.holds_game_refresh());
        // Unblocked altogether, then blocked again in the session: waits.
        assert!(!w.step(&Reasons::default(), START));
        assert!(w.step(&steam(), START));
        w.end();
        assert!(!w.step(&steam(), START + 500));
    }

    #[test]
    fn a_session_found_at_the_monitors_start_makes_every_block_wait() {
        for r in [
            steam(),
            list(START - 50),
            Reasons {
                link: Some((START - 50, true)),
                ..Reasons::default()
            },
            Reasons {
                link: Some((START - 50, false)),
                ..Reasons::default()
            },
            Reasons {
                address_ns: Some(START - 50),
                ..Reasons::default()
            },
        ] {
            let mut w = BlockWait::default();
            w.begin_unknown();
            assert!(w.step(&r, START), "{r:?}");
            assert!(w.step(&r, START), "{r:?}");
            // A Steam block of unknown age also holds the game's refresh,
            // on purpose (`holds_game_refresh`): the game's list does not
            // hold a player still connected, so a refresh would drop them.
            assert_eq!(w.holds_game_refresh(), r.steam, "{r:?}");
            // Their next session is one the monitor saw start.
            w.end();
            assert!(!w.step(&r, START + 500), "{r:?}");
            assert!(!w.holds_game_refresh(), "{r:?}");
        }
        // Block-back is the monitor's own and never waits.
        let mut w = BlockWait::default();
        w.begin_unknown();
        let back = Reasons {
            back: true,
            ..Reasons::default()
        };
        assert!(!w.step(&back, START));
    }

    #[test]
    fn nobody_unblocked_waits() {
        let mut w = BlockWait::default();
        assert!(!w.step(&Reasons::default(), START));
        w.step(&steam(), START);
        assert!(!w.step(&Reasons::default(), START));
        assert!(!w.waiting());
    }
}
